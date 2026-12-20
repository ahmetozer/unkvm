// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Ahmet OZER

//! The application side of a tunnel: the `api` channel into the axum
//! router, the `control` channel into the control protocol, the `mjpeg`
//! channel into an MJPEG viewer (`web::mjpeg::serve`).
//!
//! Login: the tunnel keeps the session token like a cookie jar. A response's
//! `Set-Cookie: unkvm_session=...` is taken out and stored; every later
//! request through this tunnel gets `Cookie: unkvm_session=...` added, so the
//! existing guard and `POST /api/login` work unchanged (the login limiter is
//! keyed on the tunnel's real UDP/TCP source address, passed as
//! `ConnectInfo`). The token never reaches the page. When the tunnel ends,
//! its login session is ended too (a new dial logs in again).

use super::frame::{self, ReqHead, ResHead};
use crate::auth::{self, Auth};
use crate::control::{self, Control, Incoming};
use crate::web::mjpeg;
use crate::webrtc::tunnel::{Pressure, STREAM_API, STREAM_CAMERA, STREAM_CONTROL, STREAM_MJPEG};
use crate::webrtc::{TunnelConn, TunnelEvent, TunnelOut};
use axum::body::{Body, HttpBody};
use axum::extract::ConnectInfo;
use axum::http::{header, HeaderName, HeaderValue, Method, Request, Uri};
use axum::Router;
use std::collections::HashMap;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use tokio::sync::mpsc;
use tower_service::Service;

/// Requests of one tunnel being handled at once.
pub const MAX_IN_FLIGHT: usize = 8;
/// Largest request body (all of it is collected before the route runs; the
/// largest body any route takes is 64 KiB).
pub const MAX_REQUEST_BODY: usize = 1 << 20;
/// Bytes of request bodies being collected at once per tunnel.
pub const MAX_COLLECTING: usize = 2 << 20;
/// Control messages from the browser waiting for the control loop.
const CONTROL_QUEUE: usize = 64;
/// MJPEG viewer messages (acks, caps) waiting for its loop.
const MJPEG_QUEUE: usize = 64;
/// MJPEG messages that may wait for their ack at once on the data channel.
/// More than one keeps the link busy across a round trip; the send buffer's
/// low-water mark is what bounds the delay.
pub const MJPEG_WINDOW: usize = 4;
/// Largest text message accepted on `mjpeg`.
const MJPEG_MAX_TEXT: usize = 1024;
/// The Host the router sees for tunnelled requests.
pub const TUNNEL_HOST: &str = "unkvm.tunnel";

/// Request extension: the request came through this tunnel.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ViaTunnel(pub u64);

/// Response extension: close the tunnel the request came through once the answer is sent.
#[derive(Debug, Clone, Copy)]
pub struct CloseTunnelAfter;

/// How long after such an answer the tunnel is closed (time for it to reach the browser).
pub const CLOSE_AFTER_ANSWER: std::time::Duration = std::time::Duration::from_secs(1);

/// Shared by every tunnel.
#[derive(Clone)]
pub struct Deps {
    pub app: Router,
    pub auth: Auth,
    pub ctrl: Control,
    pub mjpeg: mjpeg::Source,
    /// The viewer's camera towards the target (the `camera` channel).
    pub camera: Option<crate::camera::Camera>,
}

/// Accept tunnels until the engine drops the sender.
pub async fn run(mut accept: mpsc::Receiver<TunnelConn>, deps: Deps) {
    while let Some(conn) = accept.recv().await {
        tokio::spawn(tunnel(conn, deps.clone()));
    }
}

/// A request whose body is being collected.
struct Collecting {
    head: ReqHead,
    body: Vec<u8>,
}

/// The session token of this tunnel's login.
type Jar = Arc<Mutex<Option<String>>>;

async fn tunnel(mut conn: TunnelConn, deps: Deps) {
    let out = conn.out.clone();
    let peer = conn.peer;
    let id = conn.id;
    let jar: Jar = Arc::new(Mutex::new(None));
    let mut collecting: HashMap<u32, Collecting> = HashMap::new();
    let mut collecting_bytes = 0usize;
    let mut tasks: HashMap<u32, tokio::task::JoinHandle<()>> = HashMap::new();
    let (done_tx, mut done_rx) = mpsc::unbounded_channel::<u32>();
    let mut control_tx: Option<mpsc::Sender<Vec<u8>>> = None;
    let mut mjpeg_tx: Option<mpsc::Sender<String>> = None;
    let mjpeg_seq = Arc::new(AtomicU32::new(0));
    let mut camera: Option<CameraIn> = None;
    let reason = loop {
        let ev = tokio::select! {
            ev = conn.events.recv() => ev,
            Some(rid) = done_rx.recv() => { tasks.remove(&rid); continue; }
        };
        let Some(ev) = ev else {
            break "engine gone".to_owned();
        };
        match ev {
            TunnelEvent::Open(s) => tracing::debug!("remote: tunnel {id}: channel {s} open"),
            TunnelEvent::Closed(why) => break why,
            TunnelEvent::Data {
                stream,
                data,
                binary,
            } => {
                let n = data.len();
                match stream {
                    STREAM_API => on_api(
                        &data,
                        &mut collecting,
                        &mut collecting_bytes,
                        &mut tasks,
                        &done_tx,
                        &out,
                        &deps,
                        &jar,
                        peer,
                    ),
                    STREAM_CONTROL => {
                        on_control(data, &mut control_tx, &out, &deps, &jar, peer).await
                    }
                    STREAM_MJPEG => {
                        let m = Mjpeg {
                            viewer: &mut mjpeg_tx,
                            seq: &mjpeg_seq,
                        };
                        on_mjpeg(data, m, &out, &deps, &jar, peer).await
                    }
                    STREAM_CAMERA => on_camera(data, binary, &mut camera, &out, &deps, &jar, peer),
                    _ => {}
                }
                out.consumed(n);
            }
        }
    };
    tracing::debug!(
        "remote: tunnel {id} ({}) application side ends: {reason}",
        if conn.tcp { "tcp" } else { "udp" }
    );
    for (_, t) in tasks.drain() {
        t.abort();
    }
    drop(control_tx);
    drop(mjpeg_tx); // the viewer loop sees the end and releases its place
    drop(camera); // the camera loop sees the end and releases the camera
    let token = jar.lock().unwrap_or_else(|e| e.into_inner()).take();
    if let Some(t) = token {
        if deps.auth.end_session(&t) {
            tracing::info!("remote: tunnel {id} from {peer} closed, its login ended");
        }
    }
    out.close();
}

#[allow(clippy::too_many_arguments)]
fn on_api(
    data: &[u8],
    collecting: &mut HashMap<u32, Collecting>,
    collecting_bytes: &mut usize,
    tasks: &mut HashMap<u32, tokio::task::JoinHandle<()>>,
    done: &mpsc::UnboundedSender<u32>,
    out: &TunnelOut,
    deps: &Deps,
    jar: &Jar,
    peer: SocketAddr,
) {
    let Some(f) = frame::decode(data) else {
        return;
    };
    let reset = |code: &str, msg: &str| {
        let out = out.clone();
        let b = frame::reset(f.id, code, msg);
        tokio::spawn(async move { out.send(STREAM_API, true, b).await });
    };
    match f.kind {
        frame::REQ => {
            if collecting.contains_key(&f.id) || tasks.contains_key(&f.id) {
                return reset("bad_request", "request id in use");
            }
            if tasks.len() + collecting.len() >= MAX_IN_FLIGHT {
                return reset("busy", "too many requests at once on this tunnel");
            }
            if f.payload.len() > frame::MAX_HEAD {
                return reset("bad_request", "request head too large");
            }
            let head: ReqHead = match serde_json::from_slice(f.payload) {
                Ok(h) => h,
                Err(e) => return reset("bad_request", &format!("bad request head: {e}")),
            };
            if f.flags & frame::END != 0 {
                start(f.id, head, Vec::new(), tasks, done, out, deps, jar, peer);
            } else {
                collecting.insert(
                    f.id,
                    Collecting {
                        head,
                        body: Vec::new(),
                    },
                );
            }
        }
        frame::BODY => {
            let Some(c) = collecting.get_mut(&f.id) else {
                return; // cancelled or unknown: ignored
            };
            if c.body.len() + f.payload.len() > MAX_REQUEST_BODY
                || *collecting_bytes + f.payload.len() > MAX_COLLECTING
            {
                if let Some(c) = collecting.remove(&f.id) {
                    *collecting_bytes -= c.body.len();
                }
                return reset("too_large", "request body too large");
            }
            c.body.extend_from_slice(f.payload);
            *collecting_bytes += f.payload.len();
            if f.flags & frame::END != 0 {
                let c = collecting.remove(&f.id).expect("present");
                *collecting_bytes -= c.body.len();
                start(f.id, c.head, c.body, tasks, done, out, deps, jar, peer);
            }
        }
        frame::RESET => {
            if let Some(c) = collecting.remove(&f.id) {
                *collecting_bytes -= c.body.len();
            }
            if let Some(t) = tasks.remove(&f.id) {
                t.abort();
            }
        }
        _ => {}
    }
}

#[allow(clippy::too_many_arguments)]
fn start(
    rid: u32,
    head: ReqHead,
    body: Vec<u8>,
    tasks: &mut HashMap<u32, tokio::task::JoinHandle<()>>,
    done: &mpsc::UnboundedSender<u32>,
    out: &TunnelOut,
    deps: &Deps,
    jar: &Jar,
    peer: SocketAddr,
) {
    let (out, deps, jar, done) = (out.clone(), deps.clone(), jar.clone(), done.clone());
    let t = tokio::spawn(async move {
        let r = handle(rid, head, body, &out, &deps, &jar, peer).await;
        if let Err(e) = r {
            let _ = out
                .send(STREAM_API, true, frame::reset(rid, "bad_request", &e))
                .await;
        }
        let _ = done.send(rid);
    });
    tasks.insert(rid, t);
}

/// Request headers that are not passed on: the tunnel sets these itself
/// (cookie, host, origin) or they belong to the hop (connection, upgrade, ...).
fn dropped_request_header(name: &str) -> bool {
    matches!(
        name,
        "cookie"
            | "host"
            | "origin"
            | "connection"
            | "upgrade"
            | "keep-alive"
            | "transfer-encoding"
            | "te"
            | "trailer"
            | "content-length"
            | "proxy-authorization"
            | "sec-websocket-key"
            | "sec-websocket-version"
    )
}

fn build_request(
    head: ReqHead,
    body: Vec<u8>,
    jar: &Jar,
    peer: SocketAddr,
    tunnel: u64,
) -> Result<Request<Body>, String> {
    let method = Method::from_bytes(head.method.as_bytes()).map_err(|_| "bad method".to_owned())?;
    if !head.path.starts_with('/') {
        return Err("path must start with /".into());
    }
    let uri: Uri = head.path.parse().map_err(|_| "bad path".to_owned())?;
    let mut req = Request::builder().method(method).uri(uri);
    let h = req.headers_mut().ok_or("bad request")?;
    for (k, v) in head.headers {
        let name =
            HeaderName::from_bytes(k.as_bytes()).map_err(|_| format!("bad header name {k}"))?;
        if dropped_request_header(name.as_str()) {
            continue;
        }
        let value = HeaderValue::from_str(&v).map_err(|_| format!("bad value of header {k}"))?;
        h.append(name, value);
    }
    h.insert(header::HOST, HeaderValue::from_static(TUNNEL_HOST));
    if !body.is_empty() {
        h.insert(header::CONTENT_LENGTH, HeaderValue::from(body.len()));
    }
    let token = jar.lock().unwrap_or_else(|e| e.into_inner()).clone();
    if let Some(t) = token {
        let v = HeaderValue::from_str(&format!("{}={t}", auth::COOKIE)).map_err(|_| "token")?;
        h.insert(header::COOKIE, v);
    }
    let mut req = req.body(Body::from(body)).map_err(|e| e.to_string())?;
    req.extensions_mut().insert(ConnectInfo(peer));
    req.extensions_mut().insert(ViaTunnel(tunnel));
    Ok(req)
}

/// The session cookie a response sets: `Some(Some(token))` a login,
/// `Some(None)` a logout (empty value), `None` not touched.
fn set_cookie(v: &str) -> Option<Option<String>> {
    let first = v.split(';').next()?.trim();
    let (k, val) = first.split_once('=')?;
    (k == auth::COOKIE).then(|| (!val.is_empty()).then(|| val.to_owned()))
}

async fn handle(
    rid: u32,
    head: ReqHead,
    body: Vec<u8>,
    out: &TunnelOut,
    deps: &Deps,
    jar: &Jar,
    peer: SocketAddr,
) -> Result<(), String> {
    let req = build_request(head, body, jar, peer, out.id())?;
    let mut app = deps.app.clone();
    let Ok(res) = app.call(req).await;
    let (parts, mut body) = res.into_parts();
    let close_after = parts.extensions.get::<CloseTunnelAfter>().is_some();
    let mut headers = Vec::new();
    for (k, v) in parts.headers.iter() {
        if k == header::SET_COOKIE {
            if let Some(change) = v.to_str().ok().and_then(set_cookie) {
                let old = {
                    let mut j = jar.lock().unwrap_or_else(|e| e.into_inner());
                    std::mem::replace(&mut *j, change.clone())
                };
                // A new login replaces this tunnel's previous one (a refreshed token of the
                // same login does not).
                let same = |o: &String| match &change {
                    Some(n) => o == n || deps.auth.same_login(o, n),
                    None => false,
                };
                if let Some(old) = old.filter(|o| !same(o)) {
                    deps.auth.end_session(&old);
                }
                out.set_authenticated(change.is_some());
            }
            continue; // the token stays in the tunnel
        }
        if let Ok(v) = v.to_str() {
            headers.push((k.as_str().to_owned(), v.to_owned()));
        }
    }
    let head = serde_json::to_vec(&ResHead {
        status: parts.status.as_u16(),
        headers,
    })
    .map_err(|e| e.to_string())?;
    if !out
        .send(STREAM_API, true, frame::encode(frame::RES, 0, rid, &head))
        .await
    {
        return Ok(());
    }
    // Body: chunks of at most frame::CHUNK, the last one flagged END.
    let mut pending: Vec<u8> = Vec::new();
    loop {
        let next = std::future::poll_fn(|cx| Pin::new(&mut body).poll_frame(cx)).await;
        match next {
            Some(Ok(f)) => {
                if let Ok(d) = f.into_data() {
                    pending.extend_from_slice(&d);
                    while pending.len() > frame::CHUNK {
                        let rest = pending.split_off(frame::CHUNK);
                        let chunk = std::mem::replace(&mut pending, rest);
                        if !out
                            .send(STREAM_API, true, frame::encode(frame::BODY, 0, rid, &chunk))
                            .await
                        {
                            return Ok(());
                        }
                    }
                }
            }
            Some(Err(e)) => {
                let _ = out
                    .send(
                        STREAM_API,
                        true,
                        frame::reset(rid, "internal", &e.to_string()),
                    )
                    .await;
                return Ok(());
            }
            None => break,
        }
    }
    out.send(
        STREAM_API,
        true,
        frame::encode(frame::BODY, frame::END, rid, &pending),
    )
    .await;
    if close_after {
        // The answer is in the engine's queue: give it time to reach the browser, then close.
        let out = out.clone();
        tokio::spawn(async move {
            tokio::time::sleep(CLOSE_AFTER_ANSWER).await;
            out.close();
        });
    }
    Ok(())
}

/// The `control` channel's transport for `control::serve`.
struct ChannelTransport {
    rx: mpsc::Receiver<Vec<u8>>,
    out: TunnelOut,
}

impl control::Transport for ChannelTransport {
    async fn recv(&mut self) -> Incoming {
        match self.rx.recv().await {
            Some(b) => Incoming::Binary(b),
            None => Incoming::Closed,
        }
    }
    async fn send_text(&mut self, text: String) -> bool {
        self.out
            .send(STREAM_CONTROL, false, text.into_bytes())
            .await
    }
}

/// The first message on `control` starts the control loop when the tunnel
/// is logged in; without a login it is answered with an error message.
async fn on_control(
    data: Vec<u8>,
    control: &mut Option<mpsc::Sender<Vec<u8>>>,
    out: &TunnelOut,
    deps: &Deps,
    jar: &Jar,
    peer: SocketAddr,
) {
    if let Some(tx) = control.as_ref() {
        if !tx.is_closed() {
            // Input is never dropped: wait for room (the loop takes it quickly).
            if tx.send(data.clone()).await.is_ok() {
                return;
            }
        }
        *control = None;
    }
    let token = jar.lock().unwrap_or_else(|e| e.into_inner()).clone();
    let Some(session) = token.and_then(|t| deps.auth.session_for(&t)) else {
        let msg = serde_json::json!({
            "type": "error", "code": "login_required",
            "error": "log in through the api channel first"
        });
        let out = out.clone();
        tokio::spawn(async move {
            out.send(STREAM_CONTROL, false, msg.to_string().into_bytes())
                .await
        });
        return;
    };
    let (tx, rx) = mpsc::channel(CONTROL_QUEUE);
    let _ = tx.try_send(data);
    *control = Some(tx);
    let t = ChannelTransport {
        rx,
        out: out.clone(),
    };
    tokio::spawn(control::serve(
        deps.ctrl.clone(),
        session,
        t,
        format!("tunnel {peer}"),
    ));
}

/// The `mjpeg` channel's transport for `mjpeg::serve`: pictures go to the
/// engine whole (it cuts them into chunks), held back while the channel's
/// backlog is above its low-water mark.
struct ChannelIo {
    rx: mpsc::Receiver<String>,
    out: TunnelOut,
    /// The last `seq` sent on this tunnel's channel (by any stream).
    seq: Arc<AtomicU32>,
}

impl mjpeg::Backpressure for Pressure {
    fn has_room(&self) -> bool {
        self.mjpeg_has_room()
    }
    fn room(&self) -> &tokio::sync::Notify {
        &self.mjpeg_room
    }
}

impl mjpeg::ViewerIo for ChannelIo {
    async fn recv(&mut self) -> Option<String> {
        self.rx.recv().await
    }
    async fn send_text(&mut self, text: String) -> bool {
        self.out.send(STREAM_MJPEG, false, text.into_bytes()).await
    }
    async fn send_message(&mut self, seq: u32, head: Vec<u8>, jpeg: bytes::Bytes) -> bool {
        self.seq.store(seq, Ordering::Relaxed);
        self.out.send_frame(seq, head, jpeg)
    }
    fn seq_base(&self) -> u32 {
        self.seq.load(Ordering::Relaxed)
    }
    async fn close(&mut self, by_viewer: bool) {
        if by_viewer {
            // The page knows; a late "stopped" could end its next stream.
            return;
        }
        let m = serde_json::json!({ "type": "stopped" });
        let _ = self
            .out
            .send(STREAM_MJPEG, false, m.to_string().into_bytes())
            .await;
    }
    fn transport(&self) -> &'static str {
        mjpeg::TRANSPORT_DATACHANNEL
    }
    fn window(&self) -> usize {
        MJPEG_WINDOW
    }
    fn backpressure(&self) -> Option<Arc<dyn mjpeg::Backpressure>> {
        Some(self.out.pressure().clone())
    }
}

/// A tunnel page's camera: its loop's queue and the frames being reassembled.
struct CameraIn {
    tx: mpsc::Sender<crate::camera::stream::In>,
    chunks: super::chunk::Reassembler,
}

/// Frame messages waiting for the camera loop (the page keeps two unacknowledged).
const CAMERA_QUEUE: usize = 8;

/// A message on `camera` (docs/camera.md): `{"start":true}` (with a login) starts the page's
/// camera loop, binary chunks are reassembled into frame messages for it.
fn on_camera(
    data: Vec<u8>,
    binary: bool,
    cam: &mut Option<CameraIn>,
    out: &TunnelOut,
    deps: &Deps,
    jar: &Jar,
    peer: SocketAddr,
) {
    use crate::camera::stream::In;
    let say = |m: serde_json::Value| {
        let out = out.clone();
        tokio::spawn(async move {
            out.send(STREAM_CAMERA, false, m.to_string().into_bytes())
                .await
        });
    };
    if binary {
        let Some(c) = cam.as_mut() else {
            return;
        };
        for o in c.chunks.push(&data) {
            match o {
                super::chunk::Out::Complete { data, .. } => {
                    if c.tx.try_send(In::Frame(data.into())).is_err() {
                        tracing::debug!("remote: camera frame from {peer} dropped (loop busy)");
                    }
                }
                // Not coming whole: acked so the page's window does not wait for it.
                super::chunk::Out::Discarded(seq) => say(serde_json::json!({ "ack": seq })),
            }
        }
        return;
    }
    if data.len() > MJPEG_MAX_TEXT {
        return;
    }
    let Ok(text) = String::from_utf8(data) else {
        return;
    };
    let v = serde_json::from_str::<serde_json::Value>(&text).unwrap_or_default();
    if v["start"] == true {
        let Some(camera) = deps.camera.clone() else {
            return say(serde_json::json!({
                "type": "error", "code": "no_camera", "error": "no camera on this host"
            }));
        };
        let token = jar.lock().unwrap_or_else(|e| e.into_inner()).clone();
        let Some(session) = token.and_then(|t| deps.auth.session_for(&t)) else {
            return say(serde_json::json!({
                "type": "error", "code": "login_required",
                "error": "log in through the api channel first"
            }));
        };
        // A new loop and a new sequence for every start (the page numbers from 1 again).
        let (tx, rx) = mpsc::channel(CAMERA_QUEUE);
        let _ = tx.try_send(In::Text(text));
        *cam = Some(CameraIn {
            tx,
            chunks: super::chunk::Reassembler::with_limit(crate::camera::stream::MAX_MESSAGE),
        });
        let io = crate::camera::stream::ChannelIo {
            rx,
            out: out.clone(),
        };
        tokio::spawn(crate::camera::stream::serve(
            camera,
            io,
            session,
            format!("tunnel {peer}"),
        ));
        return;
    }
    if let Some(c) = cam.as_ref() {
        let _ = c.tx.try_send(In::Text(text));
    }
}

/// A text message on `mjpeg`: to the running viewer loop, or `{"start": true}`
/// (with a login) starts one. Errors go back as `{"type":"error","code",...}`.
/// A tunnel's MJPEG state: the running viewer's queue, the last seq.
struct Mjpeg<'a> {
    viewer: &'a mut Option<mpsc::Sender<String>>,
    seq: &'a Arc<AtomicU32>,
}

async fn on_mjpeg(
    data: Vec<u8>,
    m: Mjpeg<'_>,
    out: &TunnelOut,
    deps: &Deps,
    jar: &Jar,
    peer: SocketAddr,
) {
    if data.len() > MJPEG_MAX_TEXT {
        return;
    }
    let Ok(text) = String::from_utf8(data) else {
        return;
    };
    let viewer = m.viewer;
    let v = serde_json::from_str::<serde_json::Value>(&text).unwrap_or_default();
    let (start, stop) = (v["start"] == true, v["stop"] == true);
    if start || stop {
        // Ends the running stream, if any: its queue closes, the loop ends
        // and releases its place (a start replaces it with a new one).
        *viewer = None;
    }
    if let Some(tx) = viewer.as_ref() {
        // Acks are never dropped: wait for room (the loop takes them quickly).
        if !tx.is_closed() && tx.send(text.clone()).await.is_ok() {
            return;
        }
        *viewer = None;
    }
    if !start {
        return; // a stop, or a late ack after the stream ended
    }
    let say = |code: &str, error: &str| {
        let msg = serde_json::json!({ "type": "error", "code": code, "error": error });
        let out = out.clone();
        tokio::spawn(async move {
            out.send(STREAM_MJPEG, false, msg.to_string().into_bytes())
                .await
        });
    };
    let token = jar.lock().unwrap_or_else(|e| e.into_inner()).clone();
    let Some(session) = token.and_then(|t| deps.auth.session_for(&t)) else {
        return say("login_required", "log in through the api channel first");
    };
    let who = format!("tunnel {peer}");
    let (slot, sub) = match mjpeg::admit(&deps.mjpeg, &who, mjpeg::TRANSPORT_DATACHANNEL) {
        Ok(x) => x,
        Err(r) => return say(r.code, &r.error),
    };
    let (tx, rx) = mpsc::channel(MJPEG_QUEUE);
    let _ = tx.try_send(text); // the start message may carry the caps
    *viewer = Some(tx);
    let io = ChannelIo {
        rx,
        out: out.clone(),
        seq: m.seq.clone(),
    };
    tokio::spawn(mjpeg::serve(io, sub, session, slot, who));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn set_cookie_parsing() {
        assert_eq!(
            set_cookie("unkvm_session=abc; Path=/; HttpOnly"),
            Some(Some("abc".into()))
        );
        assert_eq!(set_cookie("unkvm_session=; Max-Age=0"), Some(None));
        assert_eq!(set_cookie("other=1"), None);
    }

    #[test]
    fn request_headers_filtered_and_cookie_added() {
        let jar: Jar = Arc::new(Mutex::new(Some("t0k".into())));
        let head = ReqHead {
            method: "POST".into(),
            path: "/api/x?y=1".into(),
            headers: vec![
                ("Cookie".into(), "unkvm_session=evil".into()),
                ("Origin".into(), "https://evil.example".into()),
                ("Content-Type".into(), "application/json".into()),
                ("Upgrade".into(), "websocket".into()),
            ],
        };
        let peer: SocketAddr = "203.0.113.9:5000".parse().unwrap();
        let r = build_request(head, b"{}".to_vec(), &jar, peer, 1).unwrap();
        let h = r.headers();
        assert_eq!(h[header::COOKIE], "unkvm_session=t0k");
        assert!(h.get(header::ORIGIN).is_none());
        assert!(h.get(header::UPGRADE).is_none());
        assert_eq!(h[header::HOST], TUNNEL_HOST);
        assert_eq!(h[header::CONTENT_LENGTH], "2");
        assert_eq!(r.uri().query(), Some("y=1"));
        assert_eq!(
            r.extensions().get::<ConnectInfo<SocketAddr>>().unwrap().0,
            peer
        );
        let bad = ReqHead {
            method: "GET".into(),
            path: "http://x/".into(),
            headers: vec![],
        };
        assert!(build_request(bad, vec![], &jar, peer, 1).is_err());
    }
}
