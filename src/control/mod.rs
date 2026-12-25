// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Ahmet OZER

//! Control channel: input events in over a WebSocket, device state out.
//!
//! - `GET /api/control`: WebSocket. Client to server are compact binary
//!   messages, server to client are JSON ([`codec`]).
//! - `GET /api/keymap`: the key table whose indices are the wire key ids.
//! - `POST /api/hid/paste`: type text (US layout) as key events.
//! - `POST /api/hid/reset`: release everything, pulse the MCU reset line, wait for the MCU
//!   to answer again (at most one every [`RESET_MIN_INTERVAL`]).
//!
//! All routes are under `/api/`, so `auth::protect` requires a login session
//! (and a same-origin `Origin` on the upgrade). The socket ends, releasing every
//! key and button the client held, on close, on logout/idle timeout
//! (`Session::closed`) and on a send that stalls.
//!
//! # Video state
//!
//! The "video" message is fed through [`Control::set_video`] by
//! `web::feed_video_state`, which maps the `video::PipelineHandle`'s `stats().signal`
//! and the frame size to a [`VideoState`] whenever they change. While capture is not
//! running (it starts with the first viewer) the signal is `idle`, not `lost`.

// `set_video` and the encoder are for the WebRTC task and tests.
#![allow(dead_code, unused_imports)]

mod client_log;
pub mod codec;
mod digitizer;
mod dispatch;
pub mod keep_awake;
pub(crate) mod paste;
pub mod pointer;
pub mod wake;

#[cfg(test)]
mod tests;

use crate::auth::Session;
use crate::config;
use crate::hid::{HidBackend, HidEvent, Key, MouseButton};
use crate::web::Peer;
use axum::{
    extract::{
        ws::{Message, WebSocket, WebSocketUpgrade},
        DefaultBodyLimit, Query, State,
    },
    response::{IntoResponse, Response},
    routing::{get, post},
    Json, Router,
};
pub use codec::{still_secs, VideoSignal, VideoState};
use codec::{ClientMsg, InputStats, ServerMsg};
use dispatch::Dispatcher;
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::HashSet;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::watch;

/// A send to the browser that takes longer than this ends the socket.
const SEND_TIMEOUT: Duration = Duration::from_secs(5);
const PASTE_MAX_BYTES: usize = 64 * 1024;
const PASTE_MAX_DELAY_MS: u64 = 1000;
/// At most one HID reset this often (all clients together).
pub const RESET_MIN_INTERVAL: Duration = Duration::from_secs(3);
/// How long `POST /api/hid/reset` waits for the MCU to answer after the pulse.
const RESET_TIMEOUT: Duration = Duration::from_secs(15);
/// `hid_stats` is sent to each control socket this often (when it changed).
const HID_STATS_EVERY: Duration = Duration::from_secs(2);
/// `input_stats` is sent to a control socket within this long of a change.
const INPUT_STATS_EVERY: Duration = Duration::from_millis(500);

#[derive(Clone)]
pub struct Control(Arc<Inner>);

struct Inner {
    hid: Arc<dyn HidBackend>,
    cfg: config::Control,
    video: watch::Sender<VideoState>,
    clients: watch::Sender<usize>,
    /// One paste at a time.
    paste: tokio::sync::Mutex<()>,
    reset_gate: std::sync::Mutex<ResetGate>,
    /// Start of the last "wake target" action (rate limit).
    wake_last: std::sync::Mutex<Option<Instant>>,
    /// The newest absolute pointer position any client sent: the wake nudge returns to it.
    last_abs: std::sync::Mutex<Option<(i16, i16)>>,
    /// The helper's status when functions come from a helper (docs/link.md); `None` otherwise.
    helper: watch::Sender<Option<crate::link::proto::HelperStatus>>,
    /// Pointer mode and absolute area, shared by every client (`/api/hid/pointer`).
    pointer: watch::Sender<crate::hid::PointerSettings>,
    pointer_store: pointer::Store,
    /// Black bars around the picture, from its samples; the conclusion is `pointer.content`.
    bars: std::sync::Mutex<crate::video::bars::Tracker>,
    /// Keep-awake (`/api/hid/keep_awake`): this device's engine, or the one that forwards to
    /// the USB helper.
    keep_awake: Arc<crate::hid::keep_awake::KeepAwake>,
    keep_awake_store: pointer::Store,
}

/// Rate limit for HID resets: one at a time, and starts at least `min` apart.
#[derive(Debug)]
pub(crate) struct ResetGate {
    min: Duration,
    last: Option<Instant>,
    running: bool,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum GateRefusal {
    /// A reset is in progress.
    Running,
    /// Too soon after the last one; wait this long.
    TooSoon(Duration),
}

impl ResetGate {
    pub(crate) fn new(min: Duration) -> Self {
        Self {
            min,
            last: None,
            running: false,
        }
    }
    /// Start one; `Ok` carries the previous start for [`Self::undo`].
    pub(crate) fn try_start(&mut self, now: Instant) -> Result<Option<Instant>, GateRefusal> {
        if self.running {
            return Err(GateRefusal::Running);
        }
        if let Some(l) = self.last {
            let since = now.saturating_duration_since(l);
            if since < self.min {
                return Err(GateRefusal::TooSoon(self.min - since));
            }
        }
        let prev = self.last.replace(now);
        self.running = true;
        Ok(prev)
    }
    /// The reset could not start at all (no reset line): it does not count for the rate.
    pub(crate) fn undo(&mut self, prev: Option<Instant>) {
        self.last = prev;
        self.running = false;
    }
    pub(crate) fn finish(&mut self) {
        self.running = false;
    }
}

impl Inner {
    /// A position of the picture (the page's), through the picture inside black bars when
    /// there are any, then into the pointer area.
    fn map_abs(&self, x: i16, y: i16) -> (i16, i16) {
        let p = *self.pointer.borrow();
        let frame = {
            let v = self.video.borrow();
            (v.width, v.height)
        };
        let (x, y) = p.through_content(x, y, frame);
        if p.area.is_full() {
            return (x, y);
        }
        p.area.map(x, y, frame)
    }

    /// A position of the target's display (already through the bars, as the MCP tools map
    /// their own), into the pointer area.
    fn map_area(&self, x: i16, y: i16) -> (i16, i16) {
        let area = self.pointer.borrow().area;
        if area.is_full() {
            return (x, y);
        }
        let v = self.video.borrow();
        area.map(x, y, (v.width, v.height))
    }

    /// The backend's counters with the keep-awake status.
    fn hid_stats(&self) -> crate::hid::HidStats {
        let mut s = self.hid.stats();
        s.keep_awake = Some(self.keep_awake.status_now());
        s
    }
}

impl Control {
    pub fn new(hid: Arc<dyn HidBackend>, cfg: config::Control) -> Self {
        let keep_awake = crate::hid::keep_awake::KeepAwake::new(
            Some(hid.clone()),
            crate::hid::keep_awake::Settings::default(),
        );
        Self(Arc::new(Inner {
            hid,
            cfg,
            video: watch::channel(VideoState::placeholder()).0,
            clients: watch::channel(0).0,
            paste: tokio::sync::Mutex::new(()),
            reset_gate: std::sync::Mutex::new(ResetGate::new(RESET_MIN_INTERVAL)),
            wake_last: std::sync::Mutex::new(None),
            last_abs: std::sync::Mutex::new(None),
            helper: watch::channel(None).0,
            pointer: watch::channel(Default::default()).0,
            pointer_store: Default::default(),
            bars: Default::default(),
            keep_awake,
            keep_awake_store: Default::default(),
        }))
    }

    /// Start with these pointer settings. Call before the control is shared.
    pub fn with_pointer(mut self, settings: crate::hid::PointerSettings) -> Self {
        let inner = Arc::get_mut(&mut self.0).expect("with_pointer before the control is shared");
        inner.pointer.send_replace(settings);
        self
    }

    /// Start keep-awake with these settings. `forward`: the pointer comes from the USB helper,
    /// which runs it; this device only forwards the settings (docs/link.md). Call before the
    /// control is shared.
    pub fn with_keep_awake(
        mut self,
        settings: crate::hid::keep_awake::Settings,
        forward: bool,
    ) -> Self {
        let inner =
            Arc::get_mut(&mut self.0).expect("with_keep_awake before the control is shared");
        inner.keep_awake =
            crate::hid::keep_awake::KeepAwake::new((!forward).then(|| inner.hid.clone()), settings);
        self
    }

    /// The keep-awake engine.
    pub fn keep_awake(&self) -> Arc<crate::hid::keep_awake::KeepAwake> {
        self.0.keep_awake.clone()
    }

    /// Run keep-awake: its timer when it moves a pointer here, and (`follow_pointer`) keep its
    /// geometry in step with the pointer settings, the HID state and the picture's size. A
    /// helper takes its geometry from the primary instead.
    pub fn start_keep_awake(&self, follow_pointer: bool) {
        self.0.keep_awake.spawn();
        if follow_pointer {
            tokio::spawn(keep_awake::follow_geometry(self.clone()));
        }
    }

    /// Whether any viewer streams the picture now (WebRTC, MJPEG, remote): what keep-awake's
    /// `on_stream` waits for.
    pub fn set_streaming(&self, on: bool) {
        self.0.keep_awake.set_streaming(on);
    }

    /// The pointer settings in effect.
    pub fn pointer(&self) -> crate::hid::PointerSettings {
        *self.0.pointer.borrow()
    }

    /// A look at the picture ([`crate::video::bars::watch`], an MCP screenshot): the bars in
    /// force follow it, and every viewer hears of a change (`pointer` message). In memory only.
    pub fn observe_bars(&self, s: crate::video::bars::Sample) {
        let now = self
            .0
            .bars
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(s);
        self.0.pointer.send_if_modified(|p| {
            if p.content == now {
                return false;
            }
            match now {
                Some(c) => tracing::info!(
                    "video: picture {}x{} at {},{} inside black bars of {}x{}",
                    c.area.w,
                    c.area.h,
                    c.area.x,
                    c.area.y,
                    c.width,
                    c.height
                ),
                None => tracing::info!("video: no black bars around the picture"),
            }
            p.content = now;
            true
        });
    }

    /// The HID backend input goes to.
    pub fn hid(&self) -> Arc<dyn HidBackend> {
        self.0.hid.clone()
    }

    /// Publish the helper's status to every control socket (`helper` message).
    pub fn set_helper(&self, s: crate::link::proto::HelperStatus) {
        self.0.helper.send_replace(Some(s));
    }

    /// Publish the video state to every connected control socket.
    pub fn set_video(&self, v: VideoState) {
        self.0.video.send_replace(v);
    }

    /// Control sockets currently open.
    pub fn clients(&self) -> usize {
        *self.0.clients.borrow()
    }
}

pub fn routes(ctrl: Control) -> Router {
    Router::new()
        .route("/api/control", get(control_ws))
        .route("/api/keymap", get(keymap))
        .route(
            "/api/client-log",
            post(client_log::post).layer(DefaultBodyLimit::max(client_log::MAX_BODY)),
        )
        .route(
            "/api/hid/paste",
            post(paste_text).layer(DefaultBodyLimit::max(PASTE_MAX_BYTES)),
        )
        .route("/api/hid/reset", post(reset_hid))
        .route("/api/hid/wake", post(wake::wake_target))
        .route(
            "/api/hid/digitizer",
            axum::routing::put(digitizer::put_digitizer),
        )
        .route(
            "/api/hid/pointer",
            get(pointer::get_pointer).put(pointer::put_pointer),
        )
        .route(
            "/api/hid/keep_awake",
            get(keep_awake::get_keep_awake).put(keep_awake::put_keep_awake),
        )
        .with_state(ctrl)
}

async fn keymap() -> Json<Value> {
    let keys: Vec<&str> = Key::all().map(|k| k.web_name()).collect();
    Json(json!({ "keys": keys }))
}

async fn control_ws(
    State(ctrl): State<Control>,
    Peer(peer): Peer,
    session: Session,
    ws: WebSocketUpgrade,
) -> Response {
    let peer = peer.map(|a| a.to_string()).unwrap_or_else(|| "?".into());
    ws.max_message_size(4096)
        .max_frame_size(4096)
        .on_upgrade(move |sock| serve(ctrl, session, Ws(sock), peer))
}

/// What one control socket received, for the log (input kinds only, never which keys).
#[derive(Default)]
struct Tally {
    pings: u64,
    keys: u64,
    key_presses: u64,
    buttons: u64,
    moves: u64,
    wheel: u64,
    ignored: u64,
}

/// Input this often at most per socket gets an info line while it is flowing.
const TALLY_EVERY: Duration = Duration::from_secs(5);

impl Tally {
    fn count(&mut self, ev: &HidEvent) {
        match ev {
            HidEvent::Key { down, .. } => {
                self.keys += 1;
                self.key_presses += u64::from(*down);
            }
            HidEvent::MouseButton { .. } => self.buttons += 1,
            HidEvent::MouseAbs { .. } | HidEvent::MouseRel { .. } => self.moves += 1,
            // Pen and touch samples count as moves for the page.
            HidEvent::Pen(_) | HidEvent::Touch(_) => self.moves += 1,
            HidEvent::Wheel { .. } => self.wheel += 1,
            _ => {}
        }
    }
    fn input(&self) -> u64 {
        self.keys + self.buttons + self.moves + self.wheel
    }
    fn describe(&self) -> String {
        format!(
            "{} mouse moves, {} button events, {} wheel steps, {} key events, {} pings, {} ignored",
            self.moves, self.buttons, self.wheel, self.keys, self.pings, self.ignored
        )
    }
}

impl Tally {
    /// The figures for the browser, with the ages of the last key and last input.
    fn input_stats(&self, last_key: Option<Instant>, last_input: Option<Instant>) -> InputStats {
        let age = |t: Option<Instant>| {
            t.map(|t| t.elapsed().as_millis().min(u128::from(u64::MAX)) as u64)
        };
        InputStats {
            keys: self.keys,
            key_presses: self.key_presses,
            moves: self.moves,
            buttons: self.buttons,
            wheel: self.wheel,
            last_key_age_ms: age(last_key),
            last_input_age_ms: age(last_input),
        }
    }
    fn counts(&self) -> [u64; 5] {
        [
            self.keys,
            self.key_presses,
            self.moves,
            self.buttons,
            self.wheel,
        ]
    }
}

/// Counts a socket in `clients` while alive.
struct ClientGuard<'a>(&'a watch::Sender<usize>);
impl<'a> ClientGuard<'a> {
    fn new(tx: &'a watch::Sender<usize>) -> Self {
        tx.send_modify(|n| *n += 1);
        Self(tx)
    }
}
impl Drop for ClientGuard<'_> {
    fn drop(&mut self) {
        self.0.send_modify(|n| *n -= 1);
    }
}

/// What a control transport received.
pub enum Incoming {
    /// A binary message: one client message.
    Binary(Vec<u8>),
    /// Anything else (text, ping): only counts as activity.
    Other,
    /// The transport is gone.
    Closed,
}

/// The channel the control protocol runs over: the WebSocket of
/// `GET /api/control`, or the remote tunnel's `control` data channel.
pub trait Transport: Send {
    /// The next message. Must be cancel-safe (used in `select!`).
    fn recv(&mut self) -> impl std::future::Future<Output = Incoming> + Send;
    /// Send one JSON server message; false when the transport is gone.
    fn send_text(&mut self, text: String) -> impl std::future::Future<Output = bool> + Send;
}

struct Ws(WebSocket);

impl Transport for Ws {
    async fn recv(&mut self) -> Incoming {
        match self.0.recv().await {
            None | Some(Err(_)) | Some(Ok(Message::Close(_))) => Incoming::Closed,
            Some(Ok(Message::Binary(b))) => Incoming::Binary(b.into()),
            Some(Ok(_)) => Incoming::Other,
        }
    }
    async fn send_text(&mut self, text: String) -> bool {
        matches!(self.0.send(Message::Text(text.into())).await, Ok(()))
    }
}

async fn send(sock: &mut impl Transport, m: &ServerMsg) -> bool {
    matches!(
        tokio::time::timeout(SEND_TIMEOUT, sock.send_text(m.to_json())).await,
        Ok(true)
    )
}

/// What one client holds down, so it can be released.
#[derive(Default)]
struct Held {
    keys: HashSet<Key>,
    buttons: HashSet<MouseButton>,
    /// The pen's last sample while it is in range.
    pen: Option<crate::hid::PenSample>,
    /// Some finger is down.
    touch: bool,
}

impl Held {
    fn track(&mut self, ev: &HidEvent) {
        match *ev {
            HidEvent::Key { key, down } => {
                if down {
                    self.keys.insert(key);
                } else {
                    self.keys.remove(&key);
                }
            }
            HidEvent::MouseButton { button, down } => {
                if down {
                    self.buttons.insert(button);
                } else {
                    self.buttons.remove(&button);
                }
            }
            HidEvent::Pen(p) => self.pen = p.in_range().then_some(p),
            HidEvent::Touch(f) => self.touch = f.any_down(),
            _ => {}
        }
    }

    fn release_events(&mut self) -> Vec<HidEvent> {
        let mut out: Vec<HidEvent> = self
            .keys
            .drain()
            .map(|key| HidEvent::Key { key, down: false })
            .collect();
        out.extend(self.buttons.drain().map(|button| HidEvent::MouseButton {
            button,
            down: false,
        }));
        // The pen leaves range where it was; every finger lifts.
        if let Some(p) = self.pen.take() {
            out.push(HidEvent::Pen(p.out_of_range()));
        }
        if std::mem::take(&mut self.touch) {
            out.push(HidEvent::Touch(crate::hid::TouchFrame::empty()));
        }
        out
    }
}

/// Run the control protocol on `sock` for a logged-in client until it
/// closes or the login ends. `peer` is for the log.
pub async fn serve(ctrl: Control, session: Session, mut sock: impl Transport, peer: String) {
    let inner = &*ctrl.0;
    let Ok(disp) = Dispatcher::new(inner.hid.clone()) else {
        tracing::error!("control: cannot start the HID thread");
        return;
    };
    let _guard = ClientGuard::new(&inner.clients);
    let opened = Instant::now();
    tracing::info!(
        "control: socket from {peer} open ({} open now)",
        *inner.clients.borrow()
    );
    let mut total = Tally::default();
    let mut window = Tally::default();
    let mut window_start = Instant::now();
    let mut held = Held::default();
    let mut last_key: Option<Instant> = None;
    let mut last_input: Option<Instant> = None;
    let mut sent_counts = total.counts();
    let mut input_tick = tokio::time::interval(INPUT_STATS_EVERY);
    input_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut hid_rx = inner.hid.state();
    let mut video_rx = inner.video.subscribe();
    let mut clients_rx = inner.clients.subscribe();
    let mut helper_rx = inner.helper.subscribe();
    let mut pointer_rx = inner.pointer.subscribe();
    let mut ka_rx = inner.keep_awake.status();
    ka_rx.borrow_and_update();
    let pointer_now = *pointer_rx.borrow_and_update();
    let helper_now = helper_rx.borrow_and_update().clone();
    let hid_now = hid_rx.borrow_and_update().clone();
    let video_now = video_rx.borrow_and_update().clone();
    let clients_now = *clients_rx.borrow_and_update();
    let mut last_stats = inner.hid_stats();
    let mut stats_tick = tokio::time::interval(HID_STATS_EVERY);
    stats_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    stats_tick.reset();
    let pointer_info = pointer::PointerInfo::new(&pointer_now, &hid_now);
    for m in [
        ServerMsg::Hid {
            state: pointer_now.view(&hid_now),
        },
        ServerMsg::HidStats {
            stats: last_stats.clone(),
        },
        ServerMsg::Video { state: video_now },
        ServerMsg::Clients { count: clients_now },
        ServerMsg::InputStats {
            stats: total.input_stats(None, None),
        },
        ServerMsg::Pointer {
            state: pointer_info,
        },
        ServerMsg::KeepAwake {
            state: keep_awake::info(inner),
        },
    ]
    .into_iter()
    .chain(helper_now.map(|state| ServerMsg::Helper { state }))
    {
        if !send(&mut sock, &m).await {
            return;
        }
    }

    loop {
        let out = tokio::select! {
            _ = session.closed() => break,
            m = sock.recv() => {
                let bin = match m {
                    Incoming::Closed => break,
                    Incoming::Binary(b) => b,
                    // Text, ping and pong: only counts as activity.
                    Incoming::Other => { session.touch(); continue; }
                };
                session.touch();
                if window.input() > 0 && window_start.elapsed() >= TALLY_EVERY {
                    tracing::info!(
                        "control: {peer}: last {:.0} s: {}",
                        window_start.elapsed().as_secs_f64(),
                        window.describe()
                    );
                    window = Tally::default();
                    window_start = Instant::now();
                } else if window.input() == 0 {
                    window_start = Instant::now();
                }
                match codec::decode(&bin) {
                    Err(e) => {
                        tracing::debug!("control: ignoring message: {e}");
                        total.ignored += 1;
                        window.ignored += 1;
                        continue;
                    }
                    Ok(ClientMsg::Ping(t)) => {
                        total.pings += 1;
                        window.pings += 1;
                        Some(ServerMsg::Pong { t })
                    }
                    Ok(ClientMsg::ReleaseAll) => {
                        for ev in held.release_events() {
                            disp.push(ev).await;
                        }
                        continue;
                    }
                    Ok(msg) => {
                        for mut ev in msg.hid_events() {
                            let now = Instant::now();
                            last_input = Some(now);
                            match ev {
                                HidEvent::Key { .. } => last_key = Some(now),
                                HidEvent::MouseAbs { x, y } => {
                                    // Into the part of the target's range the captured display covers.
                                    let (x, y) = inner.map_abs(x, y);
                                    ev = HidEvent::MouseAbs { x, y };
                                    *inner.last_abs.lock().unwrap_or_else(|e| e.into_inner()) = Some((x, y));
                                }
                                // Pen and touch positions are mapped as the absolute pointer's.
                                HidEvent::Pen(ref mut p) => (p.x, p.y) = inner.map_abs(p.x, p.y),
                                HidEvent::Touch(ref mut f) => {
                                    for c in f.contacts_mut() {
                                        (c.x, c.y) = inner.map_abs(c.x, c.y);
                                    }
                                }
                                _ => {}
                            }
                            // Stops a keep-awake circle (putting the pointer back) before
                            // this event reaches the backend.
                            inner.keep_awake.user_input(Some(&ev));
                            total.count(&ev);
                            window.count(&ev);
                            held.track(&ev);
                            disp.push(ev).await;
                        }
                        continue;
                    }
                }
            }
            r = hid_rx.changed() => {
                if r.is_err() { break; }
                let s = *pointer_rx.borrow();
                Some(ServerMsg::Hid { state: s.view(&hid_rx.borrow_and_update()) })
            }
            r = pointer_rx.changed() => {
                if r.is_err() { break; }
                let s = *pointer_rx.borrow_and_update();
                let hid_now = hid_rx.borrow().clone();
                let info = ServerMsg::Pointer { state: pointer::PointerInfo::new(&s, &hid_now) };
                if !send(&mut sock, &info).await { break; }
                Some(ServerMsg::Hid { state: s.view(&hid_now) })
            }
            r = video_rx.changed() => {
                if r.is_err() { break; }
                Some(ServerMsg::Video { state: video_rx.borrow_and_update().clone() })
            }
            r = ka_rx.changed() => {
                if r.is_err() { break; }
                ka_rx.borrow_and_update();
                Some(ServerMsg::KeepAwake { state: keep_awake::info(inner) })
            }
            r = helper_rx.changed() => {
                if r.is_err() { break; }
                helper_rx.borrow_and_update().clone().map(|state| ServerMsg::Helper { state })
            }
            r = clients_rx.changed() => {
                if r.is_err() { break; }
                Some(ServerMsg::Clients { count: *clients_rx.borrow_and_update() })
            }
            _ = input_tick.tick() => {
                if total.counts() == sent_counts {
                    None
                } else {
                    sent_counts = total.counts();
                    Some(ServerMsg::InputStats { stats: total.input_stats(last_key, last_input) })
                }
            }
            _ = stats_tick.tick() => {
                let s = inner.hid_stats();
                if s == last_stats {
                    None
                } else {
                    last_stats = s.clone();
                    Some(ServerMsg::HidStats { stats: s })
                }
            }
        };
        if let Some(m) = out {
            if !send(&mut sock, &m).await {
                break;
            }
        }
    }

    tracing::info!(
        "control: socket from {peer} closed after {:.0} s: {}",
        opened.elapsed().as_secs_f64(),
        total.describe()
    );
    // Release whatever this client still holds; when it was the last one, clear.
    for ev in held.release_events() {
        inner.keep_awake.released(&ev);
        disp.push_now(ev);
    }
    if inner.clients.borrow().saturating_sub(1) == 0 {
        inner.keep_awake.released(&HidEvent::Clear);
        disp.push_now(HidEvent::Clear);
    }
    disp.close();
}

#[derive(Deserialize)]
struct PasteQuery {
    delay_ms: Option<u64>,
}

/// Presses keys and releases whatever is still down when dropped (client gone mid-paste).
struct Typist<'a> {
    hid: &'a dyn HidBackend,
    down: Vec<Key>,
}

impl Typist<'_> {
    fn press(&mut self, k: Key) {
        self.hid.key(k, true);
        self.down.push(k);
    }
    fn release(&mut self, k: Key) {
        self.hid.key(k, false);
        self.down.retain(|&d| d != k);
    }
}

impl Drop for Typist<'_> {
    fn drop(&mut self) {
        for &k in self.down.iter().rev() {
            self.hid.key(k, false);
        }
    }
}

async fn paste_text(
    State(ctrl): State<Control>,
    session: Session,
    Query(q): Query<PasteQuery>,
    text: String,
) -> Response {
    let r = ctrl
        .type_text(&text, q.delay_ms, || session.touch(), session.closed())
        .await;
    Json(json!({ "typed": r.typed, "skipped": r.skipped, "aborted": r.aborted })).into_response()
}

/// What [`Control::type_text`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Typed {
    pub typed: usize,
    /// Characters not on a US keyboard (carriage returns are not counted).
    pub skipped: usize,
    /// `stop` resolved before the end.
    pub aborted: bool,
}

impl Control {
    /// Type `text` as US-layout key presses, one text at a time (all callers together), with
    /// `delay_ms` (default `control.paste_delay_ms`, at most 1 s) between keys. `touch` runs after
    /// each key; typing ends early, with every key released, when `stop` resolves (or the future
    /// is dropped).
    pub async fn type_text(
        &self,
        text: &str,
        delay_ms: Option<u64>,
        touch: impl Fn(),
        stop: impl std::future::Future<Output = ()>,
    ) -> Typed {
        let inner = &*self.0;
        let delay = Duration::from_millis(
            delay_ms
                .unwrap_or(inner.cfg.paste_delay_ms)
                .min(PASTE_MAX_DELAY_MS),
        );
        let shift = Key::from_web_name("ShiftLeft").expect("key table has ShiftLeft");
        let _one_at_a_time = inner.paste.lock().await;
        let mut typed = 0usize;
        let mut skipped = 0usize;
        let mut t = Typist {
            hid: &*inner.hid,
            down: vec![],
        };
        let work = async {
            for c in text.chars() {
                let Some((k, sh)) = paste::us_key(c) else {
                    if c != '\r' {
                        skipped += 1;
                    }
                    continue;
                };
                inner.keep_awake.user_input(None);
                if sh {
                    t.press(shift);
                }
                t.press(k);
                if !delay.is_zero() {
                    tokio::time::sleep(delay).await;
                }
                t.release(k);
                if sh {
                    t.release(shift);
                }
                typed += 1;
                touch();
                if delay.is_zero() {
                    tokio::task::yield_now().await;
                } else {
                    tokio::time::sleep(delay).await;
                }
            }
        };
        let aborted = tokio::select! {
            _ = work => false,
            _ = stop => true,
        };
        drop(t);
        Typed {
            typed,
            skipped,
            aborted,
        }
    }

    /// Press `keys` in order, hold them `hold`, release them in reverse order (a key combination
    /// such as Ctrl+Alt+Delete). Everything pressed is released also when the future is dropped.
    pub async fn press_combo(&self, keys: &[Key], hold: Duration) {
        let inner = &*self.0;
        let _one_at_a_time = inner.paste.lock().await;
        inner.keep_awake.user_input(None);
        let mut t = Typist {
            hid: &*inner.hid,
            down: vec![],
        };
        for &k in keys {
            t.press(k);
        }
        tokio::time::sleep(hold).await;
        for &k in keys.iter().rev() {
            t.release(k);
        }
    }

    /// An input event from outside a control socket (the MCP tools): an absolute position is
    /// a position of the target's display (the caller maps through black bars itself), mapped
    /// into the pointer area as the page's are.
    pub fn inject(&self, mut ev: HidEvent) {
        let inner = &*self.0;
        if let HidEvent::MouseAbs { x, y } = ev {
            let (x, y) = inner.map_area(x, y);
            ev = HidEvent::MouseAbs { x, y };
            *inner.last_abs.lock().unwrap_or_else(|e| e.into_inner()) = Some((x, y));
        }
        match &mut ev {
            HidEvent::Pen(p) => (p.x, p.y) = inner.map_area(p.x, p.y),
            HidEvent::Touch(f) => {
                for c in f.contacts_mut() {
                    (c.x, c.y) = inner.map_area(c.x, c.y);
                }
            }
            _ => {}
        }
        inner.keep_awake.user_input(Some(&ev));
        let h = &*inner.hid;
        match ev {
            HidEvent::Key { key, down } => h.key(key, down),
            HidEvent::MouseButton { button, down } => h.mouse_button(button, down),
            HidEvent::MouseAbs { x, y } => h.mouse_abs(x, y),
            HidEvent::MouseRel { dx, dy } => h.mouse_rel(dx, dy),
            HidEvent::Wheel { dy } => h.wheel(dy),
            HidEvent::Pen(p) => h.pen(p),
            HidEvent::Touch(f) => h.touch(f),
            HidEvent::Clear => h.clear(),
        }
    }

    /// The "wake target" action (`POST /api/hid/wake`): a Shift tap and a nudge of the pointer
    /// that returns. The same answer as the route's.
    pub async fn wake(&self) -> (axum::http::StatusCode, serde_json::Value) {
        wake::run(&self.0, Instant::now()).await
    }

    /// Whether the pointer is absolute now (the page's choice, `[hid] pointer`, and what the
    /// backend takes).
    pub fn pointer_absolute(&self) -> bool {
        let st = self.0.hid.state().borrow().clone();
        self.pointer()
            .absolute(st.mouse_absolute, st.mouse_switchable)
    }

    /// The video state the control sockets see.
    pub fn video(&self) -> VideoState {
        self.0.video.borrow().clone()
    }

    /// The HID backend's state now.
    pub fn hid_state(&self) -> crate::hid::HidState {
        self.0.hid.state().borrow().clone()
    }

    /// The USB helper's status, when functions come from one.
    pub fn helper_status(&self) -> Option<crate::link::proto::HelperStatus> {
        self.0.helper.borrow().clone()
    }
}

/// Marks the reset gate free again when the request ends (also when the client goes away).
struct GateGuard<'a>(&'a std::sync::Mutex<ResetGate>);
impl Drop for GateGuard<'_> {
    fn drop(&mut self) {
        self.0.lock().unwrap_or_else(|e| e.into_inner()).finish();
    }
}

fn reset_reply(status: axum::http::StatusCode, body: Value) -> Response {
    (status, Json(body)).into_response()
}

/// HTTP status for a reset error code.
fn reset_status(code: &str) -> axum::http::StatusCode {
    use axum::http::StatusCode;
    match code {
        "helper_not_connected" => StatusCode::SERVICE_UNAVAILABLE,
        "failed" => StatusCode::BAD_GATEWAY,
        _ => StatusCode::CONFLICT,
    }
}

/// `POST /api/hid/reset`, body empty or `{"level": "reset" | "replug"}`: reset the HID of
/// whichever device serves the keyboard and pointer (this one or the USB helper). Replies
/// `{"ok": true, "by", "level", "message", "took_ms", "state"}` or
/// `{"ok": false, "by", "level", "code", "error", ...}`.
async fn reset_hid(State(ctrl): State<Control>, body: axum::body::Bytes) -> Response {
    use axum::http::{header, StatusCode};
    let inner = &*ctrl.0;
    #[derive(serde::Deserialize, Default)]
    struct Req {
        #[serde(default)]
        level: crate::hid::ResetLevel,
    }
    let req: Req = if body.iter().all(u8::is_ascii_whitespace) {
        Req::default()
    } else {
        match serde_json::from_slice(&body) {
            Ok(r) => r,
            Err(e) => {
                return reset_reply(
                    StatusCode::BAD_REQUEST,
                    json!({"ok": false, "code": "bad_request",
                           "error": format!("level must be \"reset\" or \"replug\": {e}")}),
                )
            }
        }
    };
    let level = req.level;
    let by = inner.hid.stats().reset_by.unwrap_or_else(|| "local".into());
    let started = Instant::now();
    let refused = inner
        .reset_gate
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .try_start(started);
    let prev = match refused {
        Ok(p) => p,
        Err(GateRefusal::Running) => {
            return reset_reply(
                StatusCode::CONFLICT,
                json!({"ok": false, "code": "busy", "by": by, "level": level,
                       "error": "A HID reset is already in progress"}),
            )
        }
        Err(GateRefusal::TooSoon(d)) => {
            let secs = d.as_secs_f64().ceil().max(1.0) as u64;
            let mut r = reset_reply(
                StatusCode::TOO_MANY_REQUESTS,
                json!({"ok": false, "code": "rate_limited", "retry_after": secs, "by": by,
                       "level": level,
                       "error": format!("Wait {secs} s before resetting the HID again")}),
            );
            r.headers_mut()
                .insert(header::RETRY_AFTER, secs.to_string().parse().unwrap());
            return r;
        }
    };
    let guard = GateGuard(&inner.reset_gate);
    let done = match inner.hid.reset(level) {
        Ok(rx) => rx,
        Err(e) => {
            std::mem::forget(guard);
            inner
                .reset_gate
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .undo(prev);
            tracing::warn!("control: HID reset ({}) refused: {e}", level.name());
            return reset_reply(
                reset_status(e.code()),
                json!({"ok": false, "code": e.code(), "by": by, "level": level,
                       "error": e.to_string()}),
            );
        }
    };
    tracing::info!(
        "control: HID reset ({}) requested, done by {by}",
        level.name()
    );
    let res = tokio::time::timeout(RESET_TIMEOUT, done).await;
    let took_ms = started.elapsed().as_millis() as u64;
    let state = inner.hid.state().borrow().clone();
    let (status, code, error) = match res {
        Ok(Ok(Ok(message))) => {
            tracing::info!("control: HID reset done by {by} in {took_ms} ms: {message}");
            return reset_reply(
                StatusCode::OK,
                json!({"ok": true, "by": by, "level": level, "message": message,
                       "took_ms": took_ms, "state": state}),
            );
        }
        Ok(Ok(Err(e))) => (reset_status(e.code()), e.code(), e.to_string()),
        Ok(Err(_)) => (
            StatusCode::SERVICE_UNAVAILABLE,
            "stopped",
            "The HID backend stopped".to_string(),
        ),
        Err(_) => (
            StatusCode::GATEWAY_TIMEOUT,
            "timeout",
            format!(
                "The HID did not finish the reset within {} s",
                RESET_TIMEOUT.as_secs()
            ),
        ),
    };
    tracing::warn!("control: HID reset by {by}: {error}");
    reset_reply(
        status,
        json!({"ok": false, "code": code, "error": error, "by": by, "level": level,
               "took_ms": took_ms, "state": state}),
    )
}
