// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Ahmet OZER

//! Virtual media over the link (docs/virtual-media.md "Over the link", docs/link.md channel
//! 5). When the keyboard and pointer come from a helper, the drive is the helper's (its gadget
//! is the one plugged into the target), and so are `[media] isodir` and the images. The
//! primary's `/api/media` routes ([`routes`]) then send each request, after its own login and
//! CSRF checks, over the link's `media` channel; the helper runs it through its own media
//! routes ([`crate::media::routes`], the very handlers of local mode) and sends the response
//! back. Status codes, headers and bodies are therefore those of local mode.
//!
//! Every message on the channel is binary: a tag (u8), the request's id (u32 BE), a payload.
//!
//! | tag | way | payload |
//! |---|---|---|
//! | 1 `request` | primary to helper | JSON: `method`, `uri`, `headers` |
//! | 2 `data` | both | body bytes (at most [`CHUNK`]) |
//! | 3 `end` | both | none: the body is complete |
//! | 4 `abort` | primary to helper | none: the browser went away; the body breaks off |
//! | 5 `response` | helper to primary | JSON: `status`, `headers` |
//! | 6 `credit` | helper to primary | u32 BE: body bytes the helper's handler took |
//!
//! Flow control: a request's body may be at most [`WINDOW`] bytes ahead of what the helper's
//! handler took (the helper says so with `credit`), so the helper holds at most that much of an
//! upload in memory and the browser's upload is slowed to the helper's disk. On the primary the
//! engine moves the channel's messages into SCTP only while nothing else waits and the channel
//! holds less than [`crate::webrtc::tunnel::BULK_WINDOW`], so input never waits behind more
//! than that of an upload.

use super::proto::{Hello, FEATURE_MEDIA};
use crate::auth::Session;
use crate::media::Media;
use axum::body::{Body, Bytes, HttpBody};
use axum::extract::{Request, State};
use axum::http::{HeaderMap, HeaderName, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::collections::HashMap;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::time::{Duration, Instant};
use tokio::sync::mpsc;

const T_REQUEST: u8 = 1;
const T_DATA: u8 = 2;
const T_END: u8 = 3;
const T_ABORT: u8 = 4;
const T_RESPONSE: u8 = 5;
const T_CREDIT: u8 = 6;

/// Body bytes per `data` message.
pub const CHUNK: usize = 16 * 1024;
/// A body may be this far ahead of what the helper's handler took.
pub const WINDOW: u64 = 256 * 1024;
/// Requests the helper runs at once; more are answered 503 `busy`.
pub const MAX_REQUESTS: usize = 8;
/// Largest response body the primary takes (the status is a few KiB).
const RESPONSE_MAX: usize = 4 << 20;
/// Nothing from the helper about a request for this long: the primary gives up on it (504
/// `helper_timeout`; a page retries an upload from `HEAD`). Long enough for the helper to close
/// an image (`fsync` on an SD card).
pub const ANSWER_TIMEOUT: Duration = Duration::from_secs(60);
/// A long upload keeps the primary's login session alive this often.
const TOUCH_EVERY: Duration = Duration::from_secs(30);
/// Request headers that cross the link (the ones the media handlers read).
const REQUEST_HEADERS: [&str; 5] = [
    "content-type",
    "content-length",
    "content-range",
    crate::media::FINGERPRINT,
    "accept",
];
/// Response headers that do not cross the link (the primary's server sets its own).
const HOP_BY_HOP: [&str; 4] = [
    "content-length",
    "transfer-encoding",
    "connection",
    "keep-alive",
];

/// Why virtual media is off while no helper is connected.
pub const HELPER_OFFLINE: &str = "the USB helper is not connected: virtual media is done by \
     the helper (its USB gadget holds the drive)";

fn msg(tag: u8, id: u32, payload: &[u8]) -> Vec<u8> {
    let mut v = Vec::with_capacity(5 + payload.len());
    v.push(tag);
    v.extend_from_slice(&id.to_be_bytes());
    v.extend_from_slice(payload);
    v
}

fn parse(data: &[u8]) -> Option<(u8, u32, &[u8])> {
    if data.len() < 5 {
        return None;
    }
    let id = u32::from_be_bytes([data[1], data[2], data[3], data[4]]);
    Some((data[0], id, &data[5..]))
}

#[derive(Debug, Serialize, Deserialize)]
struct RequestHead {
    method: String,
    uri: String,
    #[serde(default)]
    headers: Vec<(String, String)>,
}

#[derive(Debug, Serialize, Deserialize)]
struct ResponseHead {
    status: u16,
    #[serde(default)]
    headers: Vec<(String, String)>,
}

fn headers_of(h: &HeaderMap, keep: impl Fn(&str) -> bool) -> Vec<(String, String)> {
    h.iter()
        .filter(|(k, _)| keep(k.as_str()))
        .filter_map(|(k, v)| Some((k.as_str().to_owned(), v.to_str().ok()?.to_owned())))
        .collect()
}

/// What the helper sends back for one request.
enum Reply {
    Head(ResponseHead),
    Data(Vec<u8>),
    End,
    Credit(u64),
}

enum Peer {
    /// No helper connected.
    Down,
    /// A helper that does not serve media (an older unkvm).
    Old(String),
    Up(crate::webrtc::TunnelOut),
}

struct Inner {
    peer: Peer,
    pending: HashMap<u32, mpsc::UnboundedSender<Reply>>,
    next: u32,
}

/// The primary's side: forwards `/api/media` to the connected helper.
pub struct Forward {
    inner: Mutex<Inner>,
}

impl Default for Forward {
    fn default() -> Self {
        Self {
            inner: Mutex::new(Inner {
                peer: Peer::Down,
                pending: HashMap::new(),
                next: 0,
            }),
        }
    }
}

impl Forward {
    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// A helper said hello on the tunnel `out`.
    pub(super) fn up(&self, out: crate::webrtc::TunnelOut, hello: &Hello) {
        let ok = hello
            .features
            .as_ref()
            .is_some_and(|f| f.iter().any(|f| f == FEATURE_MEDIA));
        let mut i = self.lock();
        i.pending.clear();
        i.peer = if ok {
            Peer::Up(out)
        } else {
            Peer::Old(format!(
                "The USB helper runs unkvm {}, which does not support virtual media over the \
                 link; update unkvm on the helper",
                hello.version.as_deref().unwrap_or("?")
            ))
        };
    }

    /// The helper is gone: requests in flight end with 503 `helper_offline`.
    pub(super) fn down(&self) {
        let mut i = self.lock();
        i.peer = Peer::Down;
        i.pending.clear();
    }

    /// A message from the helper on the `media` channel.
    pub(super) fn on_data(&self, data: &[u8]) {
        let Some((tag, id, p)) = parse(data) else {
            return;
        };
        let r = match tag {
            T_RESPONSE => match serde_json::from_slice(p) {
                Ok(h) => Reply::Head(h),
                Err(_) => return,
            },
            T_DATA => Reply::Data(p.to_vec()),
            T_END => Reply::End,
            T_CREDIT if p.len() == 4 => {
                Reply::Credit(u64::from(u32::from_be_bytes([p[0], p[1], p[2], p[3]])))
            }
            _ => return,
        };
        let i = self.lock();
        if let Some(tx) = i.pending.get(&id) {
            let _ = tx.send(r);
        }
    }

    /// A new request to the helper, or the local answer when there is none to ask.
    fn open(self: &Arc<Self>) -> Result<Open, Media> {
        let mut i = self.lock();
        let out = match &i.peer {
            Peer::Down => return Err(Media::off("helper_offline", HELPER_OFFLINE)),
            Peer::Old(why) => return Err(Media::off("helper_unsupported", why.clone())),
            Peer::Up(out) => out.clone(),
        };
        i.next = i.next.wrapping_add(1);
        let id = i.next;
        let (tx, rx) = mpsc::unbounded_channel();
        i.pending.insert(id, tx);
        Ok(Open {
            f: self.clone(),
            id,
            out,
            rx,
            done: false,
        })
    }
}

/// A request in flight; dropped early (the browser went away), it tells the helper.
struct Open {
    f: Arc<Forward>,
    id: u32,
    out: crate::webrtc::TunnelOut,
    rx: mpsc::UnboundedReceiver<Reply>,
    done: bool,
}

impl Open {
    fn send(&self, tag: u8, payload: &[u8]) -> bool {
        self.out.send_bulk(msg(tag, self.id, payload))
    }
}

impl Drop for Open {
    fn drop(&mut self) {
        self.f.lock().pending.remove(&self.id);
        if !self.done {
            self.send(T_ABORT, &[]);
        }
    }
}

fn offline(what: &str) -> Response {
    (
        StatusCode::SERVICE_UNAVAILABLE,
        Json(json!({
            "error": format!("the USB helper disconnected {what}; it continues when the helper is back"),
            "code": "helper_offline",
        })),
    )
        .into_response()
}

/// One `/api/media` request, done by the helper.
async fn forward(State(f): State<Arc<Forward>>, req: Request) -> Response {
    let mut o = match f.open() {
        Ok(o) => o,
        // No helper, or one that cannot: the answers of local mode for that state.
        Err(m) => return local(m, req).await,
    };
    let session = req.extensions().get::<Session>().cloned();
    let (parts, mut body) = req.into_parts();
    let head = RequestHead {
        method: parts.method.as_str().to_owned(),
        uri: parts
            .uri
            .path_and_query()
            .map_or_else(|| parts.uri.path().to_owned(), |p| p.as_str().to_owned()),
        headers: headers_of(&parts.headers, |k| REQUEST_HEADERS.contains(&k)),
    };
    let head = serde_json::to_vec(&head).expect("serializes");
    if !o.send(T_REQUEST, &head) {
        return offline("before the request");
    }
    let mut credit = WINDOW;
    // Of the body: the part of a frame not sent yet; read to the end.
    let mut held = Bytes::new();
    let mut body_done = false;
    let mut answer: Option<ResponseHead> = None;
    let mut out_body: Vec<u8> = Vec::new();
    let mut touched = Instant::now();
    let mut heard = tokio::time::Instant::now();
    loop {
        // Send what the window allows.
        while credit > 0 && !held.is_empty() && answer.is_none() {
            let n = held.len().min(CHUNK).min(credit as usize);
            let piece = held.split_to(n);
            if !o.send(T_DATA, &piece) {
                return offline("during the upload");
            }
            credit -= n as u64;
            heard = tokio::time::Instant::now();
        }
        let want_body = !body_done && held.is_empty() && answer.is_none();
        tokio::select! {
            // Only while waiting for the helper (not for a slow browser).
            _ = tokio::time::sleep_until(heard + ANSWER_TIMEOUT), if !want_body => {
                tracing::warn!("media: no answer from the USB helper for {} s: request given up", ANSWER_TIMEOUT.as_secs());
                return (
                    StatusCode::GATEWAY_TIMEOUT,
                    Json(json!({
                        "error": format!("the USB helper did not answer within {} s", ANSWER_TIMEOUT.as_secs()),
                        "code": "helper_timeout",
                    })),
                )
                    .into_response();
            }
            r = o.rx.recv() => {
                heard = tokio::time::Instant::now();
                match r {
                    None => return offline(if answer.is_some() { "while answering" } else { "during the request" }),
                    Some(Reply::Credit(n)) => credit = credit.saturating_add(n).min(WINDOW),
                    Some(Reply::Head(h)) => answer = Some(h),
                    Some(Reply::Data(d)) => {
                        if out_body.len() + d.len() > RESPONSE_MAX {
                            o.done = true;
                            return crate::auth::err(StatusCode::BAD_GATEWAY, "the USB helper's answer is too large");
                        }
                        out_body.extend_from_slice(&d);
                    }
                    Some(Reply::End) => break,
                }
            },
            frame = std::future::poll_fn(|cx| Pin::new(&mut body).poll_frame(cx)), if want_body => {
                match frame {
                    None => {
                        body_done = true;
                        heard = tokio::time::Instant::now();
                        if !o.send(T_END, &[]) {
                            return offline("during the upload");
                        }
                    }
                    // The browser broke off: the helper's handler sees its body break (`abort`
                    // when `o` drops), keeps what arrived, and the browser continues from HEAD.
                    Some(Err(e)) => {
                        return crate::auth::err(
                            StatusCode::BAD_REQUEST,
                            &format!("the upload was interrupted: {e}"),
                        );
                    }
                    Some(Ok(fr)) => {
                        if let Ok(d) = fr.into_data() {
                            held = d;
                        }
                        if let Some(s) = &session {
                            if touched.elapsed() >= TOUCH_EVERY {
                                s.touch();
                                touched = Instant::now();
                            }
                        }
                    }
                }
            }
        }
    }
    o.done = true;
    let Some(h) = answer else {
        return crate::auth::err(
            StatusCode::BAD_GATEWAY,
            "the USB helper's answer had no head",
        );
    };
    let mut res = Body::from(out_body).into_response();
    *res.status_mut() = StatusCode::from_u16(h.status).unwrap_or(StatusCode::BAD_GATEWAY);
    for (k, v) in h.headers {
        if HOP_BY_HOP.contains(&k.as_str()) {
            continue;
        }
        if let (Ok(k), Ok(v)) = (
            HeaderName::from_bytes(k.as_bytes()),
            HeaderValue::from_str(&v),
        ) {
            res.headers_mut().append(k, v);
        }
    }
    res
}

/// Run `req` through the local media routes of `m` (as a new request: the outer route's own
/// extensions, its path parameters among them, stay out; the login session goes in).
async fn local(m: Media, req: Request) -> Response {
    let (parts, body) = req.into_parts();
    let mut r = Request::new(body);
    *r.method_mut() = parts.method;
    *r.uri_mut() = parts.uri;
    *r.headers_mut() = parts.headers;
    if let Some(s) = parts.extensions.get::<Session>() {
        r.extensions_mut().insert(s.clone());
    }
    call(crate::media::routes(Some(m)), r).await
}

async fn call(router: axum::Router, req: Request) -> Response {
    use tower_service::Service;
    let mut svc = router;
    let _ = std::future::poll_fn(|cx| Service::<Request>::poll_ready(&mut svc, cx)).await;
    match svc.call(req).await {
        Ok(r) => r,
        Err(e) => match e {},
    }
}

/// The primary's `/api/media` routes when the drive is the helper's (login required, as every
/// `/api` route; the same paths as [`crate::media::routes`]).
pub fn routes(f: Arc<Forward>) -> axum::Router {
    use axum::routing::{any, get, post};
    axum::Router::new()
        .route("/api/media", get(forward))
        .route("/api/media/insert", post(forward))
        .route("/api/media/eject", post(forward))
        .route(
            "/api/media/images/{name}",
            any(forward).layer(axum::extract::DefaultBodyLimit::disable()),
        )
        .with_state(f)
}

/// A request body arriving over the link. Each piece taken goes back as `credit`.
struct LinkBody {
    rx: mpsc::UnboundedReceiver<Result<Bytes, std::io::Error>>,
    id: u32,
    w: super::dialer::DialWriter,
    taken: Arc<AtomicU64>,
}

impl HttpBody for LinkBody {
    type Data = Bytes;
    type Error = std::io::Error;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<hyper::body::Frame<Bytes>, std::io::Error>>> {
        match self.rx.poll_recv(cx) {
            Poll::Ready(Some(Ok(b))) => {
                self.taken.fetch_add(b.len() as u64, Ordering::AcqRel);
                let n = (b.len() as u32).to_be_bytes();
                self.w.write(
                    crate::webrtc::tunnel::STREAM_LINK_MEDIA,
                    true,
                    msg(T_CREDIT, self.id, &n),
                );
                Poll::Ready(Some(Ok(hyper::body::Frame::data(b))))
            }
            Poll::Ready(Some(Err(e))) => Poll::Ready(Some(Err(e))),
            Poll::Ready(None) => Poll::Ready(None),
            Poll::Pending => Poll::Pending,
        }
    }
}

/// A request the helper runs.
struct Running {
    /// The body's sender until `end` (or `abort`) came.
    body: Option<mpsc::UnboundedSender<Result<Bytes, std::io::Error>>>,
    /// Body bytes received, and taken by the handler.
    received: u64,
    taken: Arc<AtomicU64>,
}

type Table = Arc<Mutex<HashMap<u32, Running>>>;

/// The helper's side, for one link: runs the primary's requests on the local media routes.
/// Dropped with the link: bodies still arriving break off (an upload keeps its `.part`).
pub struct Server {
    media: Media,
    w: super::dialer::DialWriter,
    running: Table,
}

fn table(t: &Table) -> std::sync::MutexGuard<'_, HashMap<u32, Running>> {
    t.lock().unwrap_or_else(|e| e.into_inner())
}

fn broken(why: &str) -> std::io::Error {
    std::io::Error::new(std::io::ErrorKind::ConnectionAborted, why.to_owned())
}

impl Server {
    pub fn new(media: Media, w: super::dialer::DialWriter) -> Self {
        Self {
            media,
            w,
            running: Default::default(),
        }
    }

    fn reply(w: &super::dialer::DialWriter, tag: u8, id: u32, payload: &[u8]) {
        w.write(
            crate::webrtc::tunnel::STREAM_LINK_MEDIA,
            true,
            msg(tag, id, payload),
        );
    }

    /// Send a whole response.
    fn respond(
        w: &super::dialer::DialWriter,
        id: u32,
        status: u16,
        headers: Vec<(String, String)>,
        body: &[u8],
    ) {
        let h = serde_json::to_vec(&ResponseHead { status, headers }).expect("serializes");
        Self::reply(w, T_RESPONSE, id, &h);
        for c in body.chunks(CHUNK) {
            Self::reply(w, T_DATA, id, c);
        }
        Self::reply(w, T_END, id, &[]);
    }

    /// A message from the primary on the `media` channel.
    pub fn on_data(&mut self, data: &[u8]) {
        let Some((tag, id, p)) = parse(data) else {
            return;
        };
        match tag {
            T_REQUEST => self.start(id, p),
            T_DATA => {
                let mut t = table(&self.running);
                let Some(r) = t.get_mut(&id) else { return };
                r.received += p.len() as u64;
                let ahead = r.received.saturating_sub(r.taken.load(Ordering::Acquire));
                if let Some(tx) = &r.body {
                    if ahead > WINDOW {
                        tracing::warn!(
                            "media: the primary sent past the window; request {id} broken off"
                        );
                        let _ = tx.send(Err(broken("the primary sent past the window")));
                        r.body = None;
                    } else {
                        let _ = tx.send(Ok(Bytes::copy_from_slice(p)));
                    }
                }
            }
            T_END => {
                if let Some(r) = table(&self.running).get_mut(&id) {
                    r.body = None;
                }
            }
            T_ABORT => {
                if let Some(r) = table(&self.running).get_mut(&id) {
                    if let Some(tx) = r.body.take() {
                        let _ = tx.send(Err(broken("the browser went away")));
                    }
                }
            }
            _ => {}
        }
    }

    fn start(&mut self, id: u32, p: &[u8]) {
        let Ok(head) = serde_json::from_slice::<RequestHead>(p) else {
            return;
        };
        let too_many = table(&self.running).len() >= MAX_REQUESTS;
        if too_many {
            let b = json!({ "error": "too many virtual media requests at once", "code": "busy" });
            Self::respond(
                &self.w,
                id,
                503,
                vec![("content-type".into(), "application/json".into())],
                b.to_string().as_bytes(),
            );
            return;
        }
        let (tx, rx) = mpsc::unbounded_channel();
        let taken = Arc::new(AtomicU64::new(0));
        table(&self.running).insert(
            id,
            Running {
                body: Some(tx),
                received: 0,
                taken: taken.clone(),
            },
        );
        let body = Body::new(LinkBody {
            rx,
            id,
            w: self.w.clone(),
            taken,
        });
        let mut b = axum::http::Request::builder()
            .method(head.method.as_str())
            .uri(head.uri.as_str());
        for (k, v) in &head.headers {
            if REQUEST_HEADERS.contains(&k.as_str()) {
                b = b.header(k.as_str(), v.as_str());
            }
        }
        let (w, running, media) = (self.w.clone(), self.running.clone(), self.media.clone());
        let Ok(mut req) = b.body(body) else {
            table(&running).remove(&id);
            Self::respond(&w, id, 400, vec![], b"bad request");
            return;
        };
        // The primary checked the login; the handlers want a session (to keep alive).
        req.extensions_mut().insert(Session::standalone());
        tokio::spawn(async move {
            let res = call(crate::media::routes(Some(media)), req).await;
            let (parts, body) = res.into_parts();
            let body = axum::body::to_bytes(body, RESPONSE_MAX)
                .await
                .unwrap_or_default();
            table(&running).remove(&id);
            Self::respond(
                &w,
                id,
                parts.status.as_u16(),
                headers_of(&parts.headers, |k| !HOP_BY_HOP.contains(&k)),
                &body,
            );
        });
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        for (_, r) in table(&self.running).drain() {
            if let Some(tx) = r.body {
                let _ = tx.send(Err(broken("the link to the primary was lost")));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wire_forms() {
        let m = msg(T_CREDIT, 0x01020304, &16384u32.to_be_bytes());
        assert_eq!(m, vec![6, 1, 2, 3, 4, 0, 0, 0x40, 0]);
        assert_eq!(parse(&m), Some((6, 0x01020304, &[0u8, 0, 0x40, 0][..])));
        assert_eq!(parse(&[1, 0, 0]), None);
        let h = RequestHead {
            method: "PUT".into(),
            uri: "/api/media/images/a.iso".into(),
            headers: vec![("content-range".into(), "bytes 0-9/10".into())],
        };
        assert_eq!(
            serde_json::to_string(&h).unwrap(),
            r#"{"method":"PUT","uri":"/api/media/images/a.iso","headers":[["content-range","bytes 0-9/10"]]}"#
        );
    }
}
