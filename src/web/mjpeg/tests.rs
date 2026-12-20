// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Ahmet OZER

//! `/api/video/mjpeg` over a real loopback socket, with the test pattern as
//! a JPEG source and an encoder that only counts.

use super::*;
use crate::video::{
    Codec, EncodedFrame, Encoder, Pipeline, PipelineConfig, RawFrame, SourceEvent,
    TestPatternSource, VideoSource,
};
use axum::body::Body;
use axum::extract::connect_info::MockConnectInfo;
use axum::http::Request;
use futures_util::{SinkExt, StreamExt};
use std::net::SocketAddr;
use std::sync::atomic::AtomicUsize;
use tokio_tungstenite::tungstenite::{client::IntoClientRequest, Message as WsMsg};
use tower::ServiceExt;

const PW: &str = "correct horse battery";

struct CountingEncoder(Arc<AtomicUsize>);

impl Encoder for CountingEncoder {
    fn encode(&mut self, f: &RawFrame) -> anyhow::Result<Option<EncodedFrame>> {
        self.0.fetch_add(1, Ordering::SeqCst);
        Ok(Some(EncodedFrame {
            codec: Codec::H264,
            key: true,
            width: f.width,
            height: f.height,
            captured_us: f.captured_us,
            sequence: 0,
            data: bytes::Bytes::from_static(&[0, 0, 0, 1, 9]),
        }))
    }
    fn set_bitrate_kbps(&mut self, _: u32) {}
    fn set_gop(&mut self, _: u32) {}
    fn force_keyframe(&mut self) {}
}

/// A source without JPEG frames (like the CSI bridge).
struct RawOnly;
impl VideoSource for RawOnly {
    fn next_frame(&mut self) -> anyhow::Result<SourceEvent> {
        std::thread::sleep(Duration::from_millis(20));
        Ok(SourceEvent::Idle)
    }
}

struct Server {
    addr: SocketAddr,
    cookie: String,
    pipeline: Pipeline,
    encodes: Arc<AtomicUsize>,
    app: axum::Router,
    auth: crate::auth::Auth,
    hub: Arc<Hub>,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for Server {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn start_with(source: Box<dyn VideoSource>, max_clients: usize) -> Server {
    let encodes = Arc::new(AtomicUsize::new(0));
    let pipeline = Pipeline::new(
        source,
        Box::new(CountingEncoder(encodes.clone())),
        PipelineConfig::default(),
    );
    let hub = Hub::new(true, max_clients);
    let state = AppState {
        video: Some(pipeline.handle()),
        pipeline: Some(pipeline.clone()),
        mjpeg: hub.clone(),
        ..Default::default()
    };
    let cheap = argon2::Params::new(256, 1, 1, None).unwrap();
    let cfg = crate::config::Auth {
        password_hash: crate::auth::password::hash(PW, &cheap).unwrap(),
        ..Default::default()
    };
    let ctrl = crate::control::Control::new(
        Arc::new(crate::hid::MockHid::new()),
        crate::config::Control::default(),
    );
    let auth = crate::auth::Auth::new(&cfg, None);
    let app = crate::web::app_with(auth.clone(), ctrl, &state);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let svc = app
        .clone()
        .into_make_service_with_connect_info::<SocketAddr>();
    let task = tokio::spawn(async move {
        axum::serve(listener, svc).await.unwrap();
    });
    let login = app
        .clone()
        .layer(MockConnectInfo(SocketAddr::from(([192, 0, 2, 7], 5555))))
        .oneshot(
            Request::post("/api/login")
                .header("host", "kvm.test")
                .header("content-type", "application/json")
                .body(Body::from(json!({ "password": PW }).to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(login.status(), 200);
    let cookie = login.headers()[axum::http::header::SET_COOKIE]
        .to_str()
        .unwrap()
        .split(';')
        .next()
        .unwrap()
        .to_owned();
    Server {
        addr,
        cookie,
        pipeline,
        encodes,
        app,
        auth,
        hub,
        task,
    }
}

async fn start(moving: bool) -> Server {
    let src = if moving {
        TestPatternSource::new(64, 48, 30).unwrap()
    } else {
        TestPatternSource::still(64, 48, 30).unwrap()
    };
    start_with(Box::new(src), 4).await
}

type Ws =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

impl Server {
    fn request(&self, cookie: bool) -> axum::http::Request<()> {
        let mut req = format!("ws://{}/api/video/mjpeg", self.addr)
            .into_client_request()
            .unwrap();
        let h = req.headers_mut();
        if cookie {
            h.insert("cookie", self.cookie.parse().unwrap());
        }
        h.insert("origin", format!("http://{}", self.addr).parse().unwrap());
        req
    }

    async fn connect(&self) -> Ws {
        tokio_tungstenite::connect_async(self.request(true))
            .await
            .unwrap()
            .0
    }

    async fn get(&self, uri: &str) -> serde_json::Value {
        let r = self
            .app
            .clone()
            .oneshot(
                Request::get(uri)
                    .header("host", "kvm.test")
                    .header("cookie", &self.cookie)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let b = http_body_util::BodyExt::collect(r.into_body())
            .await
            .unwrap()
            .to_bytes();
        serde_json::from_slice(&b).unwrap()
    }
}

/// The next binary message (stats text messages are skipped), or None on timeout.
async fn next_bin(ws: &mut Ws, wait: Duration) -> Option<(Header, Vec<u8>)> {
    let end = tokio::time::Instant::now() + wait;
    loop {
        let m = tokio::time::timeout_at(end, ws.next()).await.ok()??.ok()?;
        if let WsMsg::Binary(b) = m {
            let (h, rest) = Header::parse(&b).expect("valid header");
            return Some((h, rest.to_vec()));
        }
    }
}

async fn next_stats(ws: &mut Ws) -> serde_json::Value {
    loop {
        let m = tokio::time::timeout(Duration::from_secs(3), ws.next())
            .await
            .expect("stats in time")
            .unwrap()
            .unwrap();
        if let WsMsg::Text(t) = m {
            let v: serde_json::Value = serde_json::from_str(&t).unwrap();
            if v["type"] == "stats" {
                return v;
            }
        }
    }
}

async fn ack(ws: &mut Ws, seq: u32) {
    ws.send(WsMsg::Text(json!({ "ack": seq }).to_string().into()))
        .await
        .unwrap();
}

#[test]
fn header_round_trip() {
    let h = Header {
        kind: KIND_FRAME,
        flags: FLAG_SIZE_CHANGED,
        seq: 7,
        capture_ms: 1234.5,
        width: 1280,
        height: 720,
        dropped: 3,
        capture_to_sent_ms: 4.25,
    };
    let mut b = Vec::new();
    h.write(&mut b);
    assert_eq!(b.len(), HEADER_LEN);
    b.extend_from_slice(&[0xFF, 0xD8]);
    let (p, rest) = Header::parse(&b).unwrap();
    assert_eq!(p, h);
    assert_eq!(rest, &[0xFF, 0xD8]);
    assert!(Header::parse(&b[..10]).is_none());
}

#[tokio::test]
async fn refused_without_login() {
    let s = start(true).await;
    let r = tokio_tungstenite::connect_async(s.request(false)).await;
    match r {
        Err(tokio_tungstenite::tungstenite::Error::Http(resp)) => {
            assert_eq!(resp.status(), 401)
        }
        other => panic!("expected 401, got {other:?}"),
    }
    assert_eq!(s.pipeline.handle().stats().mjpeg_viewers, 0);
}

#[tokio::test]
async fn frames_come_with_a_header_and_wait_for_the_ack() {
    let s = start(true).await;
    let mut ws = s.connect().await;
    let (h, jpeg) = next_bin(&mut ws, Duration::from_secs(3)).await.unwrap();
    assert_eq!((h.kind, h.seq, h.width, h.height), (KIND_FRAME, 1, 64, 48));
    assert_eq!(h.flags & FLAG_SIZE_CHANGED, FLAG_SIZE_CHANGED);
    assert_eq!(&jpeg[..2], &[0xFF, 0xD8]);
    assert_eq!(crate::video::jpeg::dimensions(&jpeg), Some((64, 48)));
    assert!(h.capture_to_sent_ms >= 0.0 && h.capture_to_sent_ms < 500.0);
    for want in 2..5 {
        ack(&mut ws, want - 1).await;
        let (h, _) = next_bin(&mut ws, Duration::from_secs(2)).await.unwrap();
        assert_eq!((h.kind, h.seq), (KIND_FRAME, want));
        assert_eq!(h.flags & FLAG_SIZE_CHANGED, 0);
    }
    let st = next_stats(&mut ws).await;
    assert!(st["sent"].as_u64().unwrap() >= 4, "{st}");
    assert!(st["ack_rtt_ms_median"].as_f64().is_some(), "{st}");
    let all = s.get("/api/video/stats").await;
    assert_eq!(all["mjpeg"]["available"], json!(true));
    assert_eq!(all["mjpeg"]["clients"].as_array().unwrap().len(), 1);
}

#[tokio::test]
async fn latest_frame_wins_without_ack() {
    let s = start(true).await;
    let mut ws = s.connect().await;
    let (h, _) = next_bin(&mut ws, Duration::from_secs(3)).await.unwrap();
    assert_eq!(h.seq, 1);
    // No ack: nothing else comes (only stats text), however many pictures pass.
    assert!(next_bin(&mut ws, Duration::from_millis(1200))
        .await
        .is_none());
    ack(&mut ws, 1).await;
    let (h2, _) = next_bin(&mut ws, Duration::from_secs(2)).await.unwrap();
    assert_eq!(h2.seq, 2);
    // About 36 pictures at 30 fps were skipped, and the one sent is fresh, not
    // the one that was newest when the wait began.
    assert!(h2.dropped >= 20, "dropped {}", h2.dropped);
    assert!(
        h2.capture_to_sent_ms < 200.0,
        "{} ms: an old picture was sent",
        h2.capture_to_sent_ms
    );
    assert!(h2.capture_ms - h.capture_ms > 1000.0);
}

#[tokio::test]
async fn repeated_pictures_are_not_resent_but_kept_alive() {
    let s = start(false).await;
    let mut ws = s.connect().await;
    let (h, jpeg) = next_bin(&mut ws, Duration::from_secs(3)).await.unwrap();
    assert_eq!(h.kind, KIND_FRAME);
    assert!(!jpeg.is_empty());
    ack(&mut ws, h.seq).await;
    let t = Instant::now();
    let mut keepalives = 0;
    while t.elapsed() < Duration::from_millis(2600) {
        let Some((h, rest)) = next_bin(&mut ws, Duration::from_millis(2600) - t.elapsed()).await
        else {
            break;
        };
        assert_eq!(h.kind, KIND_KEEPALIVE, "a repeat was sent as a frame");
        assert!(rest.is_empty());
        assert_eq!((h.width, h.height), (64, 48));
        // The repeat's capture time is recent: the source is alive.
        assert!(h.capture_to_sent_ms < 200.0, "{}", h.capture_to_sent_ms);
        keepalives += 1;
        ack(&mut ws, h.seq).await;
    }
    assert!(
        (2..=3).contains(&keepalives),
        "{keepalives} keepalives in 2.6 s"
    );
    let tap = s.pipeline.handle().jpeg_tap().unwrap().stats();
    assert!(tap.repeats > 40 && tap.published == 1, "{tap:?}");
}

#[tokio::test]
async fn only_mjpeg_viewers_means_no_encoding_and_both_kinds_work_together() {
    let s = start(true).await;
    let h = s.pipeline.handle();
    let mut ws = s.connect().await;
    let mut frames = 0;
    let t = Instant::now();
    while t.elapsed() < Duration::from_secs(1) {
        let (hd, _) = next_bin(&mut ws, Duration::from_secs(2)).await.unwrap();
        frames += 1;
        ack(&mut ws, hd.seq).await;
    }
    assert!(frames >= 15, "{frames} frames in 1 s");
    let st = h.stats();
    assert!(st.running);
    assert_eq!((st.h264_viewers, st.mjpeg_viewers), (0, 1));
    assert_eq!(st.frames_in, 0, "no raw frame went to the encoder: {st:?}");
    assert_eq!(st.frames_out, 0);
    assert_eq!(s.encodes.load(Ordering::SeqCst), 0);

    // An H.264 viewer joins: encoding starts, MJPEG frames keep coming.
    let mut sub = s.pipeline.subscribe().unwrap();
    let mut h264 = 0;
    let mut mj = 0;
    let t = Instant::now();
    while t.elapsed() < Duration::from_secs(1) {
        while sub.try_recv().is_ok() {
            h264 += 1;
        }
        if let Some((hd, _)) = next_bin(&mut ws, Duration::from_millis(100)).await {
            mj += 1;
            ack(&mut ws, hd.seq).await;
        }
    }
    assert!(h264 >= 10 && mj >= 10, "h264 {h264}, mjpeg {mj}");
    assert_eq!(h.stats().h264_viewers, 1);

    // It leaves: encoding stops again, MJPEG goes on.
    drop(sub);
    tokio::time::sleep(Duration::from_millis(200)).await;
    let n = s.encodes.load(Ordering::SeqCst);
    let mut mj = 0;
    let t = Instant::now();
    while t.elapsed() < Duration::from_millis(600) {
        if let Some((hd, _)) = next_bin(&mut ws, Duration::from_millis(200)).await {
            mj += 1;
            ack(&mut ws, hd.seq).await;
        }
    }
    assert!(mj >= 5, "{mj}");
    assert_eq!(s.encodes.load(Ordering::SeqCst), n, "encoding went on");
    assert!(h.stats().running);

    // The MJPEG viewer leaves: the pipeline stops.
    drop(ws);
    let t = Instant::now();
    while h.stats().running && t.elapsed() < Duration::from_secs(3) {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(!h.stats().running);
    assert_eq!(h.stats().mjpeg_viewers, 0);
}

#[tokio::test]
async fn fps_cap_is_applied() {
    let s = start(true).await;
    let mut ws = s.connect().await;
    ws.send(WsMsg::Text(json!({ "max_fps": 5 }).to_string().into()))
        .await
        .unwrap();
    // The first picture may already be on its way.
    let (h, _) = next_bin(&mut ws, Duration::from_secs(3)).await.unwrap();
    ack(&mut ws, h.seq).await;
    let t = Instant::now();
    let mut n = 0;
    while t.elapsed() < Duration::from_secs(2) {
        if let Some((h, _)) = next_bin(&mut ws, Duration::from_millis(300)).await {
            n += 1;
            ack(&mut ws, h.seq).await;
        }
    }
    assert!((8..=13).contains(&n), "{n} frames in 2 s at 5 fps");
}

#[tokio::test]
async fn viewer_limit() {
    let s = start_with(Box::new(TestPatternSource::new(64, 48, 30).unwrap()), 1).await;
    let _a = s.connect().await;
    match tokio_tungstenite::connect_async(s.request(true)).await {
        Err(tokio_tungstenite::tungstenite::Error::Http(resp)) => {
            assert_eq!(resp.status(), 503)
        }
        other => panic!("expected 503, got {other:?}"),
    }
}

#[tokio::test]
async fn unavailable_without_jpeg_frames() {
    let s = start_with(Box::new(RawOnly), 4).await;
    let v = s.get("/api/video/settings").await;
    assert_eq!(v["mjpeg"]["available"], json!(false), "{v}");
    match tokio_tungstenite::connect_async(s.request(true)).await {
        Err(tokio_tungstenite::tungstenite::Error::Http(resp)) => {
            assert_eq!(resp.status(), 409)
        }
        other => panic!("expected 409, got {other:?}"),
    }
}

// ---- bandwidth cap

/// A source that only offers its tap; the test publishes the pictures.
struct ManualSource(Arc<Mutex<Option<Arc<crate::video::JpegTap>>>>);
impl VideoSource for ManualSource {
    fn next_frame(&mut self) -> anyhow::Result<SourceEvent> {
        std::thread::sleep(Duration::from_millis(10));
        Ok(SourceEvent::Idle)
    }
    fn attach_jpeg_tap(&mut self, tap: Arc<crate::video::JpegTap>) -> bool {
        *self.0.lock().unwrap() = Some(tap);
        true
    }
}

const REAL_JPEG: &[u8] = include_bytes!("../../video/fixtures/720p_420.jpg");

/// A 62 KB 720p JPEG made different from the others by a comment segment.
fn picture(tag: u8) -> Vec<u8> {
    let mut j = REAL_JPEG[..2].to_vec();
    j.extend_from_slice(&[0xFF, 0xFE, 0x00, 0x03, tag]);
    j.extend_from_slice(&REAL_JPEG[2..]);
    j
}

struct Manual {
    s: Server,
    tap: Arc<crate::video::JpegTap>,
}

impl Manual {
    async fn new() -> Self {
        let slot = Arc::new(Mutex::new(None));
        let s = start_with(Box::new(ManualSource(slot.clone())), 4).await;
        let tap = slot.lock().unwrap().clone().expect("tap attached");
        Self { s, tap }
    }

    /// Publish picture `tag`; returns the bytes viewers get (tables inserted).
    fn publish(&self, tag: u8) -> Vec<u8> {
        let r = self.tap.publish(&picture(tag), crate::video::now_us());
        assert_eq!(r, crate::video::jpeg_tap::Publish::Fresh);
        self.tap.latest().unwrap().data.to_vec()
    }
}

/// The next picture, acking any keepalives on the way (an unacked one holds the socket).
async fn next_picture(ws: &mut Ws, wait: Duration) -> Option<(Header, Vec<u8>)> {
    let end = tokio::time::Instant::now() + wait;
    loop {
        let left = end.checked_duration_since(tokio::time::Instant::now())?;
        let (h, d) = next_bin(ws, left).await?;
        if h.kind == KIND_KEEPALIVE {
            ack(ws, h.seq).await;
            continue;
        }
        return Some((h, d));
    }
}

async fn say(ws: &mut Ws, v: serde_json::Value) {
    ws.send(WsMsg::Text(v.to_string().into())).await.unwrap();
}

#[tokio::test]
async fn unlimited_sends_every_picture_untouched() {
    for explicit_zero in [false, true] {
        let m = Manual::new().await;
        let mut ws = m.s.connect().await;
        if explicit_zero {
            say(&mut ws, json!({ "max_kbps": 0 })).await;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
        for tag in 1..=5u8 {
            let want = m.publish(tag);
            let (h, got) = next_bin(&mut ws, Duration::from_secs(2)).await.unwrap();
            assert_eq!(got, want, "picture {tag} as it is");
            assert_eq!((h.kind, h.dropped), (KIND_FRAME, 0));
            ack(&mut ws, h.seq).await;
        }
        let st = next_stats(&mut ws).await;
        assert_eq!(st["max_kbps"], 0);
        assert_eq!(st["dropped_cap"], 0);
        assert_eq!(st["sent"], 5);
    }
}

#[tokio::test]
async fn cap_holds_the_newest_picture_back_and_drops_the_ones_between() {
    let m = Manual::new().await;
    let mut ws = m.s.connect().await;
    // 500 kbit/s = 62 500 B/s: a 62 KB picture needs a second of budget.
    say(&mut ws, json!({ "max_kbps": 500 })).await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    let a = m.publish(1);
    let (h, got) = next_bin(&mut ws, Duration::from_secs(2)).await.unwrap();
    assert_eq!(got, a, "the first picture goes at once (full bucket)");
    let sent_at = Instant::now();
    ack(&mut ws, h.seq).await;
    // Let the server see the ack and start holding back (pictures that came before it
    // count as dropped while waiting for the ack, not by the cap).
    tokio::time::sleep(Duration::from_millis(50)).await;
    m.publish(2);
    m.publish(3);
    let d = m.publish(4);
    // Debt: 62.3 KB - 31 KB bucket = 31 KB at 62.5 KB/s = about 0.5 s.
    assert!(
        next_bin(&mut ws, Duration::from_millis(250))
            .await
            .is_none(),
        "held back by the cap"
    );
    let (h2, got) = next_picture(&mut ws, Duration::from_secs(2)).await.unwrap();
    assert_eq!(got, d, "the newest picture, never a stale one");
    let waited = sent_at.elapsed();
    assert!(
        waited >= Duration::from_millis(400) && waited < Duration::from_millis(1200),
        "{waited:?}"
    );
    assert_eq!(h2.dropped, 2, "B and C were skipped");
    ack(&mut ws, h2.seq).await;
    let st = next_stats(&mut ws).await;
    assert_eq!(st["max_kbps"], 500);
    assert_eq!(st["dropped_cap"], 2);
    assert_eq!(st["sent"], 2);
    let listed = m.s.get("/api/video/stats").await;
    assert_eq!(listed["mjpeg"]["clients"][0]["max_kbps"], 500, "{listed}");
}

#[tokio::test]
async fn a_picture_held_by_the_cap_still_arrives_when_the_screen_goes_still() {
    let m = Manual::new().await;
    let mut ws = m.s.connect().await;
    say(&mut ws, json!({ "max_kbps": 500 })).await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    m.publish(1);
    let (h, _) = next_bin(&mut ws, Duration::from_secs(2)).await.unwrap();
    ack(&mut ws, h.seq).await;
    // The last change of the screen comes while the cap holds pictures back,
    // and nothing is published after it.
    let last = m.publish(2);
    let (h, got) = next_bin(&mut ws, Duration::from_secs(3)).await.unwrap();
    assert_eq!(got, last);
    assert_eq!(h.kind, KIND_FRAME);
    // Keepalives (no pictures) while it stays still: not held by the cap.
    ack(&mut ws, h.seq).await;
    let (k, _) = next_bin(&mut ws, Duration::from_secs(3)).await.unwrap();
    assert_eq!(k.kind, KIND_KEEPALIVE);
}

#[tokio::test]
async fn cap_is_changed_live_and_removed() {
    let m = Manual::new().await;
    let mut ws = m.s.connect().await;
    say(&mut ws, json!({ "max_kbps": 50 })).await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    m.publish(1);
    let (h, _) = next_bin(&mut ws, Duration::from_secs(2)).await.unwrap();
    ack(&mut ws, h.seq).await;
    let e = m.publish(2);
    assert!(
        next_bin(&mut ws, Duration::from_millis(600))
            .await
            .is_none(),
        "far over the cap"
    );
    // Lifting the cap releases the held picture at once.
    say(&mut ws, json!({ "max_kbps": 0 })).await;
    let t = Instant::now();
    let (h, got) = next_bin(&mut ws, Duration::from_secs(2)).await.unwrap();
    assert_eq!(got, e);
    assert!(
        t.elapsed() < Duration::from_millis(500),
        "{:?}",
        t.elapsed()
    );
    ack(&mut ws, h.seq).await;
    // And a cap below the minimum is raised to it.
    say(&mut ws, json!({ "max_kbps": 1 })).await;
    let st = loop {
        let st = next_stats(&mut ws).await;
        if st["max_kbps"] != 0 {
            break st;
        }
    };
    assert_eq!(st["max_kbps"], 50);
}

#[tokio::test]
async fn a_tiny_cap_still_refreshes_the_picture_every_few_seconds() {
    let m = Manual::new().await;
    let mut ws = m.s.connect().await;
    say(&mut ws, json!({ "max_kbps": 50 })).await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    m.publish(1);
    let (h, _) = next_bin(&mut ws, Duration::from_secs(2)).await.unwrap();
    let t = Instant::now();
    ack(&mut ws, h.seq).await;
    // 62 KB against 6.25 KB/s would be ten seconds of debt; the rule caps the wait at 4 s.
    let b = m.publish(2);
    let (_, got) = next_picture(&mut ws, Duration::from_secs(6)).await.unwrap();
    assert_eq!(got, b);
    let waited = t.elapsed();
    assert!(
        waited >= Duration::from_millis(3500) && waited <= Duration::from_millis(5000),
        "{waited:?}"
    );
}

#[test]
fn latency_counts_from_the_last_identical_frame() {
    // A 56.4 s old picture, repeated until 0.002 s ago: not a 56 s delay.
    assert_eq!(send_delay_ms(100_000_000, 99_998_000), 2.0);
    assert_eq!(send_delay_ms(5, 10), 0.0);
}

#[tokio::test]
async fn a_new_viewer_gets_the_current_picture_at_once_and_its_latency_is_not_the_age_of_the_first_frame(
) {
    let m = Manual::new().await;
    let mut first = m.s.connect().await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    let now = crate::video::now_us();
    // The picture first arrived 0.9 s ago; the source repeats it ever since.
    let held = picture(1);
    assert_eq!(
        m.tap.publish(&held, now),
        crate::video::jpeg_tap::Publish::Fresh
    );
    let (h, _) = next_bin(&mut first, Duration::from_secs(2)).await.unwrap();
    ack(&mut first, h.seq).await;
    tokio::time::sleep(Duration::from_millis(900)).await;
    for _ in 0..3 {
        assert_eq!(
            m.tap.publish(&held, crate::video::now_us()),
            crate::video::jpeg_tap::Publish::Repeat
        );
    }
    // The still source delivers nothing new now. A second viewer connects.
    let mut second = m.s.connect().await;
    let (h2, jpeg) = next_bin(&mut second, Duration::from_secs(2))
        .await
        .expect("the held picture goes out at once");
    assert_eq!(h2.kind, KIND_FRAME);
    assert_eq!(crate::video::jpeg::dimensions(&jpeg), Some((1280, 720)));
    assert!(
        h2.capture_to_sent_ms < 500.0,
        "latency {} ms for a repeated picture",
        h2.capture_to_sent_ms
    );
    ack(&mut second, h2.seq).await;
    // The statistic agrees (a late send would show as a figure of 900 ms or more).
    tokio::time::sleep(Duration::from_millis(1200)).await;
    let st = next_stats(&mut second).await;
    assert!(
        st["capture_to_sent_ms_max"].as_f64().unwrap() < 500.0,
        "{st}"
    );
    // And the "unchanged for" figure is the real one.
    let un = m.tap.unchanged_ms(crate::video::now_us()).unwrap();
    assert!(un >= 900, "{un} ms");
}

#[tokio::test]
async fn after_a_mode_change_every_viewer_gets_a_picture_of_the_new_size() {
    let m = Manual::new().await;
    let mut a = m.s.connect().await;
    let mut b = m.s.connect().await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    m.publish(1);
    for ws in [&mut a, &mut b] {
        let (h, _) = next_bin(ws, Duration::from_secs(2)).await.unwrap();
        assert_eq!((h.width, h.height), (1280, 720));
        ack(ws, h.seq).await;
    }
    let small = include_bytes!("../../video/fixtures/small_444.jpg");
    let (w, hgt) = crate::video::jpeg::dimensions(small).unwrap();
    assert_ne!((w, hgt), (1280, 720));
    assert_eq!(
        m.tap.publish(small, crate::video::now_us()),
        crate::video::jpeg_tap::Publish::Fresh
    );
    for ws in [&mut a, &mut b] {
        let (h, jpeg) = next_picture(ws, Duration::from_secs(2)).await.unwrap();
        assert_eq!((u32::from(h.width), u32::from(h.height)), (w, hgt));
        assert_eq!(h.flags & FLAG_SIZE_CHANGED, FLAG_SIZE_CHANGED);
        assert_eq!(crate::video::jpeg::dimensions(&jpeg), Some((w, hgt)));
    }
}

#[tokio::test]
async fn unchanged_time_counts_from_capture_start_after_a_restart_and_survives_a_mode_switch() {
    let s = start(false).await;
    let tap = s.pipeline.handle().jpeg_tap().unwrap().clone();
    // Capture stopped for a while between two viewers: the new run counts from its own start.
    let mut ws = s.connect().await;
    next_bin(&mut ws, Duration::from_secs(3)).await.unwrap();
    tokio::time::sleep(Duration::from_millis(500)).await;
    drop(ws);
    tokio::time::sleep(Duration::from_millis(1500)).await;
    let mut ws = s.connect().await;
    let (h, _) = next_bin(&mut ws, Duration::from_secs(3))
        .await
        .expect("a new viewer gets the current picture of a still source at once");
    assert_eq!(h.kind, KIND_FRAME);
    let un = tap.unchanged_ms(crate::video::now_us()).unwrap();
    assert!(un < 1500, "{un} ms counted over the stop");
    drop(ws);
    tokio::time::sleep(Duration::from_millis(300)).await;

    // H.264 viewer watches for a while, then the page switches to MJPEG.
    let sub = s.pipeline.subscribe().unwrap();
    tokio::time::sleep(Duration::from_millis(1200)).await;
    let mut ws = s.connect().await;
    next_bin(&mut ws, Duration::from_secs(3)).await.unwrap();
    drop(sub);
    tokio::time::sleep(Duration::from_millis(300)).await;
    let h = s.pipeline.handle();
    let un = crate::web::picture_unchanged_ms(&h, &h.stats()).unwrap();
    assert!(
        un >= 1400,
        "{un} ms: counted from the MJPEG connect, not from capture start"
    );
}

// ---- a transport with a send buffer (the data channel), faked

/// What the fake transport was handed.
#[derive(Debug)]
struct Handed {
    seq: u32,
    kind: u8,
    jpeg: Vec<u8>,
}

#[derive(Default)]
struct FakeBuffer {
    room: std::sync::atomic::AtomicBool,
    signal: Notify,
}

impl Backpressure for FakeBuffer {
    fn has_room(&self) -> bool {
        self.room.load(Ordering::Acquire)
    }
    fn room(&self) -> &Notify {
        &self.signal
    }
}

impl FakeBuffer {
    fn set(&self, room: bool) {
        self.room.store(room, Ordering::Release);
        if room {
            self.signal.notify_one();
        }
    }
}

struct FakeIo {
    rx: tokio::sync::mpsc::Receiver<String>,
    handed: tokio::sync::mpsc::UnboundedSender<Handed>,
    texts: tokio::sync::mpsc::UnboundedSender<serde_json::Value>,
    buffer: Arc<FakeBuffer>,
}

impl ViewerIo for FakeIo {
    async fn recv(&mut self) -> Option<String> {
        self.rx.recv().await
    }
    async fn send_text(&mut self, text: String) -> bool {
        let _ = self.texts.send(serde_json::from_str(&text).unwrap());
        true
    }
    async fn send_message(&mut self, seq: u32, head: Vec<u8>, jpeg: Bytes) -> bool {
        let (h, _) = Header::parse(&head).unwrap();
        assert_eq!(h.seq, seq);
        let _ = self.handed.send(Handed {
            seq,
            kind: h.kind,
            jpeg: jpeg.to_vec(),
        });
        true
    }
    async fn close(&mut self, _by_viewer: bool) {}
    fn transport(&self) -> &'static str {
        TRANSPORT_DATACHANNEL
    }
    fn window(&self) -> usize {
        4
    }
    fn backpressure(&self) -> Option<Arc<dyn Backpressure>> {
        Some(self.buffer.clone())
    }
}

struct Fake {
    m: Manual,
    tx: tokio::sync::mpsc::Sender<String>,
    handed: tokio::sync::mpsc::UnboundedReceiver<Handed>,
    texts: tokio::sync::mpsc::UnboundedReceiver<serde_json::Value>,
    buffer: Arc<FakeBuffer>,
    task: tokio::task::JoinHandle<()>,
}

impl Fake {
    async fn new() -> Self {
        let m = Manual::new().await;
        let src = Source {
            hub: m.s.hub.clone(),
            pipeline: Some(m.s.pipeline.clone()),
        };
        let (slot, sub) = admit(&src, "fake", TRANSPORT_DATACHANNEL).unwrap();
        let token = m.s.cookie.split_once('=').unwrap().1.to_owned();
        let session = m.s.auth.session_for(&token).unwrap();
        let (tx, rx) = tokio::sync::mpsc::channel(64);
        let (htx, handed) = tokio::sync::mpsc::unbounded_channel();
        let (ttx, texts) = tokio::sync::mpsc::unbounded_channel();
        let buffer = Arc::new(FakeBuffer::default());
        buffer.set(true);
        let io = FakeIo {
            rx,
            handed: htx,
            texts: ttx,
            buffer: buffer.clone(),
        };
        let task = tokio::spawn(serve(io, sub, session, slot, "fake".into()));
        tokio::time::sleep(Duration::from_millis(50)).await;
        Fake {
            m,
            tx,
            handed,
            texts,
            buffer,
            task,
        }
    }

    async fn next(&mut self, wait: Duration) -> Option<Handed> {
        loop {
            let h = tokio::time::timeout(wait, self.handed.recv())
                .await
                .ok()??;
            if h.kind == KIND_FRAME {
                return Some(h);
            }
            self.ack(h.seq).await;
        }
    }

    async fn ack(&self, seq: u32) {
        self.tx
            .send(json!({ "ack": seq }).to_string())
            .await
            .unwrap();
    }

    async fn stats(&mut self) -> serde_json::Value {
        // The newest record after the next tick.
        tokio::time::sleep(Duration::from_millis(1100)).await;
        let mut last = None;
        while let Ok(v) = self.texts.try_recv() {
            last = Some(v);
        }
        last.expect("stats")
    }
}

#[tokio::test]
async fn a_full_send_buffer_drops_pictures_at_the_source_and_sends_the_newest_later() {
    let mut f = Fake::new().await;
    let a = f.m.publish(1);
    let h = f.next(Duration::from_secs(2)).await.unwrap();
    assert_eq!(h.jpeg, a);
    // Not acked yet, but the window has room for more: no ack wait on a data channel.
    let b = f.m.publish(2);
    assert_eq!(f.next(Duration::from_secs(2)).await.unwrap().jpeg, b);

    // The send buffer is behind: nothing is handed over, pictures are skipped.
    f.buffer.set(false);
    tokio::time::sleep(Duration::from_millis(30)).await;
    for tag in 3..=9 {
        f.m.publish(tag);
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(
        f.next(Duration::from_millis(300)).await.is_none(),
        "held back while the buffer is full"
    );
    // Room again: only the newest goes, at once.
    f.buffer.set(true);
    let h = f.next(Duration::from_secs(1)).await.unwrap();
    assert_eq!(
        h.jpeg,
        f.m.tap.latest().unwrap().data.to_vec(),
        "the newest"
    );
    assert!(
        f.next(Duration::from_millis(200)).await.is_none(),
        "and only it"
    );
    let st = f.stats().await;
    assert_eq!(st["transport"], "datachannel");
    assert_eq!(st["dropped"], 6, "{st}");
    assert_eq!(st["dropped_backpressure"], 6, "{st}");
    assert_eq!(st["dropped_cap"], 0, "{st}");
    f.task.abort();
}

#[tokio::test]
async fn the_ack_window_bounds_unacknowledged_pictures() {
    let mut f = Fake::new().await;
    let mut seqs = vec![];
    for tag in 1..=4 {
        f.m.publish(tag);
        seqs.push(f.next(Duration::from_secs(2)).await.unwrap().seq);
    }
    // Four waiting for their ack: the fifth picture waits too, then goes after an ack.
    f.m.publish(5);
    f.m.publish(6);
    assert!(
        f.next(Duration::from_millis(300)).await.is_none(),
        "window full"
    );
    f.ack(seqs[0]).await;
    let h = f.next(Duration::from_secs(1)).await.unwrap();
    assert_eq!(h.jpeg, f.m.tap.latest().unwrap().data.to_vec());
    for s in &seqs[1..] {
        f.ack(*s).await;
    }
    f.ack(h.seq).await;
    let st = f.stats().await;
    assert_eq!(st["dropped_backpressure"], 1, "picture 5: {st}");
    assert!(st["ack_rtt_ms_median"].is_number(), "{st}");
    f.task.abort();
}

#[tokio::test]
async fn caps_combine_with_backpressure_without_counting_twice() {
    let mut f = Fake::new().await;
    // 500 kbit/s: a 62 KB picture needs a second of budget.
    f.tx.send(json!({ "max_kbps": 500 }).to_string())
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(50)).await;
    f.m.publish(1);
    let h = f.next(Duration::from_secs(2)).await.unwrap();
    f.ack(h.seq).await;
    f.buffer.set(false);
    tokio::time::sleep(Duration::from_millis(30)).await;
    f.m.publish(2);
    f.m.publish(3);
    tokio::time::sleep(Duration::from_millis(30)).await;
    f.buffer.set(true); // the buffer drains; the cap still holds
    tokio::time::sleep(Duration::from_millis(30)).await;
    f.m.publish(4);
    f.m.publish(5);
    let h = f.next(Duration::from_secs(2)).await.unwrap();
    assert_eq!(h.jpeg, f.m.tap.latest().unwrap().data.to_vec());
    f.ack(h.seq).await;
    let st = f.stats().await;
    assert_eq!(st["dropped"], 3, "{st}");
    assert_eq!(
        st["dropped_backpressure"], 1,
        "picture 2 (3 was the newest when room came): {st}"
    );
    assert_eq!(st["dropped_cap"], 2, "pictures 3 and 4: {st}");
    f.task.abort();
}
