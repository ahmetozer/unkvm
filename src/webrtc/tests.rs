// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Ahmet OZER

//! End-to-end over loopback: a second str0m instance plays the browser.
//! It posts its offer through the HTTP route, connects over UDP and receives
//! the software-encoded test pattern.

use super::engine::EngineConfig;
use super::rate::Limits;
use super::*;
use axum::body::Body;
use axum::http::{header, HeaderMap, Request};
use http_body_util::BodyExt;
use std::net::{SocketAddr, UdpSocket};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Mutex;
use std::thread::JoinHandle;
use std::time::Instant;
use str0m::change::SdpAnswer;
use str0m::format::CodecExtra;
use str0m::media::{Direction, KeyframeRequestKind, MediaKind, Mid};
use str0m::net::{Protocol, Receive};
use str0m::{Candidate, Event, Input, Output, RtcConfig};
use tower::ServiceExt;

const PW: &str = "correct horse battery";

/// The real app (auth guard included) with a logged-in cookie.
struct Client {
    app: Router,
    cookie: String,
}

impl Client {
    async fn login(rtc: &WebRtc) -> Client {
        let state = crate::web::AppState {
            webrtc: Some(rtc.clone()),
            ..Default::default()
        };
        Self::login_with(&state).await
    }

    async fn login_with(state: &crate::web::AppState) -> Client {
        use axum::extract::connect_info::MockConnectInfo;
        let cheap = argon2::Params::new(256, 1, 1, None).unwrap();
        let cfg = crate::config::Auth {
            password_hash: crate::auth::password::hash(PW, &cheap).unwrap(),
            ..Default::default()
        };
        let ctrl = crate::control::Control::new(
            Arc::new(crate::hid::MockHid::new()),
            crate::config::Control::default(),
        );
        let app = crate::web::app_with(crate::auth::Auth::new(&cfg, None), ctrl, state).layer(
            MockConnectInfo(std::net::SocketAddr::from(([127, 0, 0, 1], 5555))),
        );
        let c = Client {
            app,
            cookie: String::new(),
        };
        c.relogin().await
    }

    /// A second, separate login on the same app.
    async fn relogin(&self) -> Client {
        let mut c = Client {
            app: self.app.clone(),
            cookie: String::new(),
        };
        let (status, headers, _) = c
            .send("POST", "/api/login", json!({ "password": PW }).to_string())
            .await;
        assert_eq!(status, StatusCode::OK);
        let set = headers[header::SET_COOKIE].to_str().unwrap();
        c.cookie = set.split(';').next().unwrap().to_owned();
        c
    }

    async fn json(
        &self,
        method: &str,
        uri: &str,
        body: serde_json::Value,
    ) -> (StatusCode, serde_json::Value) {
        let (status, _, b) = self.send(method, uri, body.to_string()).await;
        (
            status,
            serde_json::from_str(&b).unwrap_or(serde_json::Value::Null),
        )
    }

    async fn send(&self, method: &str, uri: &str, body: String) -> (StatusCode, HeaderMap, String) {
        let mut r = Request::builder()
            .method(method)
            .uri(uri)
            .header(header::HOST, "kvm.test")
            .header(header::CONTENT_TYPE, "application/json");
        if !self.cookie.is_empty() {
            r = r.header(header::COOKIE, &self.cookie);
        }
        let resp = self
            .app
            .clone()
            .oneshot(r.body(Body::from(body)).unwrap())
            .await
            .unwrap();
        let status = resp.status();
        let headers = resp.headers().clone();
        let b = resp.into_body().collect().await.unwrap().to_bytes();
        (status, headers, String::from_utf8_lossy(&b).into_owned())
    }
}

#[derive(Debug, Clone)]
struct Got {
    at: Instant,
    mid: Mid,
    key: bool,
    /// RTP time, 90 kHz, extended to 64 bit by str0m.
    time: u64,
    contiguous: bool,
    data: Arc<[u8]>,
    /// Playout delay (min, max) in ms from the header extension, if present.
    playout_ms: Option<(u64, u64)>,
    /// VP8 PictureID (RFC 7741), extended by str0m, if present.
    picture_id: Option<u64>,
    /// The codec of the payload type the frame came on.
    codec: str0m::format::Codec,
}

struct Viewer {
    id: String,
    frames: Arc<Mutex<Vec<Got>>>,
    stall: Arc<AtomicBool>,
    pli: Arc<AtomicBool>,
    stop: Arc<AtomicBool>,
    /// Extra one-way delay on the path to the viewer, µs: received packets
    /// wait this long (first in, first out) before the viewer sees them, like
    /// a queue on a Wi-Fi link whose delay jumps around.
    delay_us: Arc<AtomicU64>,
    /// Received (S)RTP packets to throw away, like losses on the way.
    drop_rtp: Arc<AtomicU64>,
    thread: Option<JoinHandle<()>>,
}

/// How the test viewer talks to the server.
enum Link {
    Udp(UdpSocket),
    /// ICE-TCP, RFC 4571 framing, like a browser's active TCP candidate.
    Tcp(std::net::TcpStream, Vec<u8>),
}

impl Viewer {
    async fn connect(c: &Client) -> Viewer {
        Self::connect_as(c, None, false).await
    }

    /// `client_id` goes into the offer; `tcp` restricts the viewer to ICE-TCP.
    async fn connect_as(c: &Client, client_id: Option<&str>, tcp: bool) -> Viewer {
        Self::connect_opts(c, client_id, tcp, true).await
    }

    /// `playout_delay`: offer the playout-delay header extension, at the id
    /// Chrome uses (6), as Chrome and Safari do.
    async fn connect_opts(
        c: &Client,
        client_id: Option<&str>,
        tcp: bool,
        playout_delay: bool,
    ) -> Viewer {
        str0m::crypto::from_feature_flags().install_process_default();
        // Default codec set (VP8, VP9, H.264 in several profiles, AV1, ...),
        // like a browser's offer: the answer keeps H.264 and VP8.
        let mut cfg = RtcConfig::new();
        if playout_delay {
            cfg.extension_map()
                .set(6, str0m::rtp::Extension::PlayoutDelay);
        }
        let mut rtc = cfg.build(Instant::now());
        let udp = if tcp {
            None
        } else {
            let socket = UdpSocket::bind("127.0.0.1:0").unwrap();
            let local = socket.local_addr().unwrap();
            rtc.add_local_candidate(Candidate::host(local, "udp").unwrap());
            Some(socket)
        };
        let mut api = rtc.sdp_api();
        let mid = api.add_media(MediaKind::Video, Direction::RecvOnly, None, None, None);
        let (offer, pending) = api.apply().unwrap();

        let mut body = json!({ "type": "offer", "sdp": offer.to_sdp_string() });
        if let Some(id) = client_id {
            body["client_id"] = json!(id);
        }
        let (status, _, b) = c.send("POST", "/api/webrtc/offer", body.to_string()).await;
        assert_eq!(status, StatusCode::OK, "{b}");
        let v: serde_json::Value = serde_json::from_str(&b).unwrap();
        let sdp = v["sdp"].as_str().unwrap();
        assert!(sdp.contains("a=ice-lite"), "{sdp}");
        assert!(sdp.contains("H264/90000"), "{sdp}");
        assert!(sdp.contains("packetization-mode=1"), "{sdp}");
        // VP8 is answered only by builds with the VP8 software encoder.
        assert_eq!(
            sdp.contains("VP8/90000"),
            cfg!(feature = "sw-encoder"),
            "{sdp}"
        );
        assert!(sdp.contains("a=candidate"), "{sdp}");
        let answer = SdpAnswer::from_sdp_string(sdp).unwrap();
        rtc.sdp_api().accept_answer(pending, answer).unwrap();
        let link = match udp {
            Some(socket) => Link::Udp(socket),
            None => {
                let server = tcp_candidates(sdp)[0];
                let stream = std::net::TcpStream::connect(server).unwrap();
                stream.set_nodelay(true).unwrap();
                let local = stream.local_addr().unwrap();
                let c = Candidate::builder()
                    .tcp()
                    .host(local)
                    .tcptype(str0m::net::TcpType::Active)
                    .build()
                    .unwrap();
                rtc.add_local_candidate(c);
                Link::Tcp(stream, Vec::new())
            }
        };

        let frames = Arc::new(Mutex::new(Vec::new()));
        let stall = Arc::new(AtomicBool::new(false));
        let pli = Arc::new(AtomicBool::new(false));
        let stop = Arc::new(AtomicBool::new(false));
        let delay_us = Arc::new(AtomicU64::new(0));
        let (f, st, p, sp) = (frames.clone(), stall.clone(), pli.clone(), stop.clone());
        let sk = delay_us.clone();
        let drop_rtp = Arc::new(AtomicU64::new(0));
        let dr = drop_rtp.clone();
        let thread = std::thread::spawn(move || viewer_loop(rtc, link, mid, f, st, p, sp, sk, dr));
        Viewer {
            id: v["session_id"].as_str().unwrap().to_owned(),
            frames,
            stall,
            pli,
            stop,
            delay_us,
            drop_rtp,
            thread: Some(thread),
        }
    }

    /// A viewer offering video and/or audio (recvonly), over UDP.
    async fn connect_media(
        c: &Client,
        video: bool,
        audio: bool,
        client_id: &str,
    ) -> (Viewer, Option<Mid>, Option<Mid>, String) {
        str0m::crypto::from_feature_flags().install_process_default();
        let mut rtc = RtcConfig::new().build(Instant::now());
        let socket = UdpSocket::bind("127.0.0.1:0").unwrap();
        rtc.add_local_candidate(Candidate::host(socket.local_addr().unwrap(), "udp").unwrap());
        let mut api = rtc.sdp_api();
        let vmid =
            video.then(|| api.add_media(MediaKind::Video, Direction::RecvOnly, None, None, None));
        let amid =
            audio.then(|| api.add_media(MediaKind::Audio, Direction::RecvOnly, None, None, None));
        let (offer, pending) = api.apply().unwrap();
        let body = json!({ "type": "offer", "sdp": offer.to_sdp_string(), "client_id": client_id });
        let (status, _, b) = c.send("POST", "/api/webrtc/offer", body.to_string()).await;
        assert_eq!(status, StatusCode::OK, "{b}");
        let v: serde_json::Value = serde_json::from_str(&b).unwrap();
        let sdp = v["sdp"].as_str().unwrap().to_owned();
        let answer = SdpAnswer::from_sdp_string(&sdp).unwrap();
        rtc.sdp_api().accept_answer(pending, answer).unwrap();
        let frames = Arc::new(Mutex::new(Vec::new()));
        let (stall, pli, stop) = (
            Arc::new(AtomicBool::new(false)),
            Arc::new(AtomicBool::new(false)),
            Arc::new(AtomicBool::new(false)),
        );
        let delay_us = Arc::new(AtomicU64::new(0));
        let drop_rtp = Arc::new(AtomicU64::new(0));
        let (f, st, p, sp, sk, dr) = (
            frames.clone(),
            stall.clone(),
            pli.clone(),
            stop.clone(),
            delay_us.clone(),
            drop_rtp.clone(),
        );
        let mid = vmid.or(amid).unwrap();
        let thread = std::thread::spawn(move || {
            viewer_loop(rtc, Link::Udp(socket), mid, f, st, p, sp, sk, dr)
        });
        let viewer = Viewer {
            id: v["session_id"].as_str().unwrap().to_owned(),
            frames,
            stall,
            pli,
            stop,
            delay_us,
            drop_rtp,
            thread: Some(thread),
        };
        (viewer, vmid, amid, sdp)
    }

    fn of(&self, mid: Option<Mid>) -> Vec<Got> {
        self.frames
            .lock()
            .unwrap()
            .iter()
            .filter(|g| Some(g.mid) == mid)
            .cloned()
            .collect()
    }

    fn frames(&self) -> Vec<Got> {
        self.frames.lock().unwrap().clone()
    }

    fn count_since(&self, t: Instant) -> usize {
        self.frames
            .lock()
            .unwrap()
            .iter()
            .filter(|g| g.at >= t)
            .count()
    }

    async fn wait_frames(&self, n: usize, timeout: Duration) {
        let t = Instant::now();
        while self.frames.lock().unwrap().len() < n {
            assert!(
                t.elapsed() < timeout,
                "only {} frames after {timeout:?}",
                self.frames.lock().unwrap().len()
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }
}

impl Drop for Viewer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

/// `ip:port` of every `tcptype passive` candidate in an SDP.
fn tcp_candidates(sdp: &str) -> Vec<std::net::SocketAddr> {
    sdp.lines()
        .filter(|l| {
            l.starts_with("a=candidate") && l.contains(" tcp ") && l.contains("tcptype passive")
        })
        .map(|l| {
            let f: Vec<&str> = l.split_whitespace().collect();
            let ip: std::net::IpAddr = f[4].parse().unwrap();
            std::net::SocketAddr::new(ip, f[5].parse().unwrap())
        })
        .collect()
}

/// `ip port` of every UDP candidate in an SDP.
fn udp_candidates(sdp: &str) -> Vec<String> {
    sdp.lines()
        .filter(|l| l.starts_with("a=candidate") && l.to_lowercase().contains(" udp "))
        .map(|l| {
            let f: Vec<&str> = l.split_whitespace().collect();
            format!("{} {}", f[4], f[5])
        })
        .collect()
}

#[allow(clippy::too_many_arguments)]
fn viewer_loop(
    mut rtc: str0m::Rtc,
    mut link: Link,
    mid: Mid,
    frames: Arc<Mutex<Vec<Got>>>,
    stall: Arc<AtomicBool>,
    pli: Arc<AtomicBool>,
    stop: Arc<AtomicBool>,
    delay_us: Arc<AtomicU64>,
    drop_rtp: Arc<AtomicU64>,
) {
    use std::collections::VecDeque;
    use std::io::{Read, Write};
    // Packets held back by the injected path delay: (due, proto, source, data).
    let mut held: VecDeque<(Instant, Protocol, std::net::SocketAddr, Vec<u8>)> = VecDeque::new();
    let (local, remote) = match &link {
        Link::Udp(s) => (s.local_addr().unwrap(), None),
        Link::Tcp(s, _) => (s.local_addr().unwrap(), Some(s.peer_addr().unwrap())),
    };
    let mut buf = vec![0u8; 2000];
    while !stop.load(Ordering::SeqCst) {
        if stall.load(Ordering::SeqCst) {
            // Stop feeding input entirely: no reads, no timeouts, nothing sent.
            std::thread::sleep(Duration::from_millis(20));
            continue;
        }
        if pli.swap(false, Ordering::SeqCst) {
            let mut w = rtc.writer(mid).unwrap();
            w.request_keyframe(None, KeyframeRequestKind::Pli).unwrap();
        }
        let timeout = loop {
            match rtc.poll_output().unwrap() {
                Output::Timeout(t) => break t,
                Output::Transmit(t) => match &mut link {
                    Link::Udp(s) => {
                        let _ = s.send_to(&t.contents, t.destination);
                    }
                    Link::Tcp(s, _) => {
                        let mut v = (t.contents.len() as u16).to_be_bytes().to_vec();
                        v.extend_from_slice(&t.contents);
                        let _ = s.write_all(&v);
                    }
                },
                Output::Event(Event::MediaData(d)) => {
                    let key = matches!(d.codec_extra, CodecExtra::H264(e) if e.is_keyframe)
                        || matches!(d.codec_extra, CodecExtra::Vp8(e) if e.is_keyframe);
                    let picture_id = match d.codec_extra {
                        CodecExtra::Vp8(e) => e.picture_id,
                        _ => None,
                    };
                    frames.lock().unwrap().push(Got {
                        at: Instant::now(),
                        mid: d.mid,
                        key,
                        time: d.time.numer(),
                        contiguous: d.contiguous,
                        data: d.data.clone(),
                        playout_ms: d
                            .ext_vals
                            .play_delay_min
                            .zip(d.ext_vals.play_delay_max)
                            .map(|(a, b)| (a.as_micros() / 1000, b.as_micros() / 1000)),
                        picture_id,
                        codec: d.params.spec().codec,
                    });
                }
                Output::Event(_) => {}
            }
        };
        let timeout = held.front().map_or(timeout, |h| timeout.min(h.0));
        let wait = timeout
            .saturating_duration_since(Instant::now())
            .clamp(Duration::from_millis(1), Duration::from_millis(20));
        let packets: Vec<(Protocol, std::net::SocketAddr, Vec<u8>)> = match &mut link {
            Link::Udp(socket) => {
                socket.set_read_timeout(Some(wait)).unwrap();
                buf.resize(2000, 0);
                match socket.recv_from(&mut buf) {
                    Ok((n, source)) => vec![(Protocol::Udp, source, buf[..n].to_vec())],
                    Err(_) => Vec::new(),
                }
            }
            Link::Tcp(stream, rx) => {
                // One packet per turn: str0m's output is drained between inputs.
                let complete = |rx: &Vec<u8>| {
                    rx.len() >= 2 && rx.len() >= 2 + u16::from_be_bytes([rx[0], rx[1]]) as usize
                };
                if !complete(rx) {
                    stream.set_read_timeout(Some(wait)).unwrap();
                    buf.resize(65536, 0);
                    if let Ok(n) = stream.read(&mut buf) {
                        rx.extend_from_slice(&buf[..n]);
                    }
                }
                if complete(rx) {
                    let n = u16::from_be_bytes([rx[0], rx[1]]) as usize;
                    let p = rx[2..2 + n].to_vec();
                    rx.drain(..2 + n);
                    vec![(Protocol::Tcp, remote.unwrap(), p)]
                } else {
                    Vec::new()
                }
            }
        };
        let now = Instant::now();
        let extra = Duration::from_micros(delay_us.load(Ordering::SeqCst));
        for (proto, source, data) in packets {
            let rtp = data.len() > 12 && data[0] >> 6 == 2 && !(192..=223).contains(&data[1]);
            if rtp
                && drop_rtp
                    .try_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_sub(1))
                    .is_ok()
            {
                continue;
            }
            // First in, first out: never before the packet ahead of it.
            let due = held.back().map_or(now + extra, |h| h.0.max(now + extra));
            held.push_back((due, proto, source, data));
        }
        let mut packets = Vec::new();
        while held.front().is_some_and(|h| h.0 <= now) {
            let (_, proto, source, data) = held.pop_front().unwrap();
            packets.push((proto, source, data));
        }
        if packets.is_empty() {
            rtc.handle_input(Input::Timeout(Instant::now())).unwrap();
        }
        for (proto, source, data) in packets {
            if let Ok(contents) = data.as_slice().try_into() {
                let input = Input::Receive(
                    Instant::now(),
                    Receive {
                        proto,
                        source,
                        destination: local,
                        contents,
                    },
                );
                rtc.handle_input(input).unwrap();
            }
        }
    }
}

#[cfg(feature = "sw-encoder")]
async fn start(idle: Duration) -> (WebRtc, Client, crate::video::PipelineHandle) {
    use crate::video::{PipelineConfig, TestPatternSource, Vp8Encoder};
    let pipeline = Pipeline::new(
        Box::new(TestPatternSource::new(320, 240, 30).unwrap()),
        // gop 0: keyframes only on request, so every keyframe is accounted for.
        Box::new(Vp8Encoder::new(500, 30, 0).unwrap()),
        PipelineConfig {
            bitrate_kbps: 500,
            gop: 0,
            ..Default::default()
        },
    );
    let handle = pipeline.handle();
    let rtc = WebRtc::start_with(EngineConfig::test(idle), Vec::new(), pipeline).unwrap();
    let client = Client::login(&rtc).await;
    (rtc, client, handle)
}

/// Is `d` a well-formed VP8 frame (RFC 6386 9.1)? Returns its size for a
/// keyframe, `Some(None)` for an interframe, `None` if malformed.
#[allow(clippy::option_option)]
fn vp8_frame(d: &[u8]) -> Option<Option<(u16, u16)>> {
    if d.len() < 3 {
        return None;
    }
    let tag = u32::from(d[0]) | u32::from(d[1]) << 8 | u32::from(d[2]) << 16;
    let (inter, show, first_part) = (tag & 1 == 1, (tag >> 4) & 1 == 1, (tag >> 5) as usize);
    if !show || first_part == 0 {
        return None;
    }
    if inter {
        return (first_part <= d.len() - 3).then_some(None);
    }
    if d.len() < 10 || d[3..6] != [0x9d, 0x01, 0x2a] || first_part > d.len() - 10 {
        return None;
    }
    let w = u16::from_le_bytes([d[6], d[7]]) & 0x3fff;
    let h = u16::from_le_bytes([d[8], d[9]]) & 0x3fff;
    Some(Some((w, h)))
}

#[cfg(feature = "sw-encoder")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn no_playout_delay_extension_unless_the_viewer_offers_it() {
    let (rtc, client, _video) = start(Duration::from_secs(10)).await;
    let v = Viewer::connect_opts(&client, None, false, false).await;
    v.wait_frames(5, Duration::from_secs(15)).await;
    assert!(v.frames().iter().all(|g| g.playout_ms.is_none()));
    let snap = rtc.snapshot().await.unwrap();
    assert!(!snap.sessions[0].playout_delay);
    drop(v);
}

#[cfg(feature = "sw-encoder")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn viewer_receives_vp8_and_keyframes_on_request() {
    let (rtc, client, video) = start(Duration::from_secs(10)).await;
    let v = Viewer::connect(&client).await;
    v.wait_frames(45, Duration::from_secs(15)).await;

    let got = v.frames();
    assert!(got[0].key, "first frame must be a keyframe");
    assert_eq!(vp8_frame(&got[0].data), Some(Some((320, 240))));
    for w in got.windows(2) {
        assert!(w[1].time > w[0].time, "frames out of order");
        assert!(w[1].contiguous, "gap in RTP sequence");
        // RFC 7741 PictureID on every frame, counting up by one.
        let (a, b) = (w[0].picture_id.unwrap(), w[1].picture_id.unwrap());
        assert_eq!(b, a + 1, "PictureID");
    }
    // Every frame asks for no jitter buffer beyond 100 ms (EngineConfig::test).
    assert!(
        got.iter().all(|g| g.playout_ms == Some((0, 100))),
        "playout delay {:?}",
        got.iter().map(|g| g.playout_ms).collect::<Vec<_>>()
    );
    let snap = rtc.snapshot().await.unwrap();
    assert!(snap.sessions[0].playout_delay);
    // Every frame received is a complete VP8 frame; keyframes have the size.
    for g in &got {
        match vp8_frame(&g.data) {
            Some(Some(size)) => assert!(g.key && size == (320, 240)),
            Some(None) => assert!(!g.key),
            None => panic!("malformed VP8 frame of {} bytes", g.data.len()),
        }
    }
    println!("RECEIVED {} VP8 frames", got.len());

    // PLI -> keyframe within 3 frames. Wait out the 500 ms merge window first.
    tokio::time::sleep(Duration::from_millis(700)).await;
    let keys_before = v.frames().iter().filter(|g| g.key).count();
    let t = Instant::now();
    v.pli.store(true, Ordering::SeqCst);
    let n = v.frames().len();
    v.wait_frames(n + 6, Duration::from_secs(5)).await;
    let after: Vec<Got> = v.frames().into_iter().filter(|g| g.at >= t).collect();
    let pos = after.iter().position(|g| g.key);
    println!("PLI: keyframe at position {pos:?} of the frames after the request");
    assert!(
        pos.is_some_and(|p| p < 3),
        "no keyframe within 3 frames: {pos:?}"
    );
    assert_eq!(v.frames().iter().filter(|g| g.key).count(), keys_before + 1);

    // Two requests 50 ms apart -> one keyframe.
    tokio::time::sleep(Duration::from_millis(700)).await;
    let keys_before = v.frames().iter().filter(|g| g.key).count();
    let merged_before = rtc.snapshot().await.unwrap().keyframe_requests_merged;
    v.pli.store(true, Ordering::SeqCst);
    tokio::time::sleep(Duration::from_millis(50)).await;
    v.pli.store(true, Ordering::SeqCst);
    tokio::time::sleep(Duration::from_millis(1000)).await;
    let keys = v.frames().iter().filter(|g| g.key).count() - keys_before;
    let snap = rtc.snapshot().await.unwrap();
    println!("TWO REQUESTS 50 ms apart: {keys} keyframe(s); snapshot {snap:?}");
    assert_eq!(keys, 1);
    assert_eq!(snap.keyframe_requests_merged, merged_before + 1);
    assert!(snap.sessions[0].keyframe_requests >= 3, "{snap:?}");

    // DELETE ends the session and the pipeline stops.
    let uri = format!("/api/webrtc/session/{}", v.id);
    let (status, _, _) = client.send("DELETE", &uri, String::new()).await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    assert!(rtc.snapshot().await.unwrap().sessions.is_empty());
    let t = Instant::now();
    while video.stats().running {
        assert!(
            t.elapsed() < Duration::from_secs(2),
            "pipeline still running"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let uri = format!("/api/webrtc/session/{}", v.id);
    let (status, _, _) = client.send("DELETE", &uri, String::new()).await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // Logging out ends the WebRTC sessions of that login.
    let v2 = Viewer::connect(&client).await;
    v2.wait_frames(5, Duration::from_secs(10)).await;
    let (status, _, _) = client.send("POST", "/api/logout", String::new()).await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let t = Instant::now();
    while !rtc.snapshot().await.unwrap().sessions.is_empty() {
        assert!(
            t.elapsed() < Duration::from_secs(2),
            "session survived logout"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    println!("LOGOUT closed the WebRTC session after {:?}", t.elapsed());
}

#[cfg(feature = "sw-encoder")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stalled_viewer_does_not_slow_the_other_and_is_removed() {
    // Shorter idle timeout than the default 10 s to keep the test quick.
    let idle = Duration::from_secs(2);
    let (rtc, client, video) = start(idle).await;
    // Two tabs of one login: distinct client ids, or b would replace a.
    let a = Viewer::connect_as(&client, Some("a"), false).await;
    let b = Viewer::connect_as(&client, Some("b"), false).await;
    a.wait_frames(20, Duration::from_secs(15)).await;
    b.wait_frames(20, Duration::from_secs(15)).await;

    let t = Instant::now();
    tokio::time::sleep(Duration::from_secs(2)).await;
    let a_before = a.count_since(t);

    b.stall.store(true, Ordering::SeqCst);
    let stalled_at = Instant::now();
    let t = Instant::now();
    tokio::time::sleep(Duration::from_secs(2)).await;
    let a_during = a.count_since(t);
    println!(
        "FPS viewer A: {:.1} before stall, {:.1} while B stalled (pipeline fps_out {:.1})",
        a_before as f32 / 2.0,
        a_during as f32 / 2.0,
        video.stats().fps_out
    );
    let diff = a_before.abs_diff(a_during);
    assert!(
        diff <= 4.max(a_before / 4),
        "A's rate changed: {a_before} -> {a_during}"
    );

    // B is removed once idle_timeout has passed without packets from it.
    loop {
        let s = rtc.snapshot().await.unwrap();
        if s.sessions.len() == 1 {
            assert_eq!(s.sessions[0].id, a.id);
            println!(
                "STALLED session removed after {:?} (idle timeout {idle:?})",
                stalled_at.elapsed()
            );
            break;
        }
        assert!(
            stalled_at.elapsed() < idle + Duration::from_secs(3),
            "stalled session still there: {s:?}"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(stalled_at.elapsed() >= idle - Duration::from_millis(100));
    // A keeps receiving.
    let n = a.frames().len();
    a.wait_frames(n + 10, Duration::from_secs(3)).await;
}

#[tokio::test]
async fn bad_offers_are_refused() {
    use crate::video::{PipelineConfig, TestPatternSource};
    struct NoEncoder;
    impl crate::video::Encoder for NoEncoder {
        fn encode(
            &mut self,
            _: &crate::video::RawFrame,
        ) -> anyhow::Result<Option<crate::video::EncodedFrame>> {
            Ok(None)
        }
        fn set_bitrate_kbps(&mut self, _: u32) {}
        fn set_gop(&mut self, _: u32) {}
        fn force_keyframe(&mut self) {}
    }
    let pipeline = Pipeline::new(
        Box::new(TestPatternSource::new(64, 64, 5).unwrap()),
        Box::new(NoEncoder),
        PipelineConfig::default(),
    );
    let rtc = WebRtc::start_with(
        EngineConfig::test(Duration::from_secs(10)),
        Vec::new(),
        pipeline,
    )
    .unwrap();

    // Two video sections.
    let mut r = RtcConfig::new().build(Instant::now());
    let mut api = r.sdp_api();
    api.add_media(MediaKind::Video, Direction::RecvOnly, None, None, None);
    api.add_media(MediaKind::Video, Direction::RecvOnly, None, None, None);
    let (offer, _) = api.apply().unwrap();
    let e = rtc
        .offer(offer.to_sdp_string(), Owner::default())
        .await
        .unwrap_err();
    assert!(matches!(e, OfferError::BadOffer(_)), "{e}");
    // Audio that the viewer would only send.
    let mut r = RtcConfig::new().build(Instant::now());
    let mut api = r.sdp_api();
    api.add_media(MediaKind::Audio, Direction::SendOnly, None, None, None);
    let (offer, _) = api.apply().unwrap();
    let e = rtc
        .offer(offer.to_sdp_string(), Owner::default())
        .await
        .unwrap_err();
    assert!(e.to_string().contains("audio section"), "{e}");

    // Video, but VP8 only (VP9 only with the VP8 encoder built in).
    let r = RtcConfig::new().clear_codecs();
    let r = if cfg!(feature = "sw-encoder") {
        r.enable_vp9(true)
    } else {
        r.enable_vp8(true)
    };
    let mut r = r.build(Instant::now());
    let mut api = r.sdp_api();
    api.add_media(MediaKind::Video, Direction::RecvOnly, None, None, None);
    let (offer, _) = api.apply().unwrap();
    let e = rtc
        .offer(offer.to_sdp_string(), Owner::default())
        .await
        .unwrap_err();
    println!("VP8/VP9-only offer: {e}");
    assert!(e.to_string().contains("H.264"), "{e}");
    assert!(rtc.snapshot().await.unwrap().sessions.is_empty());

    // Garbage over HTTP.
    let client = Client::login(&rtc).await;
    let (status, _, _) = client
        .send("POST", "/api/webrtc/offer", "{\"sdp\":\"nonsense\"}".into())
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    // Without a login: refused by the guard.
    let anon = Client {
        app: client.app.clone(),
        cookie: String::new(),
    };
    let (status, _, _) = anon.send("POST", "/api/webrtc/offer", "{}".into()).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
}

#[cfg(feature = "sw-encoder")]
fn test_pipeline(w: u32, h: u32, kbps: u32) -> Pipeline {
    use crate::video::{PipelineConfig, TestPatternSource, Vp8Encoder};
    Pipeline::new(
        Box::new(TestPatternSource::new(w, h, 30).unwrap()),
        Box::new(Vp8Encoder::new(kbps, 30, 60).unwrap()),
        PipelineConfig {
            bitrate_kbps: kbps,
            gop: 60,
            ..Default::default()
        },
    )
}

/// An offer SDP from a str0m "browser" (no viewer thread behind it).
fn plain_offer() -> String {
    str0m::crypto::from_feature_flags().install_process_default();
    let mut r = RtcConfig::new().build(Instant::now());
    let mut api = r.sdp_api();
    api.add_media(MediaKind::Video, Direction::RecvOnly, None, None, None);
    api.apply().unwrap().0.to_sdp_string()
}

#[cfg(feature = "sw-encoder")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn external_addresses_and_tcp_are_in_the_answer() {
    let cfg = EngineConfig {
        tcp_port: Some(0),
        external_port: 40123,
        ..EngineConfig::test(Duration::from_secs(10))
    };
    let ext = vec!["203.0.113.7".to_string(), "localhost".to_string()];
    let rtc = WebRtc::start_with(cfg, ext, test_pipeline(64, 64, 200)).unwrap();
    let tcp_port = rtc.tcp_port().unwrap();
    let a = rtc.offer(plain_offer(), Owner::default()).await.unwrap();
    let udp = udp_candidates(&a.sdp);
    let tcp = tcp_candidates(&a.sdp);
    println!("UDP candidates {udp:?}, TCP candidates {tcp:?}");
    let port = rtc.udp_port();
    assert!(udp.contains(&format!("127.0.0.1 {port}")), "{udp:?}");
    assert!(udp.contains(&"203.0.113.7 40123".to_string()), "{udp:?}");
    // localhost resolves to 127.0.0.1 (and maybe ::1): advertised on the external port.
    assert!(udp.contains(&"127.0.0.1 40123".to_string()), "{udp:?}");
    assert!(
        tcp.contains(&format!("127.0.0.1:{tcp_port}").parse().unwrap()),
        "{tcp:?}"
    );
    assert!(
        tcp.contains(&format!("203.0.113.7:{tcp_port}").parse().unwrap()),
        "{tcp:?}"
    );
}

#[cfg(feature = "sw-encoder")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn new_interface_is_used_without_restart() {
    let ifs: Arc<Mutex<Vec<std::net::IpAddr>>> =
        Arc::new(Mutex::new(vec!["127.0.0.1".parse().unwrap()]));
    let list = ifs.clone();
    let cfg = EngineConfig {
        addresses: Vec::new(),
        interfaces: Arc::new(move || list.lock().unwrap().clone()),
        ..EngineConfig::test(Duration::from_secs(10))
    };
    let rtc = WebRtc::start_with(cfg, Vec::new(), test_pipeline(64, 64, 200)).unwrap();
    let client = Client::login(&rtc).await;
    let first = rtc.offer(plain_offer(), Owner::default()).await.unwrap();
    assert!(!first.sdp.contains("127.0.0.2"), "{}", first.sdp);
    // A "VPN" comes up and the old address goes away.
    *ifs.lock().unwrap() = vec!["127.0.0.2".parse().unwrap()];
    let v = Viewer::connect(&client).await;
    v.wait_frames(5, Duration::from_secs(15)).await;
    let snap = rtc.snapshot().await.unwrap();
    let s = snap.sessions.iter().find(|s| s.id == v.id).unwrap();
    println!("NEW INTERFACE: session {s:?}");
    // The stats event may lag the first frames by up to its 1 s interval.
    let t = Instant::now();
    loop {
        let snap = rtc.snapshot().await.unwrap();
        let s = snap.sessions.iter().find(|s| s.id == v.id).unwrap();
        if let Some(c) = &s.candidate {
            assert_eq!(c.local.ip().to_string(), "127.0.0.2");
            assert_eq!(c.protocol, "udp");
            assert_eq!(c.network, "local");
            break;
        }
        assert!(
            t.elapsed() < Duration::from_secs(5),
            "no candidate pair in stats"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

/// Addresses come and go while a viewer streams on another one: a new address is bound
/// and a vanished one closed without a restart, and the running session never notices.
#[cfg(feature = "sw-encoder")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn udp_sockets_follow_the_interfaces_without_disturbing_sessions() {
    let one: std::net::IpAddr = "127.0.0.1".parse().unwrap();
    let two: std::net::IpAddr = "127.0.0.2".parse().unwrap();
    let ifs = Arc::new(Mutex::new(vec![one]));
    let list = ifs.clone();
    let rtc = WebRtc::start_for_tests_on(
        move || list.lock().unwrap().clone(),
        test_pipeline(64, 64, 200),
    );
    let port = rtc.udp_port();
    let client = Client::login(&rtc).await;
    let v = Viewer::connect(&client).await;
    v.wait_frames(5, Duration::from_secs(15)).await;
    let wait_bound = |want: Vec<std::net::IpAddr>| {
        let rtc = rtc.clone();
        async move {
            let want: Vec<SocketAddr> = want
                .into_iter()
                .map(|ip| SocketAddr::new(ip, port))
                .collect();
            let t = Instant::now();
            loop {
                let got = rtc.snapshot().await.unwrap().udp_addresses;
                if got == want {
                    return;
                }
                assert!(
                    t.elapsed() < Duration::from_secs(3),
                    "bound {got:?}, want {want:?}"
                );
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        }
    };
    ifs.lock().unwrap().push(two);
    wait_bound(vec![one, two]).await;
    // (link::tests::a_helper_reaches_an_address_that_appeared_at_runtime dials one.)
    let t = Instant::now();
    v.wait_frames(v.frames().len() + 5, Duration::from_secs(10))
        .await;
    ifs.lock().unwrap().retain(|ip| *ip != two);
    wait_bound(vec![one]).await;
    let before = v.frames().len();
    v.wait_frames(before + 10, Duration::from_secs(10)).await;
    println!(
        "ADDRESSES: {} frames during the changes ({:?})",
        v.frames().len(),
        t.elapsed()
    );
    let snap = rtc.snapshot().await.unwrap();
    let s = snap.sessions.iter().find(|s| s.id == v.id).unwrap();
    assert!(s.connected, "{s:?}");
    for g in v.frames().windows(2) {
        assert!(
            g[1].contiguous,
            "gap in RTP sequence while addresses changed"
        );
    }
}

/// `webrtc.addresses` fixes the sockets: the interface list is not followed.
#[cfg(feature = "sw-encoder")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn configured_addresses_do_not_follow_the_interfaces() {
    let ifs = Arc::new(Mutex::new(vec!["127.0.0.2".parse().unwrap()]));
    let list = ifs.clone();
    let cfg = EngineConfig {
        interfaces: Arc::new(move || list.lock().unwrap().clone()),
        ..EngineConfig::test(Duration::from_secs(10))
    };
    let rtc = WebRtc::start_with(cfg, Vec::new(), test_pipeline(64, 64, 200)).unwrap();
    let want = vec![SocketAddr::new(
        "127.0.0.1".parse().unwrap(),
        rtc.udp_port(),
    )];
    assert_eq!(rtc.snapshot().await.unwrap().udp_addresses, want);
    *ifs.lock().unwrap() = vec!["127.0.0.3".parse().unwrap()];
    tokio::time::sleep(Duration::from_millis(400)).await;
    assert_eq!(rtc.snapshot().await.unwrap().udp_addresses, want);
}

#[cfg(feature = "sw-encoder")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn tcp_only_viewer_receives_frames() {
    let cfg = EngineConfig {
        tcp_port: Some(0),
        ..EngineConfig::test(Duration::from_secs(10))
    };
    let rtc = WebRtc::start_with(cfg, Vec::new(), test_pipeline(320, 240, 300)).unwrap();
    let client = Client::login(&rtc).await;
    let v = Viewer::connect_as(&client, None, true).await;
    v.wait_frames(30, Duration::from_secs(20)).await;
    let got = v.frames();
    assert!(got[0].key);
    for w in got.windows(2) {
        assert!(w[1].contiguous, "gap in RTP sequence over TCP");
    }
    let pictures = got.iter().filter(|g| vp8_frame(&g.data).is_some()).count();
    let t = Instant::now();
    let cand = loop {
        let snap = rtc.snapshot().await.unwrap();
        if let Some(c) = snap.sessions[0].candidate.clone() {
            break c;
        }
        assert!(
            t.elapsed() < Duration::from_secs(5),
            "no candidate pair in stats"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    };
    println!(
        "TCP VIEWER: {} frames, {pictures} well-formed, pair {cand:?}",
        got.len()
    );
    assert_eq!(pictures, got.len());
    assert_eq!(cand.protocol, "tcp");
    assert_eq!(cand.local.port(), rtc.tcp_port().unwrap());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reconnect_replaces_and_limit_refuses() {
    use crate::video::{PipelineConfig, TestPatternSource};
    struct NoEncoder;
    impl crate::video::Encoder for NoEncoder {
        fn encode(
            &mut self,
            _: &crate::video::RawFrame,
        ) -> anyhow::Result<Option<crate::video::EncodedFrame>> {
            Ok(None)
        }
        fn set_bitrate_kbps(&mut self, _: u32) {}
        fn set_gop(&mut self, _: u32) {}
        fn force_keyframe(&mut self) {}
    }
    let pipeline = Pipeline::new(
        Box::new(TestPatternSource::new(64, 64, 5).unwrap()),
        Box::new(NoEncoder),
        PipelineConfig::default(),
    );
    let rtc = WebRtc::start_with(
        EngineConfig::test(Duration::from_secs(30)),
        Vec::new(),
        pipeline,
    )
    .unwrap();
    let a = Client::login(&rtc).await;
    let post = |c: &Client, client_id: Option<&str>| {
        let mut body = json!({ "type": "offer", "sdp": plain_offer() });
        if let Some(id) = client_id {
            body["client_id"] = json!(id);
        }
        let c = Client {
            app: c.app.clone(),
            cookie: c.cookie.clone(),
        };
        async move { c.json("POST", "/api/webrtc/offer", body).await }
    };
    let ids = |snap: Snapshot| snap.sessions.into_iter().map(|s| s.id).collect::<Vec<_>>();

    // Same login, no client_id: the second offer replaces the first.
    let (st, first) = post(&a, None).await;
    assert_eq!(st, StatusCode::OK);
    let (st, second) = post(&a, None).await;
    assert_eq!(st, StatusCode::OK);
    let now = ids(rtc.snapshot().await.unwrap());
    println!(
        "REPLACE: first {} second {} now {now:?}",
        first["session_id"], second["session_id"]
    );
    assert_eq!(now, vec![second["session_id"].as_str().unwrap().to_owned()]);

    // A bad offer does not close it.
    let (st, _) = a
        .json("POST", "/api/webrtc/offer", json!({ "sdp": "nonsense" }))
        .await;
    assert_eq!(st, StatusCode::BAD_REQUEST);
    assert_eq!(rtc.snapshot().await.unwrap().sessions.len(), 1);

    // Other tabs (client_id) and another login fill up to the limit of 4.
    let (st, tab1) = post(&a, Some("tab-1")).await;
    assert_eq!(st, StatusCode::OK);
    let (st, _) = post(&a, Some("tab-2")).await;
    assert_eq!(st, StatusCode::OK);
    let b = a.relogin().await;
    let (st, _) = post(&b, None).await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(rtc.snapshot().await.unwrap().sessions.len(), 4);

    // A fifth owner is refused.
    let (st, e) = post(&b, Some("tab-9")).await;
    println!("FIFTH: {st} {e}");
    assert_eq!(st, StatusCode::TOO_MANY_REQUESTS);
    assert!(e["error"].as_str().unwrap().contains("limit 4"), "{e}");
    assert_eq!(rtc.snapshot().await.unwrap().sessions.len(), 4);

    // A reconnect at the limit fits: it replaces its own session.
    let (st, tab1b) = post(&a, Some("tab-1")).await;
    assert_eq!(st, StatusCode::OK);
    let now = ids(rtc.snapshot().await.unwrap());
    assert_eq!(now.len(), 4);
    assert!(!now.contains(&tab1["session_id"].as_str().unwrap().to_owned()));
    assert!(now.contains(&tab1b["session_id"].as_str().unwrap().to_owned()));
    let snap = rtc.snapshot().await.unwrap();
    assert!(snap
        .sessions
        .iter()
        .any(|s| s.client_id.as_deref() == Some("tab-1")));

    // client_id must be 1..64 characters.
    let body = json!({ "sdp": plain_offer(), "client_id": "" });
    let (st, _) = a.json("POST", "/api/webrtc/offer", body).await;
    assert_eq!(st, StatusCode::BAD_REQUEST);
}

#[cfg(feature = "sw-encoder")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn settings_change_measured_kbps_and_persist() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.toml");
    std::fs::write(
        &path,
        "# keep me\n[server]\nlisten = \"127.0.0.1:1\"\n\n[video]\n# bitrate comment\nbitrate_kbps = 40\n",
    )
    .unwrap();
    // The moving bars need under 200 kbit/s at this size, so the low
    // setting is far below that to be visible in the measurement.
    let pipeline = test_pipeline(640, 480, 40);
    let video = pipeline.handle();
    let rtc = WebRtc::start_with(
        EngineConfig::test(Duration::from_secs(10)),
        Vec::new(),
        pipeline,
    )
    .unwrap();
    let state = crate::web::AppState {
        video: Some(video.clone()),
        webrtc: Some(rtc.clone()),
        settings: Arc::new(Mutex::new(crate::web::video::VideoSettings {
            bitrate_kbps: 40,
            fps_limit: 0,
            gop: 60,
            auto: false,
        })),
        config_path: Some(path.clone()),
        presets: Arc::new(crate::config::Preset::defaults()),
        ..Default::default()
    };
    let c = Client::login_with(&state).await;

    // No viewer: stats are well-defined, the pipeline is stopped.
    let (st, s) = c.json("GET", "/api/video/stats", json!(null)).await;
    println!("STATS, no viewer: {s}");
    assert_eq!(st, StatusCode::OK);
    assert_eq!(s["video"]["running"], json!(false));
    assert_eq!(s["webrtc"]["sessions"], json!([]));
    assert_eq!(s["settings"]["bitrate_kbps"], json!(40));

    // Bad values are refused and change nothing.
    for bad in [
        json!({ "bitrate_kbps": 5 }),
        json!({ "fps_limit": 500 }),
        json!({ "gop": 5000 }),
        json!({ "bitrate": 300 }),
    ] {
        let (st, _) = c.json("PUT", "/api/video/settings", bad.clone()).await;
        assert_eq!(st, StatusCode::BAD_REQUEST, "{bad}");
    }

    let v = Viewer::connect(&c).await;
    v.wait_frames(10, Duration::from_secs(20)).await;

    async fn sent_kbps(c: &Client, secs: u64) -> (f64, f64) {
        // Let the encoder settle, then average a few stats readings.
        tokio::time::sleep(Duration::from_secs(secs)).await;
        let mut k = Vec::new();
        let mut enc = Vec::new();
        for _ in 0..3 {
            let (_, s) = c.json("GET", "/api/video/stats", json!(null)).await;
            k.push(s["webrtc"]["sessions"][0]["sent_kbps"].as_f64().unwrap());
            enc.push(s["video"]["bitrate_kbps"].as_f64().unwrap());
            tokio::time::sleep(Duration::from_millis(1100)).await;
        }
        (
            k.iter().sum::<f64>() / k.len() as f64,
            enc.iter().sum::<f64>() / enc.len() as f64,
        )
    }
    let (low, low_enc) = sent_kbps(&c, 3).await;

    let (st, s) = c
        .json(
            "PUT",
            "/api/video/settings",
            json!({ "bitrate_kbps": 2000 }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(
        (&s["bitrate_kbps"], &s["fps_limit"], &s["gop"], &s["auto"]),
        (&json!(2000), &json!(0), &json!(60), &json!(false))
    );
    assert_eq!(s["presets"][0]["name"], json!("LAN"), "{s}");
    let (high, high_enc) = sent_kbps(&c, 3).await;
    let (_, s) = c.json("GET", "/api/video/stats", json!(null)).await;
    println!("STATS at 2000: {s}");
    println!(
        "SETTINGS: at 40 kbps cap sent {low:.0} kbps (encoder {low_enc:.0}); at 2000 sent {high:.0} (encoder {high_enc:.0})"
    );
    assert!(low > 0.0);
    assert!(high > low * 2.0, "sent kbps {low:.0} -> {high:.0}");
    let sess = &s["webrtc"]["sessions"][0];
    let state = sess["state"].as_str().unwrap();
    assert!(state == "connected" || state == "completed", "{sess}");
    assert!(sess["fps"].as_f64().unwrap() > 5.0, "{sess}");
    assert_eq!(sess["candidate"]["protocol"], json!("udp"));
    // The software encoder: VP8, so no H.264 level.
    assert_eq!(s["video"]["codec"], json!("vp8"), "{s}");
    assert!(s["video"]["level_idc"].is_null(), "{s}");

    // In memory until Save.
    let text = std::fs::read_to_string(&path).unwrap();
    assert!(!text.contains("bitrate_kbps = 2000"), "{text}");
    let (st, r) = c.json("POST", "/api/settings/save", json!(null)).await;
    assert_eq!(st, StatusCode::OK, "{r}");

    // Persisted, other keys and comments kept, mode 0600.
    let text = std::fs::read_to_string(&path).unwrap();
    println!("CONFIG FILE after PUT:\n{text}");
    assert!(text.contains("# keep me") && text.contains("# bitrate comment"));
    assert!(text.contains("listen = \"127.0.0.1:1\""));
    let cfg: crate::config::Config = toml::from_str(&text).unwrap();
    assert_eq!(
        (
            cfg.video.bitrate_kbps,
            cfg.video.fps_limit,
            cfg.video.gop,
            cfg.video.auto_bitrate
        ),
        (2000, 0, 60, false)
    );
    use std::os::unix::fs::PermissionsExt;
    let mode = std::fs::metadata(&path).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o600);

    // Partial update keeps the other fields; GET returns them.
    let (st, _) = c
        .json(
            "PUT",
            "/api/video/settings",
            json!({ "fps_limit": 15, "gop": 30 }),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    let (_, s) = c.json("GET", "/api/video/settings", json!(null)).await;
    assert_eq!(
        (&s["bitrate_kbps"], &s["fps_limit"], &s["gop"], &s["auto"]),
        (&json!(2000), &json!(15), &json!(30), &json!(false))
    );
    // A preset sets cap and fps limit; an unknown one is refused.
    let (st, s) = c
        .json("PUT", "/api/video/settings", json!({ "preset": "Mobile" }))
        .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(
        (&s["bitrate_kbps"], &s["fps_limit"]),
        (&json!(1000), &json!(15))
    );
    let (st, _) = c
        .json("PUT", "/api/video/settings", json!({ "preset": "Nope" }))
        .await;
    assert_eq!(st, StatusCode::BAD_REQUEST);
    let (st, s) = c
        .json("PUT", "/api/video/settings", json!({ "auto": true }))
        .await;
    assert_eq!((st, &s["auto"]), (StatusCode::OK, &json!(true)));
    let (st, r) = c.json("POST", "/api/settings/save", json!(null)).await;
    assert_eq!(st, StatusCode::OK, "{r}");
    let text = std::fs::read_to_string(&path).unwrap();
    assert!(text.contains("auto_bitrate = true"), "{text}");
    drop(v);
}

#[test]
fn twcc_in_offer() {
    use super::engine::offers_twcc;
    let o = plain_offer();
    assert!(offers_twcc(&o), "str0m offers TWCC: {o}");
    let no_fb: String = o
        .lines()
        .filter(|l| !l.contains("transport-cc"))
        .map(|l| format!("{l}\r\n"))
        .collect();
    assert!(!offers_twcc(&no_fb));
    let no_ext: String = o
        .lines()
        .filter(|l| !l.contains("transport-wide-cc"))
        .map(|l| format!("{l}\r\n"))
        .collect();
    assert!(!offers_twcc(&no_ext));
}

#[test]
fn private_networks() {
    use super::engine::is_private;
    for ip in [
        "192.168.1.2",
        "10.0.0.1",
        "172.16.5.5",
        "100.101.102.103",
        "127.0.0.1",
        "fd7a:115c:a1e0::1",
        "::ffff:10.1.2.3",
    ] {
        assert!(is_private(ip.parse().unwrap()), "{ip}");
    }
    for ip in ["203.0.113.7", "8.8.8.8", "100.128.0.1", "2001:db8::1"] {
        assert!(!is_private(ip.parse().unwrap()), "{ip}");
    }
}

#[test]
fn doctor_explains_no_turn() {
    let out = doctor(&WebRtcConfig::default()).join("\n");
    println!("{out}");
    assert!(out.contains("no TURN"));
    assert!(out.contains("ICE-TCP passive candidate on tcp port 8090"));
}

// ---- Bandwidth ----

/// A picture that changes completely every frame (blocks of random grey
/// levels), so the encoder uses all the bitrate it is given.
struct NoiseSource {
    w: u32,
    h: u32,
    interval: Duration,
    next: Instant,
    seed: u32,
    /// While false the picture repeats (a still screen); `None` = always moving.
    moving: Option<Arc<AtomicBool>>,
    last: Option<bytes::Bytes>,
}

impl NoiseSource {
    fn new(w: u32, h: u32, fps: u32) -> Self {
        Self {
            w,
            h,
            interval: Duration::from_secs(1) / fps,
            next: Instant::now(),
            seed: 0x1234_5678,
            moving: None,
            last: None,
        }
    }

    /// Moves only while `moving` is set.
    fn switched(w: u32, h: u32, fps: u32, moving: Arc<AtomicBool>) -> Self {
        Self {
            moving: Some(moving),
            ..Self::new(w, h, fps)
        }
    }
}

impl crate::video::VideoSource for NoiseSource {
    fn next_frame(&mut self) -> anyhow::Result<crate::video::SourceEvent> {
        use crate::video::{now_us, PixelFormat, RawFrame, SourceEvent};
        let now = Instant::now();
        if now < self.next {
            std::thread::sleep(self.next - now);
        }
        self.next = self.next.max(now) + self.interval;
        let still = self
            .moving
            .as_ref()
            .is_some_and(|m| !m.load(Ordering::SeqCst));
        if let (true, Some(last)) = (still, &self.last) {
            return Ok(SourceEvent::Frame(RawFrame {
                format: PixelFormat::I420,
                width: self.w,
                height: self.h,
                captured_us: now_us(),
                data: last.clone(),
            }));
        }
        let (w, h) = (self.w as usize, self.h as usize);
        let mut data = vec![128u8; w * h * 3 / 2];
        let mut x = self.seed;
        // 4x4 blocks of one random level each: noisy but not pure white noise.
        for by in 0..h / 4 {
            for bx in 0..w / 4 {
                x ^= x << 13;
                x ^= x >> 17;
                x ^= x << 5;
                let v = (x & 0xff) as u8;
                for row in by * 4..by * 4 + 4 {
                    data[row * w + bx * 4..row * w + bx * 4 + 4].fill(v);
                }
            }
        }
        self.seed = x;
        let data: bytes::Bytes = data.into();
        self.last = Some(data.clone());
        Ok(SourceEvent::Frame(RawFrame {
            format: PixelFormat::I420,
            width: self.w,
            height: self.h,
            captured_us: now_us(),
            data,
        }))
    }
}

#[cfg(feature = "sw-encoder")]
fn bw_engine(
    source: Box<dyn crate::video::VideoSource>,
    limits: Limits,
    throttle_kbps: u32,
    drop_same: bool,
    idle: Duration,
) -> (WebRtc, crate::video::PipelineHandle) {
    use crate::video::{PipelineConfig, Vp8Encoder};
    let pipeline = Pipeline::new(
        source,
        Box::new(Vp8Encoder::new(limits.cap_kbps, 30, 0).unwrap()),
        PipelineConfig {
            bitrate_kbps: limits.cap_kbps,
            gop: 0,
            drop_same_frames: drop_same,
            ..Default::default()
        },
    );
    let handle = pipeline.handle();
    let cfg = EngineConfig {
        limits: Some(limits),
        throttle_kbps,
        ..EngineConfig::test(idle)
    };
    (
        WebRtc::start_with(cfg, Vec::new(), pipeline).unwrap(),
        handle,
    )
}

/// One reading every `step`: (seconds since `t0`, bandwidth, encoder kbps
/// over the last second, first session).
#[derive(Debug, Clone)]
struct Sample {
    t: f64,
    bw: super::engine::Bandwidth,
    enc_kbps: f32,
    session: Option<SessionInfo>,
    /// Datagrams the debug bottleneck dropped so far.
    dropped: u64,
}

async fn sample(rtc: &WebRtc, video: &crate::video::PipelineHandle, t0: Instant) -> Sample {
    let snap = rtc.snapshot().await.unwrap();
    Sample {
        t: t0.elapsed().as_secs_f64(),
        bw: snap.bandwidth,
        enc_kbps: video.stats().bitrate_kbps,
        session: snap.sessions.into_iter().next(),
        dropped: snap.throttle_dropped,
    }
}

fn line(s: &Sample) -> String {
    let sess = s.session.as_ref();
    format!(
        "t={:5.1}s est={:>6} raw={:>6}{} eff={:>5} enc={:6.0} media={:6.0} pad={:5.0} wire={:6.0} reason={:?} dropped={}",
        s.t,
        s.bw.estimate_kbps.map_or("-".into(), |e| format!("{e:.0}")),
        sess.and_then(|x| x.estimate_kbps)
            .map_or("-".into(), |e| format!("{e:.0}")),
        if sess.is_some_and(|x| x.app_limited) { "*" } else { " " },
        s.bw.effective_kbps.map_or("-".into(), |e| e.to_string()),
        s.enc_kbps,
        sess.map_or(0.0, |x| x.media_kbps),
        sess.map_or(0.0, |x| x.padding_kbps),
        sess.map_or(0.0, |x| x.wire_kbps),
        s.bw.reason,
        s.dropped,
    )
}

#[cfg(feature = "sw-encoder")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn auto_settles_under_a_throttled_link_and_climbs_back() {
    let limits = Limits {
        cap_kbps: 8000,
        fps_limit: 0,
        auto: true,
    };
    let (rtc, video) = bw_engine(
        Box::new(NoiseSource::new(320, 240, 30)),
        limits,
        1000,
        false,
        Duration::from_secs(10),
    );
    let client = Client::login(&rtc).await;
    let v = Viewer::connect(&client).await;
    v.wait_frames(1, Duration::from_secs(20)).await;
    let t0 = Instant::now();
    let step = Duration::from_millis(500);

    // Throttled to 1 Mbit/s for 20 s: what the encoder makes (its own 1 s
    // window) must settle below 1 Mbit/s. Settled = from then on, every 3 s
    // average of the readings stays under 1000 kbps.
    const PHASE: f64 = 20.0;
    let mut log = Vec::new();
    let mut enc: Vec<(f64, f32)> = Vec::new();
    while t0.elapsed().as_secs_f64() < PHASE {
        let s = sample(&rtc, &video, t0).await;
        log.push(format!("{} overshoot={:.2}", line(&s), s.bw.overshoot));
        enc.push((s.t, s.enc_kbps));
        tokio::time::sleep(step).await;
    }
    let win = 6; // 3 s of 500 ms readings
    let avgs: Vec<(f64, f32)> = enc
        .windows(win)
        .map(|w| (w[0].0, w.iter().map(|x| x.1).sum::<f32>() / win as f32))
        .collect();
    let settled = (0..avgs.len())
        .find(|&i| avgs[i..].iter().all(|a| a.1 < 1000.0))
        .map(|i| avgs[i].0);
    let last = avgs.last().map_or(0.0, |a| a.1);
    let snap = rtc.snapshot().await.unwrap();
    println!("THROTTLED 1000 kbps:\n{}", log.join("\n"));
    println!(
        "THROTTLED: encoder output under 1 Mbit/s from {settled:?} s on; last 3 s {last:.0} kbps; \
         setting {:?}; overshoot {:.2}; estimate source {:?}; throttle dropped {}",
        snap.bandwidth.effective_kbps,
        snap.bandwidth.overshoot,
        snap.sessions[0].estimate_source,
        snap.throttle_dropped
    );
    assert_eq!(snap.sessions[0].estimate_source, Some("twcc"));
    let settled = settled.expect("encoder output never settled below 1 Mbit/s");
    assert!(settled <= 15.0, "settled after {settled} s");

    // Throttle removed: it climbs back toward the cap.
    assert!(rtc.set_throttle(0));
    let t1 = Instant::now();
    let mut log = Vec::new();
    let mut best = 0u32;
    let mut above: Option<f64> = None;
    while t1.elapsed() < Duration::from_secs(40) {
        let s = sample(&rtc, &video, t1).await;
        log.push(line(&s));
        let e = s.bw.effective_kbps.unwrap_or(0);
        best = best.max(e);
        if e >= 3000 && above.is_none() {
            above = Some(s.t);
        }
        if e >= limits.cap_kbps {
            break;
        }
        tokio::time::sleep(step).await;
    }
    println!("UNTHROTTLED:\n{}", log.join("\n"));
    println!("UNTHROTTLED: above 3 Mbit/s after {above:?} s, highest setting {best} kbps");
    assert!(above.is_some(), "did not climb back: best {best} kbps");
    drop(v);
}

#[cfg(feature = "sw-encoder")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn auto_off_keeps_the_cap_whatever_the_estimate() {
    let limits = Limits {
        cap_kbps: 2000,
        fps_limit: 0,
        auto: false,
    };
    let (rtc, video) = bw_engine(
        Box::new(NoiseSource::new(320, 240, 30)),
        limits,
        500,
        false,
        Duration::from_secs(10),
    );
    let client = Client::login(&rtc).await;
    let v = Viewer::connect(&client).await;
    v.wait_frames(1, Duration::from_secs(20)).await;
    let t0 = Instant::now();
    let mut log = Vec::new();
    let mut lowest_est = f64::MAX;
    while t0.elapsed() < Duration::from_secs(12) {
        let s = sample(&rtc, &video, t0).await;
        log.push(line(&s));
        assert_eq!(s.bw.effective_kbps, Some(2000), "{}", line(&s));
        assert_eq!(s.bw.reason, Some(super::rate::Reason::Cap));
        if let Some(e) = s.bw.estimate_kbps {
            lowest_est = lowest_est.min(e);
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    println!("AUTO OFF, 500 kbps link:\n{}", log.join("\n"));
    let bw = rtc.snapshot().await.unwrap().bandwidth;
    assert_eq!(bw.auto_changes, 0);
    // The estimate is still measured and shown.
    assert!(lowest_est < 1500.0, "estimate {lowest_est}");
    // Turning Auto on follows it at once.
    assert!(rtc.set_limits(Limits {
        auto: true,
        ..limits
    }));
    tokio::time::sleep(Duration::from_millis(300)).await;
    let bw = rtc.snapshot().await.unwrap().bandwidth;
    println!("AUTO ON: {bw:?}");
    assert!(bw.effective_kbps.unwrap() < 2000, "{bw:?}");
    drop(v);
}

#[cfg(feature = "sw-encoder")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn still_picture_sends_little_media_and_stays_connected() {
    use crate::video::TestPatternSource;
    let limits = Limits {
        cap_kbps: 2000,
        fps_limit: 0,
        auto: true,
    };
    // A short idle timeout: the viewer must keep sending although almost no
    // media arrives.
    let (rtc, video) = bw_engine(
        Box::new(TestPatternSource::still(320, 240, 30).unwrap()),
        limits,
        0,
        true,
        Duration::from_secs(3),
    );
    let client = Client::login(&rtc).await;
    let v = Viewer::connect(&client).await;
    v.wait_frames(1, Duration::from_secs(20)).await;
    tokio::time::sleep(Duration::from_secs(2)).await;
    let first_est = rtc.snapshot().await.unwrap().bandwidth.estimate_kbps;
    let t0 = Instant::now();
    let frames0 = v.frames().len();
    let mut log = Vec::new();
    let (mut media, mut pad, mut wire) = (Vec::new(), Vec::new(), Vec::new());
    while t0.elapsed() < Duration::from_secs(15) {
        tokio::time::sleep(Duration::from_secs(1)).await;
        let s = sample(&rtc, &video, t0).await;
        log.push(line(&s));
        let sess = s.session.expect("session ended while idle");
        media.push(sess.media_kbps);
        pad.push(sess.padding_kbps);
        wire.push(sess.wire_kbps);
    }
    let avg = |v: &[f64]| v.iter().sum::<f64>() / v.len() as f64;
    let frames = v.frames().len() - frames0;
    let snap = rtc.snapshot().await.unwrap();
    let st = video.stats();
    println!("STILL:\n{}", log.join("\n"));
    println!(
        "STILL: media {:.1} kbps, padding {:.1} kbps, all traffic {:.1} kbps over 15 s; \
         {frames} frames received; same_skipped {}; estimate {first_est:?} -> {:?}",
        avg(&media),
        avg(&pad),
        avg(&wire),
        st.same_skipped,
        snap.bandwidth.estimate_kbps
    );
    assert!(avg(&media) < 100.0, "media {:.1} kbps", avg(&media));
    // No estimator minimum by default (webrtc.bwe_min_kbps = 0): str0m's
    // own padding only.
    assert!(avg(&wire) < 250.0, "all traffic {:.1} kbps", avg(&wire));
    assert!((10..=25).contains(&frames), "{frames} frames in 15 s");
    assert!(st.same_skipped > 300, "{st:?}");
    assert_eq!(
        snap.sessions.len(),
        1,
        "session survived 15 s idle with a 3 s timeout"
    );
    drop(v);
}

#[test]
fn estimator_minimum_is_off_by_default_and_never_above_the_cap() {
    use super::engine::bwe_rates;
    use str0m::bwe::Bitrate;
    assert_eq!(super::WebRtcConfig::default().bwe_min_kbps, 0);
    assert_eq!(bwe_rates(4000, 0), (Bitrate::ZERO, Bitrate::kbps(4000)));
    assert_eq!(
        bwe_rates(4000, 300),
        (Bitrate::kbps(300), Bitrate::kbps(4000))
    );
    assert_eq!(
        bwe_rates(200, 300),
        (Bitrate::kbps(200), Bitrate::kbps(200))
    );
}

#[cfg(feature = "sw-encoder")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn preset_change_moves_the_measured_rate_within_2_s() {
    let (rtc, video) = bw_engine(
        Box::new(NoiseSource::new(320, 240, 30)),
        Limits {
            cap_kbps: 8000,
            fps_limit: 0,
            auto: false,
        },
        0,
        false,
        Duration::from_secs(10),
    );
    let state = crate::web::AppState {
        video: Some(video.clone()),
        webrtc: Some(rtc.clone()),
        settings: Arc::new(Mutex::new(crate::web::video::VideoSettings {
            bitrate_kbps: 8000,
            fps_limit: 60,
            gop: 0,
            auto: false,
        })),
        config_path: None,
        presets: Arc::new(crate::config::Preset::defaults()),
        ..Default::default()
    };
    let c = Client::login_with(&state).await;
    let v = Viewer::connect(&c).await;
    v.wait_frames(1, Duration::from_secs(20)).await;
    tokio::time::sleep(Duration::from_secs(3)).await;
    let high = video.stats().bitrate_kbps;
    let (st, _) = c
        .json("PUT", "/api/video/settings", json!({ "preset": "Minimal" }))
        .await;
    assert_eq!(st, StatusCode::OK);
    let t = Instant::now();
    let mut low_at = None;
    while t.elapsed() < Duration::from_secs(4) {
        let k = video.stats().bitrate_kbps;
        if k < 600.0 {
            low_at = Some((t.elapsed().as_secs_f64(), k));
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    println!("PRESET LAN -> Minimal: encoder {high:.0} kbps before, under 600 after {low_at:?}");
    assert!(high > 1500.0, "LAN preset made only {high} kbps");
    let (secs, _) = low_at.expect("measured kbps did not drop");
    assert!(secs <= 2.0, "took {secs} s");
    drop(v);
}

/// Raise the viewer's path delay to `by` over `over` in 10 ms steps, then
/// drop it back to 0: to TWCC this looks like a queue building up and
/// draining, the way a Wi-Fi link's delay jumps around.
async fn delay_spike(delay: &AtomicU64, by: Duration, over: Duration) {
    let steps = (over.as_millis() / 10).max(1) as u64;
    let each = by.as_micros() as u64 / steps;
    for i in 1..=steps {
        delay.store(each * i, Ordering::SeqCst);
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    delay.store(0, Ordering::SeqCst);
}

/// For frames received since `since`: how much later than the best frame
/// each one arrived relative to its capture time (RTP time), ms. The best
/// frame's own delay is unknown; the spread is what queueing adds.
fn extra_delay_ms(v: &Viewer, since: Instant) -> Vec<f64> {
    let got: Vec<Got> = v.frames().into_iter().filter(|g| g.at >= since).collect();
    let Some(first) = got.first() else {
        return Vec::new();
    };
    let d: Vec<f64> = got
        .iter()
        .map(|g| {
            let arrived = g.at.duration_since(first.at).as_secs_f64();
            let captured = (g.time as f64 - first.time as f64) / 90_000.0;
            (arrived - captured) * 1000.0
        })
        .collect();
    let best = d.iter().copied().fold(f64::MAX, f64::min);
    d.iter().map(|x| x - best).collect()
}

/// The device case: a still screen (almost nothing but str0m's padding
/// is sent), delay jitter on the path makes str0m's estimator see overuse and
/// drop to 0.85 x the acknowledged rate, i.e. about 40 kbit/s. Then the picture
/// moves. Auto must not have cut the encoder to the floor on those samples,
/// and the first moving frames must not wait in the pacer.
#[cfg(feature = "sw-encoder")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn idle_then_motion_is_not_held_back_by_an_app_limited_estimate() {
    let limits = Limits {
        cap_kbps: 4000,
        fps_limit: 0,
        auto: true,
    };
    let moving = Arc::new(AtomicBool::new(true));
    let (rtc, video) = bw_engine(
        Box::new(NoiseSource::switched(320, 240, 30, moving.clone())),
        limits,
        0,
        true,
        Duration::from_secs(10),
    );
    let client = Client::login(&rtc).await;
    let v = Viewer::connect(&client).await;
    v.wait_frames(1, Duration::from_secs(20)).await;
    let t0 = Instant::now();
    let mut log = Vec::new();
    // 1. Moving for 5 s: the estimate grows under real load.
    while t0.elapsed() < Duration::from_secs(5) {
        log.push(line(&sample(&rtc, &video, t0).await));
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    // 2. Still for 16 s, with a delay spike every 2 s.
    moving.store(false, Ordering::SeqCst);
    let skew = v.delay_us.clone();
    let spikes = tokio::spawn(async move {
        for _ in 0..8 {
            delay_spike(
                &skew,
                Duration::from_millis(150),
                Duration::from_millis(500),
            )
            .await;
            tokio::time::sleep(Duration::from_millis(1500)).await;
        }
    });
    let still_from = t0.elapsed().as_secs_f64();
    let (mut low_est, mut low_eff, mut low_fps) = (f64::MAX, u32::MAX, u32::MAX);
    let mut floor_seen = false;
    while !spikes.is_finished() {
        let s = sample(&rtc, &video, t0).await;
        log.push(format!("{} (still)", line(&s)));
        if let Some(e) = s.bw.estimate_kbps {
            low_est = low_est.min(e);
        }
        if let Some(raw) = s.session.as_ref().and_then(|x| x.estimate_kbps) {
            low_est = low_est.min(raw);
        }
        low_eff = low_eff.min(s.bw.effective_kbps.unwrap_or(u32::MAX));
        let fps = s.bw.effective_fps_limit.unwrap_or(0);
        if fps > 0 {
            low_fps = low_fps.min(fps);
        }
        floor_seen |= s.bw.reason == Some(super::rate::Reason::Floor);
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    let before = rtc.snapshot().await.unwrap().sessions[0].clone();
    // 3. Moving again for 6 s.
    moving.store(true, Ordering::SeqCst);
    let motion = Instant::now();
    let mut worst_wait = 0.0f64;
    while motion.elapsed() < Duration::from_secs(6) {
        let s = sample(&rtc, &video, t0).await;
        log.push(format!(
            "{} wait={:.0} (moving)",
            line(&s),
            s.session.as_ref().map_or(0.0, |x| x.send_wait_ms)
        ));
        worst_wait = worst_wait.max(s.session.as_ref().map_or(0.0, |x| x.send_wait_ms));
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    let after = rtc.snapshot().await.unwrap().sessions[0].clone();
    let extra = extra_delay_ms(&v, motion);
    let worst_extra = extra.iter().copied().fold(0.0, f64::max);
    let stalls = after.egress_stalls - before.egress_stalls;
    let skipped = after.frames_skipped - before.frames_skipped;
    println!("IDLE THEN MOTION:\n{}", log.join("\n"));
    println!(
        "IDLE THEN MOTION: still from {still_from:.1} s: lowest estimate {low_est:.0} kbps, lowest encoder setting \
         {low_eff} kbps, lowest fps limit {low_fps}, floor {floor_seen}; moving: {} frames, stalls {stalls}, \
         skipped {skipped}, worst send wait {worst_wait:.0} ms, worst extra delay {worst_extra:.0} ms",
        extra.len()
    );
    assert!(!floor_seen, "Auto cut the frame rate on an idle estimate");
    assert!(low_eff >= 300, "encoder set to {low_eff} kbps while idle");
    assert_eq!(
        stalls, 0,
        "send side fell behind {stalls} times after motion resumed"
    );
    assert!(
        worst_wait < 150.0,
        "frames waited {worst_wait:.0} ms in the pacer"
    );
    assert!(
        worst_extra < 250.0,
        "frames arrived up to {worst_extra:.0} ms late"
    );
    assert!(
        extra.len() > 100,
        "only {} frames in 6 s of motion",
        extra.len()
    );
    assert!(after.bwe_resets >= 1, "estimator never reset: {after:?}");
    drop(v);
}

/// A link that really is slow (800 kbit/s bottleneck with a 300 ms
/// drop-tail buffer) must still be followed, before and after a still phase:
/// a sender that fills the link is not application-limited.
#[cfg(feature = "sw-encoder")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn constrained_link_is_still_followed_around_a_still_phase() {
    let limits = Limits {
        cap_kbps: 4000,
        fps_limit: 0,
        auto: true,
    };
    let moving = Arc::new(AtomicBool::new(true));
    let (rtc, video) = bw_engine(
        Box::new(NoiseSource::switched(160, 120, 30, moving.clone())),
        limits,
        800,
        true,
        Duration::from_secs(10),
    );
    let client = Client::login(&rtc).await;
    let v = Viewer::connect(&client).await;
    v.wait_frames(1, Duration::from_secs(20)).await;
    let t0 = Instant::now();
    let mut log = Vec::new();
    // (phase, moving, seconds): the last 5 s of each moving phase are judged.
    let phases = [
        ("first", true, 15u64),
        ("still", false, 8),
        ("again", true, 12),
    ];
    let mut judged = Vec::new();
    for (name, mv, secs) in phases {
        moving.store(mv, Ordering::SeqCst);
        let start = Instant::now();
        let mut enc = Vec::new();
        let mut usable = Vec::new();
        while start.elapsed() < Duration::from_secs(secs) {
            let s = sample(&rtc, &video, t0).await;
            log.push(format!("{} ({name})", line(&s)));
            if start.elapsed() >= Duration::from_secs(secs - 5) {
                enc.push(f64::from(s.enc_kbps));
                usable.push(s.bw.estimate_kbps.unwrap_or(0.0));
            }
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
        if mv {
            let late = Instant::now() - Duration::from_secs(5);
            let extra = extra_delay_ms(&v, late);
            let avg = |x: &[f64]| x.iter().sum::<f64>() / x.len().max(1) as f64;
            let worst_extra = extra.iter().copied().fold(0.0, f64::max);
            judged.push((name, avg(&enc), avg(&usable), worst_extra, extra.len()));
        }
    }
    let snap = rtc.snapshot().await.unwrap();
    println!("CONSTRAINED 800 kbps:\n{}", log.join("\n"));
    for j in &judged {
        println!(
            "CONSTRAINED {}: last 5 s encoder {:.0} kbps, usable {:.0} kbps, worst extra delay {:.0} ms over {} frames",
            j.0, j.1, j.2, j.3, j.4
        );
    }
    println!(
        "CONSTRAINED: resets {}, stalls {}, throttle dropped {}",
        snap.sessions[0].bwe_resets, snap.sessions[0].egress_stalls, snap.throttle_dropped
    );
    for (name, enc, usable, extra, n) in judged {
        assert!(
            (250.0..800.0).contains(&enc),
            "{name}: encoder {enc:.0} kbps"
        );
        assert!(usable < 1200.0, "{name}: usable {usable:.0} kbps");
        assert!(extra < 400.0, "{name}: frames up to {extra:.0} ms late");
        assert!(n > 50, "{name}: {n} frames in 5 s");
    }
    drop(v);
}

/// A still picture (only keep-alive frames once a second) and a viewer
/// engine with the first-frame keyframe repeat on.
#[cfg(feature = "sw-encoder")]
async fn still_engine(repeats: u32) -> (WebRtc, Client) {
    use crate::video::{PipelineConfig, TestPatternSource, Vp8Encoder};
    let pipeline = Pipeline::new(
        Box::new(TestPatternSource::still(320, 240, 30).unwrap()),
        Box::new(Vp8Encoder::new(500, 30, 0).unwrap()),
        PipelineConfig {
            bitrate_kbps: 500,
            gop: 0,
            drop_same_frames: true,
            ..Default::default()
        },
    );
    let cfg = EngineConfig {
        first_frame_keyframes: repeats,
        ..EngineConfig::test(Duration::from_secs(10))
    };
    let rtc = WebRtc::start_with(cfg, Vec::new(), pipeline).unwrap();
    let client = Client::login(&rtc).await;
    (rtc, client)
}

#[cfg(feature = "sw-encoder")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn keyframes_repeat_until_the_page_reports_a_picture() {
    let (rtc, client) = still_engine(5).await;
    let v = Viewer::connect(&client).await;
    v.wait_frames(1, Duration::from_secs(10)).await;
    // The page never says "playing": 1 + 5 keyframes, one a second, then no more.
    tokio::time::sleep(Duration::from_millis(7500)).await;
    let keys: Vec<Instant> = v.frames().iter().filter(|g| g.key).map(|g| g.at).collect();
    let gaps: Vec<u128> = keys.windows(2).map(|w| (w[1] - w[0]).as_millis()).collect();
    let s = rtc.snapshot().await.unwrap().sessions[0].clone();
    println!(
        "STILL, NO PLAYING: {} keyframes, gaps {gaps:?} ms; {s:?}",
        keys.len()
    );
    assert_eq!(keys.len(), 6, "gaps {gaps:?}");
    assert!(
        gaps.iter().all(|g| (850..1500).contains(g)),
        "gaps {gaps:?}"
    );
    assert_eq!(
        (s.keyframe_repeats, s.keyframes_sent, s.playing),
        (5, 6, false)
    );
    assert_eq!(s.first_picture_ms, None);
    assert_eq!(s.frames_sent as usize, v.frames().len());
}

#[cfg(feature = "sw-encoder")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn playing_stops_the_repeat_and_the_page_can_ask_for_a_keyframe() {
    let (rtc, client) = still_engine(5).await;
    let v = Viewer::connect(&client).await;
    v.wait_frames(1, Duration::from_secs(10)).await;
    let uri = format!("/api/webrtc/session/{}/playing", v.id);
    let (status, _, _) = client.send("POST", &uri, String::new()).await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    tokio::time::sleep(Duration::from_millis(3000)).await;
    let s = rtc.snapshot().await.unwrap().sessions[0].clone();
    assert!(s.playing && s.first_picture_ms.is_some(), "{s:?}");
    assert_eq!((s.keyframe_repeats, s.keyframes_sent), (0, 1), "{s:?}");
    // The page sees no picture any more and asks: one keyframe.
    let uri = format!("/api/webrtc/session/{}/keyframe", v.id);
    let (status, _, _) = client.send("POST", &uri, String::new()).await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    tokio::time::sleep(Duration::from_millis(1500)).await;
    let s = rtc.snapshot().await.unwrap().sessions[0].clone();
    assert_eq!(
        (s.page_keyframe_requests, s.keyframes_sent),
        (1, 2),
        "{s:?}"
    );
    assert_eq!(v.frames().iter().filter(|g| g.key).count(), 2);
    // Unknown session: 404; no login: 401.
    let (status, _, _) = client
        .send("POST", "/api/webrtc/session/nope/playing", String::new())
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let anon = Client {
        app: client.app.clone(),
        cookie: String::new(),
    };
    let (status, _, _) = anon.send("POST", &uri, String::new()).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
}

#[cfg(feature = "sw-encoder")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pli_soon_after_a_lost_first_keyframe_is_served_on_a_still_picture() {
    // No repeat: only the viewer's PLI and the server's handling of it.
    let (rtc, client) = still_engine(0).await;
    let v = Viewer::connect(&client).await;
    let t = Instant::now();
    while !rtc
        .snapshot()
        .await
        .unwrap()
        .sessions
        .first()
        .is_some_and(|s| s.connected)
    {
        assert!(t.elapsed() < Duration::from_secs(10));
        tokio::time::sleep(Duration::from_millis(2)).await;
    }
    // The first keyframe and everything for 300 ms are lost. A browser asks
    // with a PLI after about 250 ms, inside the 500 ms merge window of the
    // ask made for the new session: that request must not be dropped.
    v.drop_rtp.store(u64::MAX, Ordering::SeqCst);
    tokio::time::sleep(Duration::from_millis(250)).await;
    let pli_at = Instant::now();
    v.pli.store(true, Ordering::SeqCst);
    tokio::time::sleep(Duration::from_millis(50)).await;
    v.drop_rtp.store(0, Ordering::SeqCst);
    let t = Instant::now();
    while !v
        .frames()
        .iter()
        .any(|g| g.key && g.at > pli_at + Duration::from_millis(60))
    {
        assert!(
            t.elapsed() < Duration::from_secs(3),
            "no keyframe after the PLI: {:?}",
            rtc.snapshot().await.unwrap()
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let s = rtc.snapshot().await.unwrap();
    let key = v
        .frames()
        .into_iter()
        .find(|g| g.key && g.at > pli_at)
        .unwrap();
    println!(
        "LOST FIRST KEYFRAME: new keyframe {} ms after the PLI; asks {}, merged {}, deferred {}; {:?}",
        (key.at - pli_at).as_millis(),
        s.keyframes_asked,
        s.keyframe_requests_merged,
        s.keyframe_requests_deferred,
        s.sessions[0]
    );
    let sess = &s.sessions[0];
    assert!(sess.keyframes_sent >= 2, "{sess:?}");
    assert!(sess.keyframe_requests >= 1, "{sess:?}");
    assert!((key.at - pli_at) < Duration::from_millis(900));
}

#[cfg(feature = "sw-encoder")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn losses_are_counted_as_nacks_and_retransmissions() {
    let (rtc, client, _video) = start(Duration::from_secs(10)).await;
    let v = Viewer::connect(&client).await;
    v.wait_frames(20, Duration::from_secs(15)).await;
    v.drop_rtp.store(5, Ordering::SeqCst);
    let t = Instant::now();
    loop {
        let s = rtc.snapshot().await.unwrap().sessions[0].clone();
        if s.nacks > 0 && s.rtx_packets > 0 {
            println!(
                "LOSSES: nacks {}, rtx {}, frames {} ({} key)",
                s.nacks, s.rtx_packets, s.frames_sent, s.keyframes_sent
            );
            break;
        }
        assert!(t.elapsed() < Duration::from_secs(5), "{s:?}");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

#[cfg(feature = "sw-encoder")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn settings_apply_without_a_write_on_a_read_only_disk() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = dir.path().join("config.toml");
    // A name so long that the temporary file beside it cannot be made: the write fails.
    let bad = dir.path().join("x".repeat(253));
    let pipeline = test_pipeline(320, 240, 500);
    let video = pipeline.handle();
    let rtc = WebRtc::start_with(
        EngineConfig::test(Duration::from_secs(10)),
        Vec::new(),
        pipeline,
    )
    .unwrap();
    let ro = Arc::new(AtomicBool::new(true));
    let ro2 = ro.clone();
    let state = crate::web::AppState {
        video: Some(video),
        webrtc: Some(rtc),
        settings: Arc::new(Mutex::new(crate::web::video::VideoSettings {
            bitrate_kbps: 500,
            fps_limit: 0,
            gop: 60,
            auto: false,
        })),
        config_path: Some(cfg.clone()),
        read_only: Some(Arc::new(move |_| ro2.load(Ordering::Relaxed))),
        presets: Arc::new(crate::config::Preset::defaults()),
        ..Default::default()
    };
    let c = Client::login_with(&state).await;
    let (st, s) = c
        .json("PUT", "/api/video/settings", json!({ "preset": "Mobile" }))
        .await;
    assert_eq!(st, StatusCode::OK, "{s}");
    assert_eq!(s["bitrate_kbps"], json!(1000));
    let (st, e) = c.json("POST", "/api/settings/save", json!(null)).await;
    assert_eq!(st, StatusCode::CONFLICT, "{e}");
    assert!(!cfg.exists(), "nothing may be written on a read-only disk");
    let (_, g) = c.json("GET", "/api/video/settings", json!(null)).await;
    assert_eq!(
        (&g["bitrate_kbps"], &g["fps_limit"]),
        (&json!(1000), &json!(15))
    );
    assert!(
        !state.save_warned.load(Ordering::Relaxed),
        "no warning when read-only"
    );

    // After a remount read-write Save writes it.
    ro.store(false, Ordering::Relaxed);
    let (_, s) = c
        .json("PUT", "/api/video/settings", json!({ "bitrate_kbps": 700 }))
        .await;
    assert_eq!(s["bitrate_kbps"], json!(700));
    assert!(!cfg.exists(), "a change alone writes nothing");
    let (st, r) = c.json("POST", "/api/settings/save", json!(null)).await;
    assert_eq!(st, StatusCode::OK, "{r}");
    assert!(std::fs::read_to_string(&cfg)
        .unwrap()
        .contains("bitrate_kbps = 700"));

    // An unexpected write failure leaves the change in force, and Save says why.
    let state2 = crate::web::AppState {
        config_path: Some(bad),
        read_only: Some(Arc::new(|_| false)),
        ..state.clone()
    };
    let c2 = Client::login_with(&state2).await;
    let (st, s) = c2
        .json("PUT", "/api/video/settings", json!({ "bitrate_kbps": 800 }))
        .await;
    assert_eq!(st, StatusCode::OK, "{s}");
    assert_eq!(s["bitrate_kbps"], json!(800));
    let (st, e) = c2.json("POST", "/api/settings/save", json!(null)).await;
    assert_eq!(st, StatusCode::INTERNAL_SERVER_ERROR, "{e}");
    assert!(
        e["error"]
            .as_str()
            .is_some_and(|r| r.starts_with("could not be saved: ")),
        "{e}"
    );
    assert!(state2.save_warned.load(Ordering::Relaxed));
}

/// An engine on the test pattern with the generated test tone as sound.
#[cfg(feature = "sw-encoder")]
async fn start_with_sound() -> (WebRtc, Client, crate::audio::Audio) {
    use crate::video::{PipelineConfig, TestPatternSource, Vp8Encoder};
    let pipeline = Pipeline::new(
        Box::new(TestPatternSource::new(320, 240, 30).unwrap()),
        Box::new(Vp8Encoder::new(500, 30, 30).unwrap()),
        PipelineConfig {
            bitrate_kbps: 500,
            gop: 30,
            ..Default::default()
        },
    );
    let audio = crate::audio::Audio::from_config(
        &crate::audio::AudioConfig {
            device: "test".into(),
            ..Default::default()
        },
        "auto",
    )
    .unwrap();
    let mut cfg = EngineConfig::test(Duration::from_secs(10));
    cfg.audio = Some(audio.clone());
    let rtc = WebRtc::start_with(cfg, Vec::new(), pipeline).unwrap();
    let state = crate::web::AppState {
        webrtc: Some(rtc.clone()),
        audio: Some(audio.clone()),
        ..Default::default()
    };
    let client = Client::login_with(&state).await;
    (rtc, client, audio)
}

async fn wait_until(what: &str, timeout: Duration, mut f: impl FnMut() -> bool) {
    let t = Instant::now();
    while !f() {
        assert!(t.elapsed() < timeout, "{what}: not after {timeout:?}");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

#[cfg(feature = "sw-encoder")]
#[tokio::test(flavor = "multi_thread")]
async fn sound_flows_only_while_the_page_has_it_on() {
    let (rtc, client, audio) = start_with_sound().await;
    let (v, vmid, amid, sdp) = Viewer::connect_media(&client, true, true, "page-1").await;
    // Opus stereo, and both sections in one stream (lip sync in the browser).
    assert!(sdp.contains("opus/48000/2"), "{sdp}");
    assert!(sdp.contains("stereo=1"), "{sdp}");
    let msids: Vec<&str> = sdp
        .lines()
        .filter_map(|l| l.strip_prefix("a=msid:"))
        .collect();
    assert_eq!(msids.len(), 2, "{sdp}");
    assert!(msids.iter().all(|m| m.starts_with("unkvm ")), "{msids:?}");
    // Video plays; no sound and no capture until the page turns it on.
    wait_until("video", Duration::from_secs(10), || v.of(vmid).len() >= 10).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(v.of(amid).is_empty());
    assert_eq!(audio.status().listeners, 0);
    let (st, _) = client
        .json("GET", "/api/audio", serde_json::Value::Null)
        .await;
    assert_eq!(st, StatusCode::OK);
    let uri = format!("/api/webrtc/session/{}/audio", v.id);
    let (st, _) = client.json("POST", &uri, json!({ "on": true })).await;
    assert_eq!(st, StatusCode::NO_CONTENT);
    wait_until("audio", Duration::from_secs(5), || v.of(amid).len() >= 25).await;
    let got = v.of(amid);
    // 20 ms frames: +960 per packet at 48 kHz, nothing lost on loopback.
    for w in got.windows(2) {
        assert_eq!(w[1].time - w[0].time, 960, "RTP time steps");
    }
    assert!(got.iter().all(|g| !g.data.is_empty() && g.data.len() < 400));
    let s = rtc.session(&v.id).await.unwrap();
    assert!(s.audio && s.audio_on && s.video, "{s:?}");
    assert!(s.audio_packets_sent >= 25);
    let (_, j) = client
        .json("GET", "/api/audio", serde_json::Value::Null)
        .await;
    assert_eq!(j["state"], "running", "{j}");
    assert_eq!(j["listeners"], 1, "{j}");
    // The decoded tone is the test tone (-12 dBFS), not silence.
    let mut dec = crate::audio::opus::Decoder::new(2).unwrap();
    let mut pcm = Vec::new();
    for g in &got {
        dec.decode(&g.data, &mut pcm).unwrap();
    }
    let (peak, _, clipped) = crate::audio::levels(&pcm[9600..]);
    assert!(peak > -14.0 && peak < -10.0, "peak {peak} dBFS");
    assert_eq!(clipped, 0);
    // Off: packets stop and capture closes; video goes on.
    let (st, _) = client.json("POST", &uri, json!({ "on": false })).await;
    assert_eq!(st, StatusCode::NO_CONTENT);
    wait_until("capture stops", Duration::from_secs(3), || {
        audio.status().listeners == 0
    })
    .await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    let n = v.of(amid).len();
    let nv = v.of(vmid).len();
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(v.of(amid).len(), n, "no audio after off");
    assert!(v.of(vmid).len() > nv + 5, "video continues");
    // Unknown session.
    let (st, _) = client
        .json(
            "POST",
            "/api/webrtc/session/nope/audio",
            json!({ "on": true }),
        )
        .await;
    assert_eq!(st, StatusCode::NOT_FOUND);
}

#[cfg(feature = "sw-encoder")]
#[tokio::test(flavor = "multi_thread")]
async fn audio_only_session_leaves_the_video_pipeline_alone() {
    let (rtc, client, audio) = start_with_sound().await;
    let (v, vmid, amid, sdp) = Viewer::connect_media(&client, false, true, "page-1-audio").await;
    assert!(vmid.is_none());
    assert!(!sdp.contains("m=video"), "{sdp}");
    let uri = format!("/api/webrtc/session/{}/audio", v.id);
    client.json("POST", &uri, json!({ "on": true })).await;
    wait_until("audio", Duration::from_secs(5), || v.of(amid).len() >= 10).await;
    let snap = rtc.snapshot().await.unwrap();
    let s = &snap.sessions[0];
    assert!(!s.video && s.audio && s.connected, "{s:?}");
    assert_eq!(s.keyframe_repeats, 0);
    assert_eq!(
        snap.keyframes_asked, 0,
        "no keyframes for an audio-only session"
    );
    assert_eq!(snap.bandwidth.viewers, 0, "not a video viewer");
    // A video session of the same page (another client id) is separate.
    let (w, wvmid, _, _) = Viewer::connect_media(&client, true, false, "page-1").await;
    wait_until("video", Duration::from_secs(10), || w.of(wvmid).len() >= 5).await;
    assert_eq!(rtc.snapshot().await.unwrap().sessions.len(), 2);
    let n = v.of(amid).len();
    wait_until("audio goes on", Duration::from_secs(3), || {
        v.of(amid).len() > n + 10
    })
    .await;
    drop(v);
    assert!(rtc.close(&w.id).await);
    let _ = audio;
}

#[test]
fn offer_sections_and_stream_ids() {
    use super::engine::{check_offer, with_stream_id};
    let sec = |kind: &str, mid: &str, dir: &str| {
        format!("m={kind} 9 UDP/TLS/RTP/SAVPF 96\r\nc=IN IP4 0.0.0.0\r\na=mid:{mid}\r\na={dir}\r\n")
    };
    let head = "v=0\r\no=- 1 2 IN IP4 127.0.0.1\r\ns=-\r\nt=0 0\r\n";
    let o = check_offer(&format!(
        "{head}{}{}",
        sec("video", "0", "recvonly"),
        sec("audio", "1", "recvonly")
    ))
    .unwrap();
    assert_eq!(
        (o.video, o.audio),
        (Some(Mid::from("0")), Some(Mid::from("1")))
    );
    // The microphone later: sendrecv audio is accepted already.
    let o = check_offer(&format!("{head}{}", sec("audio", "a", "sendrecv"))).unwrap();
    assert_eq!((o.video, o.audio), (None, Some(Mid::from("a"))));
    let o = check_offer(&format!(
        "{head}{}{}",
        sec("video", "0", "recvonly"),
        sec("audio", "1", "inactive")
    ))
    .unwrap();
    assert_eq!(o.audio, None);
    assert!(check_offer(head).is_err());
    assert!(check_offer(&format!("{head}{}", sec("video", "0", "sendonly"))).is_err());
    assert!(check_offer(&format!("{head}{}", sec("application", "0", "sendrecv"))).is_err());
    assert!(check_offer(&format!(
        "{head}{}{}",
        sec("audio", "0", "recvonly"),
        sec("audio", "1", "recvonly")
    ))
    .is_err());
    let with = with_stream_id(&format!(
        "{head}{}{}",
        sec("video", "0", "recvonly"),
        sec("audio", "1", "recvonly")
    ));
    assert!(
        with.contains("a=mid:0\r\na=msid:unkvm unkvm-video\r\n"),
        "{with}"
    );
    assert!(
        with.contains("a=mid:1\r\na=msid:unkvm unkvm-audio\r\n"),
        "{with}"
    );
    // A section with its own msid gets ours.
    let own = format!("{head}m=audio 9 UDP/TLS/RTP/SAVPF 111\r\na=mid:1\r\na=msid:- t\r\n");
    assert_eq!(
        with_stream_id(&own),
        format!("{head}m=audio 9 UDP/TLS/RTP/SAVPF 111\r\na=mid:1\r\na=msid:unkvm unkvm-audio\r\n")
    );
}

/// What a [`mic_page`] may do, and what it did.
#[derive(Default)]
struct MicGate {
    /// Send (else the page is paused).
    send: bool,
    /// Packets sent.
    sent: u64,
    /// Ticks the page was paused, each after all it had written was handed to the socket.
    paused_ticks: u64,
}

fn gate(g: &Mutex<MicGate>) -> std::sync::MutexGuard<'_, MicGate> {
    g.lock().unwrap_or_else(|e| e.into_inner())
}

/// Pause a [`mic_page`]: the packets it sent, all of them on their way.
async fn pause_mic_page(g: &Mutex<MicGate>) -> u64 {
    let (sent, ticks) = {
        let mut g = gate(g);
        g.send = false;
        (g.sent, g.paused_ticks)
    };
    wait_until("the page pauses", Duration::from_secs(5), || {
        gate(g).paused_ticks > ticks
    })
    .await;
    sent
}

/// A page that sends its microphone: an audio-only, sendrecv session whose Opus packets (a
/// tone, 20 ms each, while the gate says `send`) go out in real time.
fn mic_page(
    mut rtc: str0m::Rtc,
    socket: UdpSocket,
    mid: Mid,
    g: Arc<Mutex<MicGate>>,
    stop: Arc<AtomicBool>,
) {
    use str0m::media::{Frequency, MediaTime};
    let local = socket.local_addr().unwrap();
    let mut enc = crate::audio::opus::Encoder::new(1, 32, 5).unwrap();
    let mut out = vec![0u8; 1500];
    let mut buf = vec![0u8; 2000];
    let mut connected = false;
    let mut next = Instant::now();
    let mut ts: u32 = 12_345;
    while !stop.load(Ordering::SeqCst) {
        let timeout = loop {
            match rtc.poll_output().unwrap() {
                Output::Timeout(t) => break t,
                Output::Transmit(t) => {
                    let _ = socket.send_to(&t.contents, t.destination);
                }
                Output::Event(Event::Connected) => connected = true,
                Output::Event(_) => {}
            }
        };
        let now = Instant::now();
        if connected && now >= next {
            next += Duration::from_millis(20);
            let mut g = gate(&g);
            if g.send {
                let pcm: Vec<i16> = (0..960u32)
                    .map(|k| {
                        let t = f64::from(ts.wrapping_add(k)) / 48_000.0;
                        (3277.0 * (2.0 * std::f64::consts::PI * 440.0 * t).sin()) as i16
                    })
                    .collect();
                let n = enc.encode(&pcm, &mut out).unwrap();
                let w = rtc.writer(mid).unwrap();
                let pt = w
                    .payload_params()
                    .find(|p| p.spec().codec == str0m::format::Codec::Opus)
                    .map(|p| p.pt())
                    .unwrap();
                let time = MediaTime::new(u64::from(ts), Frequency::FORTY_EIGHT_KHZ);
                w.write(pt, now, time, out[..n].to_vec()).unwrap();
                g.sent += 1;
                // The tone and RTP time go on where they stopped after a pause (no jump).
                ts = ts.wrapping_add(960);
            } else {
                g.paused_ticks += 1;
            }
            continue;
        }
        let wait = timeout
            .min(next)
            .saturating_duration_since(Instant::now())
            .clamp(Duration::from_millis(1), Duration::from_millis(20));
        socket.set_read_timeout(Some(wait)).unwrap();
        match socket.recv_from(&mut buf) {
            Ok((n, source)) => {
                let _ = rtc.handle_input(Input::Receive(
                    Instant::now(),
                    Receive {
                        proto: Protocol::Udp,
                        source,
                        destination: local,
                        contents: buf[..n].try_into().unwrap(),
                    },
                ));
            }
            Err(_) => {
                let _ = rtc.handle_input(Input::Timeout(Instant::now()));
            }
        }
    }
}

#[cfg(feature = "sw-encoder")]
#[tokio::test(flavor = "multi_thread")]
async fn page_microphone_reaches_the_player_only_while_on() {
    // The null card on simulated time: the host reads as the packets come, so a thread run
    // late under load is no xrun or underrun (`mic::sim`).
    let (player, clock) = crate::mic::sim::player();
    let mic = crate::mic::Mic::new(
        crate::mic::Route::Local(player),
        crate::link::Source::Local,
        "test",
    );
    let _host = {
        let mic = mic.clone();
        crate::mic::sim::Host::start(clock, move || mic.status().playout.map_or(0, |p| p.packets))
    };
    let mut cfg = EngineConfig::test(Duration::from_secs(10));
    cfg.mic = Some(mic.clone());
    let rtc = WebRtc::start_with(cfg, Vec::new(), test_pipeline(64, 64, 200)).unwrap();
    let state = crate::web::AppState {
        webrtc: Some(rtc.clone()),
        mic: Some(mic.clone()),
        ..Default::default()
    };
    let client = Client::login_with(&state).await;

    str0m::crypto::from_feature_flags().install_process_default();
    let mut page = RtcConfig::new().build(Instant::now());
    let socket = UdpSocket::bind("127.0.0.1:0").unwrap();
    page.add_local_candidate(Candidate::host(socket.local_addr().unwrap(), "udp").unwrap());
    let mut api = page.sdp_api();
    let mid = api.add_media(MediaKind::Audio, Direction::SendRecv, None, None, None);
    let (offer, pending) = api.apply().unwrap();
    let body = json!({ "type": "offer", "sdp": offer.to_sdp_string(), "client_id": "p-audio" });
    let (status, _, b) = client
        .send("POST", "/api/webrtc/offer", body.to_string())
        .await;
    assert_eq!(status, StatusCode::OK, "{b}");
    let v: serde_json::Value = serde_json::from_str(&b).unwrap();
    let sdp = v["sdp"].as_str().unwrap();
    assert!(sdp.contains("a=sendrecv"), "{sdp}");
    let id = v["session_id"].as_str().unwrap().to_owned();
    page.sdp_api()
        .accept_answer(pending, SdpAnswer::from_sdp_string(sdp).unwrap())
        .unwrap();
    let g = Arc::new(Mutex::new(MicGate {
        send: true,
        ..Default::default()
    }));
    let stop = Arc::new(AtomicBool::new(false));
    let t = {
        let (g, stop) = (g.clone(), stop.clone());
        std::thread::spawn(move || mic_page(page, socket, mid, g, stop))
    };
    // Sending, but the microphone is not on for the session: nothing is taken.
    wait_until("page sends", Duration::from_secs(5), || gate(&g).sent >= 20).await;
    assert_eq!(mic.status().packets, 0);
    let (st, j) = client
        .json("GET", "/api/mic", serde_json::Value::Null)
        .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(j["source"], "local", "{j}");
    assert_eq!(j["ready"], true, "{j}");
    // On: the session holds the microphone and its packets are played. The page pauses
    // around it, so exactly the packets sent while it was on count. The engine reads its ready
    // sockets before it takes commands, so the second of two snapshots is answered after every
    // packet that was on the socket when the first was asked for.
    let s0 = pause_mic_page(&g).await;
    for _ in 0..2 {
        rtc.snapshot().await.unwrap();
    }
    let uri = format!("/api/webrtc/session/{id}/mic");
    let (st, _) = client.json("POST", &uri, json!({ "on": true })).await;
    assert_eq!(st, StatusCode::NO_CONTENT);
    gate(&g).send = true;
    tokio::time::sleep(Duration::from_secs(2)).await;
    let s1 = pause_mic_page(&g).await;
    assert!(s1 - s0 >= 50, "{} sent in 2 s", s1 - s0);
    wait_until("the packets sent are taken", Duration::from_secs(5), || {
        mic.status().packets >= s1 - s0
    })
    .await;
    for _ in 0..2 {
        rtc.snapshot().await.unwrap();
    }
    let got = mic.status();
    assert_eq!(got.holder.as_deref(), Some(id.as_str()));
    assert_eq!(got.packets, s1 - s0, "taken of sent");
    let session = rtc.session(&id).await.unwrap();
    assert!(session.mic_on && session.mic_packets >= got.packets);
    // Sessions that cannot carry a microphone (video only; receive-only audio) are refused
    // and never take it from the holder.
    for (video, audio) in [(true, false), (false, true)] {
        let (other, ..) = Viewer::connect_media(&client, video, audio, "p-other").await;
        let (st, j) = client
            .json(
                "POST",
                &format!("/api/webrtc/session/{}/mic", other.id),
                json!({ "on": true }),
            )
            .await;
        assert_eq!(st, StatusCode::CONFLICT, "{j}");
        assert!(
            j["error"].as_str().unwrap().contains("audio section"),
            "{j}"
        );
        assert_eq!(mic.status().holder.as_deref(), Some(id.as_str()));
        assert!(!rtc.session(&other.id).await.unwrap().mic_on);
        // Off is always fine.
        let (st, _) = client
            .json(
                "POST",
                &format!("/api/webrtc/session/{}/mic", other.id),
                json!({ "on": false }),
            )
            .await;
        assert_eq!(st, StatusCode::NO_CONTENT);
        assert_eq!(mic.status().holder.as_deref(), Some(id.as_str()));
    }
    // Off: released; the player plays out and closes the device.
    client.json("POST", &uri, json!({ "on": false })).await;
    tokio::time::sleep(crate::mic::player::IDLE + Duration::from_millis(500)).await;
    let s = mic.status();
    assert_eq!(s.holder, None);
    let p = s.playout.unwrap();
    println!("{p:?}");
    assert_eq!(p.state, "idle");
    assert_eq!(p.packets, s.packets);
    assert_eq!((p.late, p.concealed, p.underruns, p.xruns), (0, 0, 0, 0));
    let p50 = p.latency_ms_p50.unwrap();
    assert!((35.0..=65.0).contains(&p50), "median latency {p50} ms");
    assert!(p.latency_ms_max.unwrap() <= 80.0, "{p:?}");
    let peak = p.peak_dbfs.unwrap();
    assert!((-23.0..=-17.0).contains(&peak), "peak {peak} dBFS");
    stop.store(true, Ordering::SeqCst);
    t.join().unwrap();
}

/// A stand-in for the hardware encoder: Annex-B H.264 with SPS, PPS and IDR on keyframes.
struct FakeH264 {
    key: bool,
}

impl crate::video::Encoder for FakeH264 {
    fn encode(
        &mut self,
        f: &crate::video::RawFrame,
    ) -> anyhow::Result<Option<crate::video::EncodedFrame>> {
        let key = std::mem::take(&mut self.key);
        let data: &'static [u8] = if key {
            &[
                0, 0, 0, 1, 0x67, 0x42, 0xc0, 0x1f, 0xda, 0x01, 0x40, 0x16, 0xec, 0x04, 0x40, 0, 0,
                3, 0, 0x40, 0, 0, 0x0f, 0x23, 0xc6, 0x0c, 0x92, 0, 0, 0, 1, 0x68, 0xce, 0x0f, 0xc8,
                0, 0, 0, 1, 0x65, 0x88, 0x84, 0x00, 0x33, 0xff,
            ]
        } else {
            &[0, 0, 0, 1, 0x41, 0x9a, 0x02, 0x04, 0x11]
        };
        Ok(Some(crate::video::EncodedFrame {
            codec: crate::video::Codec::H264,
            key,
            width: f.width,
            height: f.height,
            captured_us: f.captured_us,
            sequence: 0,
            data: bytes::Bytes::from_static(data),
        }))
    }
    fn set_bitrate_kbps(&mut self, _: u32) {}
    fn set_gop(&mut self, _: u32) {}
    fn force_keyframe(&mut self) {
        self.key = true;
    }
    fn describe(&self) -> Option<String> {
        Some("hardware (fake)".into())
    }
}

/// `PUT /api/video/settings {"encoder": ...}` while a viewer watches: the same session goes on in
/// the new codec from its first keyframe, without renegotiation, and back again.
#[cfg(feature = "sw-encoder")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn encoder_switch_moves_a_live_session_to_the_new_codec_at_a_keyframe() {
    use crate::video::{
        EncoderKind, EncoderSwitch, PipelineConfig, Switchable, TestPatternSource, Vp8Encoder,
    };
    use str0m::format::Codec;
    let switch = Arc::new(EncoderSwitch::new(EncoderKind::M2m));
    let enc = Switchable::new(
        switch.clone(),
        Box::new(
            |k: EncoderKind| -> anyhow::Result<Box<dyn crate::video::Encoder>> {
                Ok(match k {
                    EncoderKind::Software => Box::new(Vp8Encoder::new(500, 30, 0)?),
                    _ => Box::new(FakeH264 { key: true }),
                })
            },
        ),
    )
    .unwrap();
    let pipeline = Pipeline::new(
        Box::new(TestPatternSource::new(320, 240, 30).unwrap()),
        Box::new(enc),
        PipelineConfig {
            bitrate_kbps: 500,
            gop: 0,
            ..Default::default()
        },
    );
    let video = pipeline.handle();
    let rtc = WebRtc::start_with(
        EngineConfig::test(Duration::from_secs(10)),
        Vec::new(),
        pipeline,
    )
    .unwrap();
    let client = Client::login(&rtc).await;
    let v = Viewer::connect(&client).await;
    v.wait_frames(10, Duration::from_secs(15)).await;
    let got = v.frames();
    assert!(got[0].key && got.iter().all(|g| g.codec == Codec::H264));
    assert_eq!(
        video.latest_keyframe().map(|k| k.codec),
        Some(crate::video::Codec::H264)
    );

    // To software VP8.
    let t = Instant::now();
    switch.set(EncoderKind::Software);
    let n = v.frames().len();
    v.wait_frames(n + 15, Duration::from_secs(15)).await;
    let after: Vec<Got> = v.frames().into_iter().filter(|g| g.at >= t).collect();
    let first = after
        .iter()
        .position(|g| g.codec == Codec::Vp8)
        .expect("VP8 frames after the switch");
    println!(
        "SWITCH to VP8: first VP8 frame {:?} after the request, {first} H.264 frame(s) before it",
        after[first].at - t
    );
    assert!(after[first].key, "the first VP8 frame is a keyframe");
    assert_eq!(vp8_frame(&after[first].data), Some(Some((320, 240))));
    assert!(
        after[first..].iter().all(|g| g.codec == Codec::Vp8),
        "no H.264 after the switch"
    );
    assert!(first <= 2, "switched within a frame or two: {first}");
    assert_eq!(
        video.latest_keyframe().map(|k| k.codec),
        Some(crate::video::Codec::Vp8)
    );
    let snap = rtc.snapshot().await.unwrap();
    assert_eq!(snap.sessions.len(), 1, "the same session, no renegotiation");

    // And back to the hardware encoder.
    let t = Instant::now();
    switch.set(EncoderKind::M2m);
    let n = v.frames().len();
    v.wait_frames(n + 15, Duration::from_secs(15)).await;
    let after: Vec<Got> = v.frames().into_iter().filter(|g| g.at >= t).collect();
    let first = after
        .iter()
        .position(|g| g.codec == Codec::H264)
        .expect("H.264 frames after the switch back");
    assert!(after[first].key);
    assert!(after[first..].iter().all(|g| g.codec == Codec::H264));
    assert_eq!(rtc.snapshot().await.unwrap().sessions.len(), 1);
    drop(v);
}
