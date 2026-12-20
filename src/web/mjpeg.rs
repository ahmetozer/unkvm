// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Ahmet OZER

//! MJPEG passthrough, the "Lowest latency" video mode. The dongle's JPEG
//! frames go to the browser as they are, with no decode or H.264 encode on
//! the Pi (MJPEG passthrough), over a
//! WebSocket (`GET /api/video/mjpeg`) or, for a browser that dialled in, the
//! tunnel's `mjpeg` data channel (docs/remote.md; `remote::service`). Both
//! run [`serve`] over a [`ViewerIo`].
//!
//! Flow control: at most [`ViewerIo::window`] messages wait for their ack
//! (one on a WebSocket), and a transport with a send-buffer signal
//! ([`Backpressure`], the data channel) must have room. The next message is
//! always the newest picture: a slow link or a slow browser skips pictures,
//! nothing queues. A picture equal to the one sent is not sent again; a
//! keepalive (header only) goes at most once a second instead.
//!
//! Optional per-viewer caps (`max_fps`, `max_kbps` messages from the browser,
//! changeable at any time): the frame-rate cap spaces pictures out; the
//! bandwidth cap is a byte budget (`budget.rs`) that holds the newest picture
//! back until the debt of the last one is repaid, so pictures in between are
//! dropped, never queued, and at least one goes out every few seconds.
//! Without caps nothing of this runs.
//!
//! Under `/api/`, so `auth::protect` requires a login and a same-origin
//! `Origin` on the upgrade, as for the control socket.

use super::AppState;
use crate::video::{now_us, Availability, JpegFrame, JpegSubscription, JpegTap, Pipeline};
use axum::{
    extract::{
        ws::{Message, WebSocket, WebSocketUpgrade},
        ConnectInfo, State,
    },
    http::StatusCode,
    response::{IntoResponse, Response},
    Json,
};
use bytes::Bytes;
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::collections::{HashMap, VecDeque};
use std::future::Future;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::Notify;

mod budget;
use budget::Budget;

pub const HEADER_LEN: usize = 32;
pub const VERSION: u8 = 1;
pub const KIND_FRAME: u8 = 1;
pub const KIND_KEEPALIVE: u8 = 2;
/// Header flag: first frame, or the picture size changed.
pub const FLAG_SIZE_CHANGED: u8 = 1;

/// With nothing new to send, a keepalive goes this often.
pub const KEEPALIVE: Duration = Duration::from_secs(1);
/// No ack for this long ends the socket (the browser tab is gone or frozen).
pub const ACK_TIMEOUT: Duration = Duration::from_secs(30);
/// A send that takes longer ends the socket.
const SEND_TIMEOUT: Duration = Duration::from_secs(10);
const STATS_EVERY: Duration = Duration::from_secs(1);
const LOG_EVERY: Duration = Duration::from_secs(10);

/// Shared by the route and `/api/video/stats`.
pub struct Hub {
    pub enabled: bool,
    pub max_clients: usize,
    next_id: AtomicU32,
    clients: Mutex<HashMap<u32, ClientStats>>,
}

impl Default for Hub {
    fn default() -> Self {
        Self {
            enabled: true,
            max_clients: 4,
            next_id: AtomicU32::new(1),
            clients: Mutex::new(HashMap::new()),
        }
    }
}

impl Hub {
    pub fn new(enabled: bool, max_clients: usize) -> Arc<Self> {
        Arc::new(Self {
            enabled,
            max_clients: max_clients.max(1),
            next_id: AtomicU32::new(1),
            clients: Mutex::new(HashMap::new()),
        })
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<u32, ClientStats>> {
        self.clients.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn reserve(self: &Arc<Self>, peer: &str, transport: &'static str) -> Option<Slot> {
        let mut g = self.lock();
        if g.len() >= self.max_clients {
            return None;
        }
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        g.insert(
            id,
            ClientStats {
                id,
                peer: peer.to_owned(),
                transport,
                ..Default::default()
            },
        );
        Some(Slot {
            hub: self.clone(),
            id,
        })
    }

    pub fn clients(&self) -> Vec<ClientStats> {
        let mut v: Vec<ClientStats> = self.lock().values().cloned().collect();
        v.sort_by_key(|c| c.id);
        v
    }
}

/// A place in the hub, released on drop.
pub struct Slot {
    hub: Arc<Hub>,
    id: u32,
}

impl Drop for Slot {
    fn drop(&mut self) {
        self.hub.lock().remove(&self.id);
    }
}

/// One client's figures over the last second (and totals), as sent to it
/// and shown in `/api/video/stats`.
#[derive(Debug, Clone, Default, Serialize, PartialEq)]
pub struct ClientStats {
    pub id: u32,
    pub peer: String,
    /// `ws` (WebSocket) or `datachannel` (the remote tunnel's `mjpeg` channel).
    pub transport: &'static str,
    /// Pictures sent per second.
    pub fps: f32,
    pub kbps: f32,
    pub avg_frame_bytes: Option<u32>,
    /// Pictures skipped for this client (a newer one was ready when it acked).
    pub dropped: u64,
    pub sent: u64,
    pub keepalives: u64,
    /// Capture to handed to the socket, on the Pi.
    pub capture_to_sent_ms_median: Option<f32>,
    pub capture_to_sent_ms_max: Option<f32>,
    /// Message handed to the socket to ack received: network both ways plus
    /// the browser's decode.
    pub ack_rtt_ms_median: Option<f32>,
    pub ack_rtt_ms_max: Option<f32>,
    /// Frame-rate cap the client asked for, 0 = none.
    pub max_fps: u32,
    /// Bandwidth cap the client asked for, kbit/s, 0 = none.
    pub max_kbps: u32,
    /// Pictures dropped because the bandwidth cap held the viewer back
    /// (also counted in `dropped`).
    pub dropped_cap: u64,
    /// Pictures dropped because the transport was behind: acks outstanding
    /// (the window full) or the data channel's send buffer above its mark
    /// (also counted in `dropped`).
    pub dropped_backpressure: u64,
}

/// What the browser sends (text, JSON).
#[derive(Debug, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct ClientMsg {
    /// Acknowledges the message with this `seq`.
    pub ack: Option<u32>,
    /// Frame-rate cap, 0 = none.
    pub max_fps: Option<u32>,
    /// Bandwidth cap in kbit/s, 0 = none (50 to 1000000 otherwise, clamped).
    pub max_kbps: Option<u32>,
    /// Data channel only: begin and end the stream (ignored on a WebSocket).
    pub start: Option<bool>,
    pub stop: Option<bool>,
}

/// The binary header (little-endian).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Header {
    pub kind: u8,
    pub flags: u8,
    pub seq: u32,
    pub capture_ms: f64,
    pub width: u16,
    pub height: u16,
    pub dropped: u32,
    pub capture_to_sent_ms: f32,
}

impl Header {
    pub fn write(&self, out: &mut Vec<u8>) {
        out.push(VERSION);
        out.push(self.kind);
        out.extend_from_slice(&(HEADER_LEN as u16).to_le_bytes());
        out.extend_from_slice(&self.seq.to_le_bytes());
        out.extend_from_slice(&self.capture_ms.to_le_bytes());
        out.extend_from_slice(&self.width.to_le_bytes());
        out.extend_from_slice(&self.height.to_le_bytes());
        out.extend_from_slice(&self.dropped.to_le_bytes());
        out.extend_from_slice(&self.capture_to_sent_ms.to_le_bytes());
        out.push(self.flags);
        out.extend_from_slice(&[0, 0, 0]);
    }

    #[cfg_attr(not(test), allow(dead_code))]
    pub fn parse(b: &[u8]) -> Option<(Header, &[u8])> {
        if b.len() < HEADER_LEN || b[0] != VERSION {
            return None;
        }
        let hl = usize::from(u16::from_le_bytes([b[2], b[3]]));
        if hl < HEADER_LEN || hl > b.len() {
            return None;
        }
        let u32_at = |i: usize| u32::from_le_bytes(b[i..i + 4].try_into().unwrap());
        let u16_at = |i: usize| u16::from_le_bytes([b[i], b[i + 1]]);
        Some((
            Header {
                kind: b[1],
                seq: u32_at(4),
                capture_ms: f64::from_le_bytes(b[8..16].try_into().unwrap()),
                width: u16_at(16),
                height: u16_at(18),
                dropped: u32_at(20),
                capture_to_sent_ms: f32::from_le_bytes(b[24..28].try_into().unwrap()),
                flags: b[28],
            },
            &b[hl..],
        ))
    }
}

fn error(status: StatusCode, msg: impl std::fmt::Display) -> Response {
    (status, Json(json!({ "error": msg.to_string() }))).into_response()
}

/// `mjpeg` in `/api/video/settings` and `/api/video/stats`: whether the
/// mode can be used, and why not.
pub fn availability(st: &AppState) -> serde_json::Value {
    let (available, reason) = match (&st.mjpeg, &st.pipeline) {
        (h, _) if !h.enabled => (
            false,
            Some("off in the config (video.mjpeg_passthrough)".into()),
        ),
        (_, None) => (false, Some("no video pipeline".to_string())),
        (_, Some(p)) => match p.handle().jpeg_availability() {
            Availability::No(r) => (false, Some(r)),
            // Unknown: a dongle not opened yet; it most likely gives MJPEG.
            Availability::Yes | Availability::Unknown => (true, None),
        },
    };
    json!({ "available": available, "reason": reason, "max_clients": st.mjpeg.max_clients })
}

/// What a viewer needs from the server: the hub and the pipeline.
#[derive(Clone)]
pub struct Source {
    pub hub: Arc<Hub>,
    pub pipeline: Option<Pipeline>,
}

impl Source {
    pub fn of(st: &AppState) -> Self {
        Self {
            hub: st.mjpeg.clone(),
            pipeline: st.pipeline.clone(),
        }
    }
}

/// Why a viewer was not admitted: HTTP status, a short code (the data
/// channel's `error` message) and a sentence.
#[derive(Debug)]
pub struct Refusal {
    pub status: StatusCode,
    pub code: &'static str,
    pub error: String,
}

/// Admit a viewer: checks, a place in the hub, the JPEG subscription.
pub fn admit(
    src: &Source,
    peer: &str,
    transport: &'static str,
) -> Result<(Slot, JpegSubscription), Refusal> {
    let no = |status, code, error: String| Refusal {
        status,
        code,
        error,
    };
    if !src.hub.enabled {
        return Err(no(
            StatusCode::NOT_FOUND,
            "off",
            "MJPEG passthrough is off (video.mjpeg_passthrough)".into(),
        ));
    }
    let Some(pipeline) = &src.pipeline else {
        return Err(no(
            StatusCode::SERVICE_UNAVAILABLE,
            "no_pipeline",
            "no video pipeline".into(),
        ));
    };
    if let Availability::No(r) = pipeline.handle().jpeg_availability() {
        return Err(no(
            StatusCode::CONFLICT,
            "unavailable",
            format!("MJPEG passthrough unavailable: {r}"),
        ));
    }
    let Some(slot) = src.hub.reserve(peer, transport) else {
        return Err(no(
            StatusCode::SERVICE_UNAVAILABLE,
            "busy",
            format!("at most {} MJPEG viewers at once", src.hub.max_clients),
        ));
    };
    match pipeline.subscribe_jpeg() {
        Ok(s) => Ok((slot, s)),
        Err(e) => Err(no(
            StatusCode::SERVICE_UNAVAILABLE,
            "unavailable",
            format!("{e:#}"),
        )),
    }
}

pub async fn route(
    State(st): State<AppState>,
    peer: Option<ConnectInfo<SocketAddr>>,
    session: crate::auth::Session,
    ws: WebSocketUpgrade,
) -> Response {
    let peer = peer
        .map(|ConnectInfo(a)| a.to_string())
        .unwrap_or_else(|| "?".into());
    let (slot, sub) = match admit(&Source::of(&st), &peer, TRANSPORT_WS) {
        Ok(x) => x,
        Err(r) => return error(r.status, r.error),
    };
    ws.max_message_size(1024)
        .max_frame_size(1024)
        .on_upgrade(move |sock| async move {
            serve(WsIo { sock }, sub, session, slot, peer).await;
        })
}

pub const TRANSPORT_WS: &str = "ws";
pub const TRANSPORT_DATACHANNEL: &str = "datachannel";

/// How messages reach one viewer.
pub trait ViewerIo: Send {
    /// The next text message from the viewer; `None` when it is gone.
    fn recv(&mut self) -> impl Future<Output = Option<String>> + Send;
    fn send_text(&mut self, text: String) -> impl Future<Output = bool> + Send;
    /// One message: the 32-byte header and the JPEG (empty for a keepalive).
    /// False when the viewer is gone or the send timed out.
    fn send_message(
        &mut self,
        seq: u32,
        head: Vec<u8>,
        jpeg: Bytes,
    ) -> impl Future<Output = bool> + Send;
    /// The stream ends; `by_viewer`: the viewer ended it (closed or stopped).
    fn close(&mut self, by_viewer: bool) -> impl Future<Output = ()> + Send;
    fn transport(&self) -> &'static str;
    /// The `seq` before the first message (0 on a WebSocket; a data channel
    /// carries on from the previous stream, so late chunks of that stream
    /// are recognised as old).
    fn seq_base(&self) -> u32 {
        0
    }
    /// Messages that may wait for their ack at once.
    fn window(&self) -> usize;
    /// The transport's send-buffer signal, if it has one.
    fn backpressure(&self) -> Option<Arc<dyn Backpressure>>;
}

/// A transport's send buffer: whether it can take a picture now, and a
/// signal (with a stored permit) when that may have changed.
pub trait Backpressure: Send + Sync {
    fn has_room(&self) -> bool;
    fn room(&self) -> &Notify;
}

/// A WebSocket viewer: one message in flight, nothing else to wait for.
pub struct WsIo {
    sock: WebSocket,
}

impl ViewerIo for WsIo {
    async fn recv(&mut self) -> Option<String> {
        loop {
            match self.sock.recv().await {
                None | Some(Err(_)) | Some(Ok(Message::Close(_))) => return None,
                Some(Ok(Message::Text(t))) => return Some(t),
                Some(Ok(_)) => {}
            }
        }
    }
    async fn send_text(&mut self, text: String) -> bool {
        matches!(
            tokio::time::timeout(SEND_TIMEOUT, self.sock.send(Message::Text(text))).await,
            Ok(Ok(()))
        )
    }
    async fn send_message(&mut self, _seq: u32, mut head: Vec<u8>, jpeg: Bytes) -> bool {
        head.extend_from_slice(&jpeg);
        matches!(
            tokio::time::timeout(SEND_TIMEOUT, self.sock.send(Message::Binary(head))).await,
            Ok(Ok(()))
        )
    }
    async fn close(&mut self, _by_viewer: bool) {
        let _ = self.sock.send(Message::Close(None)).await;
    }
    fn transport(&self) -> &'static str {
        TRANSPORT_WS
    }
    fn window(&self) -> usize {
        1
    }
    fn backpressure(&self) -> Option<Arc<dyn Backpressure>> {
        None
    }
}

async fn wait_room(bp: &Option<Arc<dyn Backpressure>>) {
    match bp {
        Some(b) => b.room().notified().await,
        None => std::future::pending().await,
    }
}

/// Per-second and per-log-window figures.
#[derive(Default)]
struct Window {
    /// (when, bytes, capture-to-sent ms) per picture sent.
    sent: VecDeque<(Instant, usize, f32)>,
    rtt: VecDeque<(Instant, f32)>,
    dropped: u64,
    dropped_cap: u64,
    dropped_backpressure: u64,
}

impl Window {
    fn prune(&mut self, now: Instant, keep: Duration) {
        while self.sent.front().is_some_and(|x| now - x.0 > keep) {
            self.sent.pop_front();
        }
        while self.rtt.front().is_some_and(|x| now - x.0 > keep) {
            self.rtt.pop_front();
        }
    }
}

fn median_max(mut v: Vec<f32>) -> (Option<f32>, Option<f32>) {
    v.sort_by(f32::total_cmp);
    (v.get(v.len() / 2).copied(), v.last().copied())
}

struct Conn {
    transport: &'static str,
    seq: u32,
    /// Messages waiting for their ack: seq and when each was handed to the transport.
    awaiting: VecDeque<(u32, Instant)>,
    /// The tap seq of the last picture sent.
    last_pic: Option<u64>,
    last_dims: (u32, u32),
    last_capture_us: u64,
    last_send: Instant,
    dropped: u64,
    sent: u64,
    keepalives: u64,
    min_interval: Duration,
    max_fps: u32,
    /// The bandwidth cap's byte budget, `None` = no cap.
    budget: Option<Budget>,
    /// While the budget holds the newest picture back: pictures with this
    /// tap seq or later that are replaced meanwhile count as dropped by the cap.
    cap_wait_from: Option<u64>,
    dropped_cap: u64,
    /// While the transport is behind (window full, no room): pictures with
    /// this tap seq or later that are replaced meanwhile count as dropped by
    /// backpressure; `bp_pending` keeps the count of a wait that ended
    /// before the next picture went out.
    bp_wait_from: Option<u64>,
    bp_pending: u64,
    dropped_backpressure: u64,
    sec: Window,
    log: Window,
}

/// Capture-to-sent delay, ms, from the moment the picture was last known current.
fn send_delay_ms(now_us: u64, current_as_of_us: u64) -> f32 {
    now_us.saturating_sub(current_as_of_us) as f32 / 1000.0
}

impl Conn {
    fn new(transport: &'static str, seq: u32) -> Self {
        Conn {
            transport,
            seq,
            awaiting: VecDeque::new(),
            last_pic: None,
            last_dims: (0, 0),
            last_capture_us: 0,
            last_send: Instant::now(),
            dropped: 0,
            sent: 0,
            keepalives: 0,
            min_interval: Duration::ZERO,
            max_fps: 0,
            budget: None,
            cap_wait_from: None,
            dropped_cap: 0,
            bp_wait_from: None,
            bp_pending: 0,
            dropped_backpressure: 0,
            sec: Window::default(),
            log: Window::default(),
        }
    }

    /// Where a wait for the next picture starts counting: the newest picture,
    /// or the one after it when that was sent already.
    fn wait_from(&self, newest: Option<u64>) -> Option<u64> {
        newest.map(|n| {
            if self.last_pic.is_some_and(|p| p >= n) {
                n + 1
            } else {
                n
            }
        })
    }

    async fn send_frame<I: ViewerIo>(&mut self, io: &mut I, f: &JpegFrame, repeat_us: u64) -> bool {
        // A picture sent on connect may be old but still current: the source
        // went on delivering it (`repeat_us`). Latency counts from then.
        let cap_us = JpegTap::current_as_of_us(f, repeat_us);
        let skipped = self.last_pic.map_or(0, |p| f.seq.saturating_sub(p + 1));
        self.dropped += skipped;
        self.sec.dropped += skipped;
        self.log.dropped += skipped;
        // Skipped pictures by reason: backpressure first (it came first), the cap for the rest.
        let mut by_bp = self.bp_pending;
        if let Some(from) = self.bp_wait_from.take() {
            by_bp += f.seq.saturating_sub(from);
        }
        self.bp_pending = 0;
        let by_bp = by_bp.min(skipped);
        self.dropped_backpressure += by_bp;
        if let Some(from) = self.cap_wait_from.take() {
            let by_cap = f.seq.saturating_sub(from).min(skipped - by_bp);
            self.dropped_cap += by_cap;
            self.sec.dropped_cap += by_cap;
            self.log.dropped_cap += by_cap;
        }
        self.log.dropped_backpressure += by_bp;
        self.last_pic = Some(f.seq);
        let mut flags = 0;
        if self.last_dims != (f.width, f.height) {
            flags |= FLAG_SIZE_CHANGED;
            self.last_dims = (f.width, f.height);
        }
        self.seq = self.seq.wrapping_add(1);
        self.last_capture_us = cap_us;
        let delay = send_delay_ms(now_us(), cap_us);
        let mut head = Vec::with_capacity(HEADER_LEN);
        Header {
            kind: KIND_FRAME,
            flags,
            seq: self.seq,
            capture_ms: cap_us as f64 / 1000.0,
            width: f.width.min(65535) as u16,
            height: f.height.min(65535) as u16,
            dropped: self.dropped.min(u64::from(u32::MAX)) as u32,
            capture_to_sent_ms: delay,
        }
        .write(&mut head);
        let ok = io.send_message(self.seq, head, f.data.clone()).await;
        // Handed to the transport: the ack round trip starts now.
        let sent_at = Instant::now();
        self.awaiting.push_back((self.seq, sent_at));
        self.last_send = sent_at;
        self.sent += 1;
        if let Some(b) = self.budget.as_mut() {
            b.spend(HEADER_LEN + f.data.len(), sent_at);
        }
        let n = f.data.len();
        self.sec.sent.push_back((sent_at, n, delay));
        self.log.sent.push_back((sent_at, n, delay));
        ok
    }

    async fn send_keepalive<I: ViewerIo>(&mut self, io: &mut I, repeat_us: u64) -> bool {
        self.seq = self.seq.wrapping_add(1);
        let cap = if repeat_us > 0 {
            repeat_us
        } else {
            self.last_capture_us
        };
        let mut head = Vec::with_capacity(HEADER_LEN);
        Header {
            kind: KIND_KEEPALIVE,
            flags: 0,
            seq: self.seq,
            capture_ms: cap as f64 / 1000.0,
            width: self.last_dims.0.min(65535) as u16,
            height: self.last_dims.1.min(65535) as u16,
            dropped: self.dropped.min(u64::from(u32::MAX)) as u32,
            capture_to_sent_ms: send_delay_ms(now_us(), cap),
        }
        .write(&mut head);
        let ok = io.send_message(self.seq, head, Bytes::new()).await;
        let now = Instant::now();
        self.awaiting.push_back((self.seq, now));
        self.last_send = now;
        self.keepalives += 1;
        ok
    }

    fn on_ack(&mut self, seq: u32) {
        match self.awaiting.iter().position(|(s, _)| *s == seq) {
            Some(i) => {
                let (_, at) = self.awaiting.remove(i).expect("present");
                let now = Instant::now();
                let ms = (now - at).as_secs_f32() * 1000.0;
                self.sec.rtt.push_back((now, ms));
                self.log.rtt.push_back((now, ms));
            }
            None => tracing::debug!("mjpeg: ack {seq} for nothing outstanding"),
        }
    }

    fn snapshot(&mut self, id: u32, peer: &str) -> ClientStats {
        let now = Instant::now();
        self.sec.prune(now, STATS_EVERY);
        let bytes: usize = self.sec.sent.iter().map(|x| x.1).sum();
        let n = self.sec.sent.len();
        let (dm, dx) = median_max(self.sec.sent.iter().map(|x| x.2).collect());
        let (rm, rx) = median_max(self.sec.rtt.iter().map(|x| x.1).collect());
        ClientStats {
            id,
            peer: peer.to_owned(),
            transport: self.transport,
            fps: n as f32,
            kbps: bytes as f32 * 8.0 / 1000.0,
            avg_frame_bytes: (n > 0).then(|| (bytes / n) as u32),
            dropped: self.dropped,
            sent: self.sent,
            keepalives: self.keepalives,
            capture_to_sent_ms_median: dm,
            capture_to_sent_ms_max: dx,
            ack_rtt_ms_median: rm,
            ack_rtt_ms_max: rx,
            max_fps: self.max_fps,
            max_kbps: self.budget.as_ref().map_or(0, Budget::kbps),
            dropped_cap: self.dropped_cap,
            dropped_backpressure: self.dropped_backpressure,
        }
    }

    /// `max_kbps` from the browser: 0 removes the cap, else it is set or changed.
    fn set_cap(&mut self, kbps: u32, id: u32) {
        let now = Instant::now();
        let k = budget::clamp_kbps(kbps);
        if k == 0 {
            if self.budget.take().is_some() {
                tracing::info!("mjpeg {id}: bandwidth cap removed");
            }
            self.cap_wait_from = None;
            return;
        }
        match self.budget.as_mut() {
            Some(b) => b.set_kbps(k, now),
            None => self.budget = Some(Budget::new(k, now)),
        }
        tracing::info!("mjpeg {id}: bandwidth cap {k} kbit/s");
    }

    fn on_message(&mut self, text: &str, id: u32) -> Option<ClientMsg> {
        match serde_json::from_str::<ClientMsg>(text) {
            Ok(m) => {
                if let Some(a) = m.ack {
                    self.on_ack(a);
                }
                if let Some(k) = m.max_kbps {
                    self.set_cap(k, id);
                }
                if let Some(f) = m.max_fps {
                    self.max_fps = f.min(240);
                    self.min_interval = if self.max_fps == 0 {
                        Duration::ZERO
                    } else {
                        // A little under the interval, as the pipeline's fps limit does.
                        Duration::from_secs_f64(0.9 / f64::from(self.max_fps))
                    };
                }
                Some(m)
            }
            Err(e) => {
                tracing::debug!("mjpeg {id}: ignoring message: {e}");
                None
            }
        }
    }

    /// The info line every 10 s, beside `webrtc: delay`.
    fn log_line(&mut self, id: u32, peer: &str, secs: f32) {
        let w = std::mem::take(&mut self.log);
        let bytes: usize = w.sent.iter().map(|x| x.1).sum();
        let (dm, dx) = median_max(w.sent.iter().map(|x| x.2).collect());
        let (rm, rx) = median_max(w.rtt.iter().map(|x| x.1).collect());
        let f = |v: Option<f32>| v.map_or("-".into(), |v| format!("{v:.1}"));
        tracing::info!(
            "mjpeg {id} {peer} ({}): over {secs:.0} s: {:.1} fps sent, {} dropped ({} by the {} kbit/s cap, \
             {} by backpressure), {:.0} kbps, capture to sent median {} / max {} ms, ack round trip \
             median {} / max {} ms, {} keepalives in total",
            self.transport,
            w.sent.len() as f32 / secs,
            w.dropped,
            w.dropped_cap,
            self.budget.as_ref().map_or(0, Budget::kbps),
            w.dropped_backpressure,
            bytes as f32 * 8.0 / 1000.0 / secs,
            f(dm),
            f(dx),
            f(rm),
            f(rx),
            self.keepalives,
        );
    }
}

/// Run one viewer until it goes, logs out or the pipeline goes.
pub async fn serve<I: ViewerIo>(
    mut io: I,
    mut sub: JpegSubscription,
    session: crate::auth::Session,
    slot: Slot,
    peer: String,
) {
    let id = slot.id;
    let hub = slot.hub.clone();
    let opened = Instant::now();
    let transport = io.transport();
    let window = io.window().max(1);
    let bp = io.backpressure();
    tracing::info!(
        "mjpeg {id}: viewer {peer} connected over {transport} ({} now)",
        hub.lock().len()
    );
    let mut c = Conn::new(transport, io.seq_base());
    // A picture already held (the source was running for someone else) goes out at once.
    sub.rx().mark_changed();
    let mut stats_tick = tokio::time::interval(STATS_EVERY);
    stats_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut log_at = Instant::now() + LOG_EVERY;
    let mut log_start = Instant::now();
    let (why, by_viewer): (String, bool) = loop {
        let window_free = c.awaiting.len() < window;
        let room = bp.as_ref().is_none_or(|b| b.has_room());
        let free = window_free && room;
        let now = Instant::now();
        let newest = sub.rx().borrow().as_ref().map(|f| f.seq);
        if !free {
            if c.bp_wait_from.is_none() {
                // Pictures replaced from here on are dropped by backpressure.
                c.bp_wait_from = c.wait_from(newest);
            }
        } else if let Some(from) = c.bp_wait_from.take() {
            // The wait ended: pictures before the newest one were dropped by it.
            if let Some(n) = newest {
                c.bp_pending += n.saturating_sub(from);
            }
        }
        // The bandwidth cap: when the byte budget allows the next picture.
        let budget_at = c.budget.as_mut().map_or(now, |b| b.ready_at(now));
        let next_ok = (c.last_send + c.min_interval).max(budget_at);
        let paced = (c.min_interval > Duration::ZERO || c.budget.is_some()) && now < next_ok;
        if free && budget_at > now && c.cap_wait_from.is_none() {
            // Pictures replaced from here on are dropped by the cap.
            c.cap_wait_from = c.wait_from(newest);
        }
        let ack_deadline = c
            .awaiting
            .front()
            .map_or(Instant::now() + ACK_TIMEOUT, |(_, t)| *t + ACK_TIMEOUT);
        tokio::select! {
            // In order: a new picture beats a keepalive that is due at the same moment.
            biased;
            _ = session.closed() => break ("logged out".into(), false),
            m = io.recv() => match m {
                None => break ("closed by the browser".into(), true),
                Some(t) => {
                    session.touch();
                    if c.on_message(&t, id).is_some_and(|m| m.stop == Some(true)) {
                        break ("stopped by the browser".into(), true);
                    }
                }
            },
            r = sub.rx().changed(), if free && !paced => {
                if r.is_err() { break ("pipeline gone".into(), false); }
                if bp.as_ref().is_some_and(|b| !b.has_room()) {
                    // The buffer filled since the check above: keep the picture for later.
                    sub.rx().mark_changed();
                    continue;
                }
                let f = sub.rx().borrow_and_update().clone();
                if let Some(f) = f {
                    let rep = sub.tap().last_repeat_us();
                    if !c.send_frame(&mut io, &f, rep).await { break ("send failed or timed out".into(), false); }
                }
            }
            _ = wait_room(&bp), if window_free && !room => {}
            _ = tokio::time::sleep_until(next_ok.into()), if free && paced => {}
            _ = tokio::time::sleep_until((c.last_send + KEEPALIVE).into()), if free => {
                let rep = sub.tap().last_repeat_us();
                if !c.send_keepalive(&mut io, rep).await { break ("send failed or timed out".into(), false); }
            }
            _ = tokio::time::sleep_until(ack_deadline.into()), if !c.awaiting.is_empty() => {
                break (format!("no ack for {} s", ACK_TIMEOUT.as_secs()), false);
            }
            _ = stats_tick.tick() => {
                let s = c.snapshot(id, &peer);
                if let Some(e) = hub.lock().get_mut(&id) { *e = s.clone(); }
                let mut v = serde_json::to_value(&s).unwrap_or_default();
                if let Some(o) = v.as_object_mut() {
                    o.insert("type".into(), "stats".into());
                    o.remove("peer");
                }
                if !io.send_text(v.to_string()).await {
                    break ("send failed or timed out".into(), false);
                }
                let now = Instant::now();
                if now >= log_at {
                    c.log_line(id, &peer, (now - log_start).as_secs_f32());
                    log_at = now + LOG_EVERY;
                    log_start = now;
                }
            }
        }
    };
    io.close(by_viewer).await;
    tracing::info!(
        "mjpeg {id}: viewer {peer} ({transport}) gone after {:.0} s ({why}): {} pictures, {} keepalives, {} dropped ({} by backpressure)",
        opened.elapsed().as_secs_f64(),
        c.sent,
        c.keepalives,
        c.dropped,
        c.dropped_backpressure,
    );
    drop(sub);
    drop(slot);
}

#[cfg(test)]
mod tests;
