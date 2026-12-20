// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Ahmet OZER

//! One page's camera stream (docs/camera.md "Protocol"): over a WebSocket
//! (`GET /api/camera/stream`) or the tunnel's `camera` channel (`remote::service`), both through
//! [`serve`].
//!
//! The page sends `{"start":true}` to take the camera, then binary frame messages (header and
//! JPEG, [`super::HEADER_LEN`]), each answered with `{"ack":seq}` once it is handed on (or
//! dropped; towards a USB helper not before the link budget has room for the next one). The page keeps at most two frames unacknowledged and captures a new frame only
//! then, so nothing queues anywhere: a slow link or a slow device means fewer frames, never
//! older ones. The device sends `{"type":"state",...}` after the start and whenever the target's
//! host or the destination changes: the page sends frames only while `streaming`, at exactly
//! `width`x`height`. `{"type":"stopped","reason":"taken"}` when another page took the camera.

use super::{Camera, HostState};
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::response::Response;
use bytes::Bytes;
use std::future::Future;
use std::time::Duration;

/// How often `ready` is looked at again (the helper may connect or leave).
const STATE_EVERY: Duration = Duration::from_secs(1);
/// Largest message accepted on the WebSocket.
pub const MAX_MESSAGE: usize = super::HEADER_LEN + (4 << 20);
const SEND_TIMEOUT: Duration = Duration::from_secs(10);

/// A message from the page.
#[derive(Debug)]
pub enum In {
    Text(String),
    Frame(Bytes),
}

/// How one page's messages come and go.
pub trait CameraIo: Send {
    /// The next message; `None` when the page is gone.
    fn recv(&mut self) -> impl Future<Output = Option<In>> + Send;
    fn send_text(&mut self, text: String) -> impl Future<Output = bool> + Send;
}

/// The `state` message.
pub fn state_message(cam: &Camera, h: &HostState) -> serde_json::Value {
    let (ready, reason) = match cam.ready() {
        Ok(()) => (true, None),
        Err(e) => (false, Some(e)),
    };
    let max = match (h.width, h.height) {
        (Some(w), Some(hh)) => super::max_bytes(w, hh),
        _ => cam.status().max_bytes,
    };
    serde_json::json!({
        "type": "state",
        "ready": ready,
        "reason": reason,
        "streaming": h.streaming && ready,
        "width": h.width,
        "height": h.height,
        "fps": h.fps,
        "max_bytes": max,
    })
}

/// Serve one page until it goes, logs out or closes.
pub async fn serve<I: CameraIo>(
    cam: Camera,
    mut io: I,
    session: crate::auth::Session,
    who: String,
) {
    let mut id: Option<u64> = None;
    let mut holder = cam.holder_changes();
    let mut host = cam.host();
    let mut sent_state: Option<serde_json::Value> = None;
    let mut tick = tokio::time::interval(STATE_EVERY);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        let mut say_state = false;
        tokio::select! {
            m = io.recv() => match m {
                None => break,
                Some(In::Text(t)) => {
                    let v: serde_json::Value = serde_json::from_str(&t).unwrap_or_default();
                    if v["start"] == true {
                        if let Some(i) = id.take() {
                            cam.release(i);
                        }
                        let i = cam.take(&who);
                        holder.borrow_and_update();
                        id = Some(i);
                        sent_state = None;
                        say_state = true;
                        session.touch();
                    } else if v["stop"] == true {
                        if let Some(i) = id.take() {
                            cam.release(i);
                        }
                    }
                }
                Some(In::Frame(b)) => {
                    let seq = super::header(&b).map_or(0, |h| h.0);
                    let _ = cam.frame(id.unwrap_or(0), b);
                    session.touch();
                    // With a link budget (`camera.link_kbps`) the ack waits until the next frame
                    // fits it: the page then sends only as many frames as the link should carry.
                    let wait = cam.ack_wait();
                    if !wait.is_zero() {
                        tokio::time::sleep(wait).await;
                    }
                    if !io.send_text(format!("{{\"ack\":{seq}}}")).await {
                        break;
                    }
                }
            },
            r = holder.changed() => {
                if r.is_err() {
                    break;
                }
                let now = *holder.borrow_and_update();
                if let Some(i) = id {
                    if now != i {
                        id = None;
                        let m = serde_json::json!({"type": "stopped", "reason": "taken"});
                        if !io.send_text(m.to_string()).await {
                            break;
                        }
                    }
                }
            }
            r = host.changed() => {
                if r.is_err() {
                    host = cam.host();
                }
                say_state = true;
            }
            _ = tick.tick() => say_state = true,
            _ = session.closed() => {
                let m = serde_json::json!({"type": "error", "code": "login_required", "error": "logged out"});
                let _ = io.send_text(m.to_string()).await;
                break;
            }
        }
        if say_state && id.is_some() {
            let h = host.borrow_and_update().clone();
            let m = state_message(&cam, &h);
            if sent_state.as_ref() != Some(&m) {
                if !io.send_text(m.to_string()).await {
                    break;
                }
                sent_state = Some(m);
            }
        }
    }
    if let Some(i) = id {
        cam.release(i);
    }
}

/// A WebSocket page.
pub struct WsIo {
    pub sock: WebSocket,
}

impl CameraIo for WsIo {
    async fn recv(&mut self) -> Option<In> {
        loop {
            match self.sock.recv().await {
                None | Some(Err(_)) | Some(Ok(Message::Close(_))) => return None,
                Some(Ok(Message::Text(t))) => return Some(In::Text(t)),
                Some(Ok(Message::Binary(b))) => return Some(In::Frame(Bytes::from(b))),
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
}

/// `GET /api/camera/stream`.
pub fn route(
    cam: Option<Camera>,
    peer: Option<axum::extract::ConnectInfo<std::net::SocketAddr>>,
    session: crate::auth::Session,
    ws: WebSocketUpgrade,
) -> Response {
    use axum::response::IntoResponse;
    let Some(cam) = cam else {
        return (
            axum::http::StatusCode::NOT_FOUND,
            axum::Json(serde_json::json!({"error": "no camera on this host"})),
        )
            .into_response();
    };
    let who = peer.map_or_else(|| "?".into(), |p| format!("page {}", p.0));
    ws.max_message_size(MAX_MESSAGE)
        .max_frame_size(MAX_MESSAGE)
        .on_upgrade(move |sock| serve(cam, WsIo { sock }, session, who))
}

/// A tunnel page's messages, fed by `remote::service` (which reassembles the chunks).
pub struct ChannelIo {
    pub rx: tokio::sync::mpsc::Receiver<In>,
    pub out: crate::webrtc::TunnelOut,
}

impl CameraIo for ChannelIo {
    async fn recv(&mut self) -> Option<In> {
        self.rx.recv().await
    }
    async fn send_text(&mut self, text: String) -> bool {
        self.out
            .send(
                crate::webrtc::tunnel::STREAM_CAMERA,
                false,
                text.into_bytes(),
            )
            .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::camera::{uvc, CameraConfig, Frame, Route};
    use tokio::sync::mpsc;

    struct Pipe {
        rx: mpsc::Receiver<In>,
        tx: mpsc::UnboundedSender<String>,
    }
    impl CameraIo for Pipe {
        async fn recv(&mut self) -> Option<In> {
            self.rx.recv().await
        }
        async fn send_text(&mut self, t: String) -> bool {
            self.tx.send(t).is_ok()
        }
    }

    async fn next(rx: &mut mpsc::UnboundedReceiver<String>, ty: &str) -> serde_json::Value {
        loop {
            let t = tokio::time::timeout(Duration::from_secs(3), rx.recv())
                .await
                .expect("a message")
                .expect("open");
            let v: serde_json::Value = serde_json::from_str(&t).unwrap();
            if v["type"] == ty || (ty == "ack" && v.get("ack").is_some()) {
                return v;
            }
        }
    }

    fn page(cam: &Camera, name: &str) -> (mpsc::Sender<In>, mpsc::UnboundedReceiver<String>) {
        let (itx, irx) = mpsc::channel(8);
        let (otx, orx) = mpsc::unbounded_channel();
        tokio::spawn(serve(
            cam.clone(),
            Pipe { rx: irx, tx: otx },
            crate::auth::Session::standalone(),
            name.into(),
        ));
        (itx, orx)
    }

    /// Start, state with the host's size, a frame acked and sent, another page takes over and
    /// the first is told; closing releases.
    #[tokio::test]
    async fn start_state_frames_acks_and_takeover() {
        let sink = CameraConfig {
            device: "null".into(),
            sizes: vec!["320x240".into()],
            fps: vec![30],
            ..Default::default()
        }
        .null_sink()
        .unwrap();
        let cam = Camera::new(
            Route::Local(sink.clone()),
            crate::link::Source::Local,
            "t",
            vec![[320, 240]],
        );
        let (a, mut ao) = page(&cam, "a");
        a.send(In::Text("{\"start\":true}".into())).await.unwrap();
        let st = loop {
            let s = next(&mut ao, "state").await;
            if s["streaming"] == true {
                break s;
            }
        };
        assert_eq!(
            (st["width"].as_u64(), st["height"].as_u64()),
            (Some(320), Some(240))
        );
        assert_eq!(st["ready"], true);
        assert_eq!(st["max_bytes"], 65_536);
        let j = uvc::placeholder_jpeg(320, 240);
        a.send(In::Frame(Frame::new(5, 320, 240, uvc::wall_ms(), &j).data))
            .await
            .unwrap();
        assert_eq!(next(&mut ao, "ack").await["ack"], 5);
        // A frame that is not even a header is acked too (seq 0).
        a.send(In::Frame(Bytes::from_static(b"nope")))
            .await
            .unwrap();
        assert_eq!(next(&mut ao, "ack").await["ack"], 0);
        let s = cam.status();
        assert_eq!((s.frames, s.drops.invalid), (2, 1));
        assert_eq!(s.holder.as_deref(), Some("a"));
        let (b, mut bo) = page(&cam, "b");
        b.send(In::Text("{\"start\":true}".into())).await.unwrap();
        assert_eq!(next(&mut bo, "state").await["type"], "state");
        assert_eq!(next(&mut ao, "stopped").await["reason"], "taken");
        // a's frames are now ignored (still acked).
        a.send(In::Frame(Frame::new(6, 320, 240, 0, &j).data))
            .await
            .unwrap();
        assert_eq!(next(&mut ao, "ack").await["ack"], 6);
        assert_eq!(cam.status().ignored, 1);
        drop(b);
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(cam.status().holder, None);
        sink.stop();
    }
}
