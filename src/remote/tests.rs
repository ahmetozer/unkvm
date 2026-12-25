// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Ahmet OZER

//! End-to-end tests of remote dial-in: the real engine on loopback, the real
//! router and control protocol, and a str0m "browser" that dials as
//! docs/remote.md says a browser does.

use super::{dial, frame, identity::Identity, Remote};
use crate::auth::{password, Auth};
use crate::control::Control;
use crate::webrtc::{TunnelLimits, WebRtc};
use serde_json::Value;
use std::net::{SocketAddr, UdpSocket};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use str0m::{IceCreds, RtcConfig};

const PW: &str = "correct horse battery";

use crate::link::dialer::{self, Chan, DEvent, DialOpts, Dialer};

fn unix() -> u32 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs() as u32
}

/// The channels a browser opens (docs/remote.md).
pub(crate) const BROWSER_CHANNELS: [Chan; 4] = [
    Chan {
        id: 1,
        label: "api",
        ordered: true,
        reliable: true,
    },
    Chan {
        id: 2,
        label: "control",
        ordered: true,
        reliable: true,
    },
    Chan {
        id: 3,
        label: "mjpeg",
        ordered: true,
        reliable: true,
    },
    Chan {
        id: 4,
        label: "camera",
        ordered: true,
        reliable: true,
    },
];

fn opts(server: SocketAddr, id: &Identity) -> DialOpts {
    DialOpts {
        server,
        server_fp: id.fingerprint,
        key: id.gate_key,
        kind: dial::Kind::Browser,
        creds: IceCreds {
            ufrag: format!("b{:07x}", fastrand_u32()),
            pass: "browserpasswordbrowserpassword".into(),
        },
        cert: DialOpts::new_cert().unwrap(),
        t: unix(),
        channels: BROWSER_CHANNELS.to_vec(),
        bind: "127.0.0.1:0".parse().unwrap(),
        stall: Default::default(),
        read_bps: Default::default(),
    }
}

fn fastrand_u32() -> u32 {
    static N: AtomicUsize = AtomicUsize::new(1);
    (std::process::id() << 8) ^ N.fetch_add(1, Ordering::Relaxed) as u32
}

/// Dial like a browser: local offer, synthesized answer, then run the
/// connection on a thread until dropped.
fn dial(o: DialOpts) -> Dialer {
    dialer::dial(o).unwrap()
}

/// What the tests do with a dialer.
#[allow(async_fn_in_trait)]
pub(crate) trait TestDial {
    async fn next(&mut self, within: Duration) -> Option<DEvent>;
    async fn wait_open(&mut self) -> bool;
    fn send(&self, stream: u16, data: Vec<u8>);
    async fn request(
        &mut self,
        rid: u32,
        method: &str,
        path: &str,
        body: &[u8],
    ) -> (u16, Vec<(String, String)>, Vec<u8>);
    async fn control_until(&mut self, want: &str) -> Vec<Value>;
}

impl TestDial for Dialer {
    /// The next open or data event (an end is not reported: as if nothing came).
    async fn next(&mut self, within: Duration) -> Option<DEvent> {
        let end = tokio::time::Instant::now() + within;
        match tokio::time::timeout_at(end, self.rx.recv()).await {
            Ok(Some(DEvent::Closed(_))) => {
                tokio::time::sleep_until(end).await;
                None
            }
            Ok(e) => e,
            Err(_) => None,
        }
    }

    async fn wait_open(&mut self) -> bool {
        let mut open = vec![];
        while open.len() < 3 {
            match self.next(Duration::from_secs(8)).await {
                Some(DEvent::Open(s)) => open.push(s),
                Some(_) => {}
                None => return false,
            }
        }
        true
    }

    fn send(&self, stream: u16, data: Vec<u8>) {
        assert!(self.write(stream, true, data));
    }

    /// One request on the api channel; the response head and body.
    async fn request(
        &mut self,
        rid: u32,
        method: &str,
        path: &str,
        body: &[u8],
    ) -> (u16, Vec<(String, String)>, Vec<u8>) {
        let head = serde_json::json!({
            "method": method, "path": path,
            "headers": [["Content-Type", "application/json"], ["Cookie", "unkvm_session=forged"]]
        });
        let end = if body.is_empty() { frame::END } else { 0 };
        self.send(
            1,
            frame::encode(frame::REQ, end, rid, head.to_string().as_bytes()),
        );
        if !body.is_empty() {
            self.send(1, frame::encode(frame::BODY, frame::END, rid, body));
        }
        let mut status = 0;
        let mut headers = vec![];
        let mut out = vec![];
        loop {
            let Some(DEvent::Data(1, d)) = self.next(Duration::from_secs(10)).await else {
                continue;
            };
            let f = frame::decode(&d).unwrap();
            assert_eq!(f.id, rid);
            match f.kind {
                frame::RES => {
                    let h: frame::ResHead = serde_json::from_slice(f.payload).unwrap();
                    status = h.status;
                    headers = h.headers;
                }
                frame::BODY => {
                    out.extend_from_slice(f.payload);
                    if f.flags & frame::END != 0 {
                        return (status, headers, out);
                    }
                }
                k => panic!(
                    "unexpected frame {k}: {}",
                    String::from_utf8_lossy(f.payload)
                ),
            }
        }
    }

    /// Text messages on the control channel until one has `type == want`.
    async fn control_until(&mut self, want: &str) -> Vec<Value> {
        let mut seen = vec![];
        loop {
            match self.next(Duration::from_secs(8)).await {
                Some(DEvent::Data(2, d)) => {
                    let v: Value = serde_json::from_slice(&d).unwrap();
                    let done = v["type"] == want;
                    seen.push(v);
                    if done {
                        return seen;
                    }
                }
                Some(_) => {}
                None => panic!("no {want} on control; saw {seen:?}"),
            }
        }
    }
}

#[cfg(feature = "sw-encoder")]
fn pipeline_with(src: Box<dyn crate::video::VideoSource>) -> crate::video::Pipeline {
    use crate::video::{Pipeline, PipelineConfig, Vp8Encoder};
    Pipeline::new(
        src,
        Box::new(Vp8Encoder::new(200, 30, 60).unwrap()),
        PipelineConfig {
            bitrate_kbps: 200,
            gop: 60,
            ..Default::default()
        },
    )
}

struct Server {
    camera: crate::camera::Camera,
    rtc: WebRtc,
    hub: Arc<crate::web::mjpeg::Hub>,
    id: Identity,
    ctrl: Control,
    addr: SocketAddr,
    app: axum::Router,
    auth: Auth,
    clock: super::resume::tests::TestClock,
    remote: Arc<Remote>,
    mcp: crate::mcp::Mcp,
}

#[cfg(feature = "sw-encoder")]
async fn server() -> Server {
    server_with(Box::new(
        crate::video::TestPatternSource::new(64, 64, 30).unwrap(),
    ))
    .await
}

#[cfg(feature = "sw-encoder")]
async fn server_with(src: Box<dyn crate::video::VideoSource>) -> Server {
    server_opts(src, None, super::settings::Store::memory(true)).await
}

#[cfg(feature = "sw-encoder")]
async fn server_opts(
    src: Box<dyn crate::video::VideoSource>,
    nat: Option<Arc<crate::nat::NatControl>>,
    store: super::settings::Store,
) -> Server {
    str0m::crypto::from_feature_flags().install_process_default();
    let cheap = argon2::Params::new(256, 1, 1, None).unwrap();
    let auth = Auth::with_params(
        &crate::config::Auth {
            password_hash: password::hash(PW, &cheap).unwrap(),
            ..Default::default()
        },
        None,
        cheap,
    );
    let public = super::public::PublicAddrs::default();
    public.set(
        "stun",
        vec![(
            "198.51.100.20:61000".parse().unwrap(),
            super::public::Proto::Udp,
        )],
    );
    let pipeline = pipeline_with(src);
    let rtc = WebRtc::start_for_tests(pipeline.clone()).with_public(public.clone());
    let key = rcgen::KeyPair::generate().unwrap().serialize_der();
    let id = Identity::derive(&key).unwrap();
    let limits = TunnelLimits {
        handshake_timeout: Duration::from_secs(3),
        idle_timeout: Duration::from_secs(3),
        ..Default::default()
    };
    let clock = super::resume::tests::TestClock::new(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis() as u64,
    );
    let resume = super::resume::Resume::new(id.resume_root, 30, Box::new(clock.clone()));
    let nat_handle = nat.as_ref().map(|n| n.handle());
    let remote = Remote::for_tests_full(
        id.clone(),
        rtc.clone(),
        public.clone(),
        limits,
        Some(resume),
        nat,
        store,
    );
    let ctrl = Control::new(
        Arc::new(crate::hid::MockHid::new()),
        crate::config::Control { paste_delay_ms: 0 },
    );
    let hub = crate::web::mjpeg::Hub::new(true, 4);
    let camera = crate::camera::Camera::new(
        crate::camera::Route::Local(
            crate::camera::CameraConfig {
                device: "null".into(),
                sizes: vec!["320x240".into()],
                fps: vec![30],
                ..Default::default()
            }
            .null_sink()
            .unwrap(),
        ),
        crate::link::Source::Local,
        "test",
        vec![[320, 240]],
    );
    let mcp = crate::mcp::Mcp::new(
        &crate::mcp::McpConfig {
            enabled: true,
            ..Default::default()
        },
        std::path::Path::new("."),
        crate::mcp::tools::Deps {
            ctrl: ctrl.clone(),
            pipeline: None,
            video: None,
            media: crate::media::routes(None),
        },
        "https",
        8443,
    );
    let state = crate::web::AppState {
        mcp: Some(mcp.clone()),
        camera: Some(camera.clone()),
        webrtc: Some(rtc.clone()),
        remote: Some(remote.clone()),
        video: Some(pipeline.handle()),
        pipeline: Some(pipeline),
        mjpeg: hub.clone(),
        nat: nat_handle,
        ..Default::default()
    };
    let app = crate::web::app_with(auth.clone(), ctrl.clone(), &state);
    remote
        .start(
            app.clone(),
            auth.clone(),
            ctrl.clone(),
            crate::web::mjpeg::Source::of(&state),
            state.camera.clone(),
        )
        .await;
    let addr = SocketAddr::new("127.0.0.1".parse().unwrap(), rtc.udp_port());
    Server {
        camera,
        rtc,
        hub,
        id,
        ctrl,
        addr,
        app,
        auth,
        clock,
        remote,
        mcp,
    }
}

async fn tunnels(rtc: &WebRtc) -> usize {
    rtc.snapshot().await.map_or(0, |s| s.tunnels.len())
}

async fn wait_tunnels(rtc: &WebRtc, n: usize, within: Duration) -> bool {
    let end = Instant::now() + within;
    while Instant::now() < end {
        if tunnels(rtc).await == n {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    false
}

#[cfg(feature = "sw-encoder")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn dial_login_request_and_control() {
    let s = server().await;
    // Let the engine take the hook before the first packet.
    tokio::time::sleep(Duration::from_millis(100)).await;
    let mut d = dial(opts(s.addr, &s.id));
    assert!(d.wait_open().await, "both channels open");
    assert_eq!(tunnels(&s.rtc).await, 1);

    // Not logged in: control refuses, the api answers 401.
    d.send(2, vec![7, 0, 0, 0, 0, 0, 0, 0, 1]);
    let m = d.control_until("error").await;
    assert_eq!(m.last().unwrap()["code"], "login_required");
    let (st, _, _) = d.request(1, "GET", "/api/remote/endpoint", b"").await;
    assert_eq!(
        st, 401,
        "a forged Cookie header from the page is not passed on"
    );

    // Wrong password: 401; right password: 200 without the cookie reaching the page.
    let (st, _, _) = d
        .request(2, "POST", "/api/login", br#"{"password":"nope"}"#)
        .await;
    assert_eq!(st, 401);
    let (st, headers, _) = d
        .request(
            3,
            "POST",
            "/api/login",
            format!(r#"{{"password":"{PW}"}}"#).as_bytes(),
        )
        .await;
    assert_eq!(st, 200);
    assert!(
        !headers
            .iter()
            .any(|(k, _)| k.eq_ignore_ascii_case("set-cookie")),
        "the token stays in the tunnel: {headers:?}"
    );
    assert!(
        s.rtc.snapshot().await.unwrap().tunnels[0].authenticated,
        "the engine knows the tunnel is logged in"
    );

    // A route through the router: the endpoint record, as seen through the tunnel.
    let (st, _, body) = d.request(4, "GET", "/api/remote/endpoint", b"").await;
    assert_eq!(st, 200);
    let v: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(v["enabled"], true);
    assert_eq!(v["via_tunnel"], true);
    assert_eq!(
        v["dtls_fingerprint"],
        super::identity::fingerprint_text(&s.id.fingerprint)
    );
    assert_eq!(v["udp_port"], s.addr.port());
    let gk = super::identity::b64(&s.id.gate_key, true);
    assert_eq!(v["gate_key"], gk);
    assert_eq!(
        v["candidates"][0]["ip"], "198.51.100.20",
        "public first: {v}"
    );
    assert_eq!(v["candidates"][0]["port"], 61000);

    // Video for a remote viewer: its own peer connection, signalled through
    // the api channel; the answer offers the public address too.
    let offer = {
        use str0m::media::{Direction, MediaKind};
        let mut r = RtcConfig::new().build(Instant::now());
        let mut api = r.sdp_api();
        api.add_media(MediaKind::Video, Direction::RecvOnly, None, None, None);
        api.apply().unwrap().0.to_sdp_string()
    };
    let body = serde_json::json!({ "type": "offer", "sdp": offer }).to_string();
    let (st, _, ans) = d
        .request(6, "POST", "/api/webrtc/offer", body.as_bytes())
        .await;
    assert_eq!(st, 200, "{}", String::from_utf8_lossy(&ans));
    let ans: Value = serde_json::from_slice(&ans).unwrap();
    assert!(
        ans["sdp"]
            .as_str()
            .unwrap()
            .contains("198.51.100.20 61000 typ host"),
        "{ans}"
    );

    // A large response arrives in chunks (the keymap is small; the UI's index.html will do).
    let (st, _, body) = d.request(5, "GET", "/", b"").await;
    assert_eq!(st, 200);
    assert!(String::from_utf8_lossy(&body).contains("unkvm"));

    // Control: a ping starts the loop; the state messages and the pong arrive.
    d.send(2, vec![7, 0, 0, 0, 0, 0, 0, 0, 42]);
    let m = d.control_until("pong").await;
    assert!(m.iter().any(|v| v["type"] == "hid"), "{m:?}");
    assert_eq!(m.last().unwrap()["t"], 42);
    assert_eq!(s.ctrl.clients(), 1);
    // A key press goes through to the HID backend (no error back).
    d.send(2, vec![1, 4, 1]);
    d.send(2, vec![1, 4, 0]);
    d.send(2, vec![7, 0, 0, 0, 0, 0, 0, 0, 43]);
    let m = d.control_until("pong").await;
    assert_eq!(m.last().unwrap()["t"], 43);

    // The browser closes: the tunnel, its control loop and its login end.
    drop(d);
    assert!(
        wait_tunnels(&s.rtc, 0, Duration::from_secs(8)).await,
        "tunnel removed"
    );
    let end = Instant::now() + Duration::from_secs(5);
    while s.ctrl.clients() != 0 && Instant::now() < end {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(s.ctrl.clients(), 0, "control loop ended");
}

#[cfg(feature = "sw-encoder")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn bad_tag_gets_no_reply_at_all() {
    let s = server().await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    let mut o = opts(s.addr, &s.id);
    o.key[0] ^= 1;
    let mut d = dial(o);
    assert!(d.next(Duration::from_secs(2)).await.is_none());
    assert_eq!(
        d.received.load(Ordering::Relaxed),
        0,
        "the port stays silent"
    );
    assert_eq!(tunnels(&s.rtc).await, 0);
    // A stale time (clock is synchronised on the test host or not: either way
    // this test only checks silence for a wrong key above).
}

#[cfg(feature = "sw-encoder")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn replayed_username_is_refused() {
    let s = server().await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    let o = opts(s.addr, &s.id);
    let mut d = dial(o.clone());
    assert!(d.wait_open().await);
    drop(d);
    assert!(wait_tunnels(&s.rtc, 0, Duration::from_secs(8)).await);
    // The same ICE username again (same browser ufrag, certificate, time and tag).
    let mut again = dial(o);
    assert!(again.next(Duration::from_secs(2)).await.is_none());
    assert_eq!(again.received.load(Ordering::Relaxed), 0);
    assert_eq!(tunnels(&s.rtc).await, 0);
}

#[cfg(feature = "sw-encoder")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn wrong_pinned_fingerprint_never_opens() {
    let s = server().await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    let mut o = opts(s.addr, &s.id);
    o.server_fp[5] ^= 0x55; // the browser pinned another server
    let mut d = dial(o);
    assert!(
        d.next(Duration::from_secs(3)).await.is_none(),
        "no channel opens"
    );
    // The gate passed (the tag is right), so a tunnel existed; it ends at the
    // handshake timeout.
    assert!(wait_tunnels(&s.rtc, 0, Duration::from_secs(6)).await);
}

#[cfg(feature = "sw-encoder")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn tunnel_limit_and_raw_seam() {
    let s = server().await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    // Two tunnels fit, both logged out: a third evicts the oldest.
    let mut a = dial(opts(s.addr, &s.id));
    assert!(a.wait_open().await);
    let mut b = dial(opts(s.addr, &s.id));
    assert!(b.wait_open().await);
    let mut c = dial(opts(s.addr, &s.id));
    assert!(c.wait_open().await);
    assert!(wait_tunnels(&s.rtc, 2, Duration::from_secs(3)).await);
    drop((a, b, c));

    // Raw seam: a STUN success response from "a STUN server" reaches the
    // receiver, a STUN request with a foreign username does not (and gets no reply).
    let mut raw = s.rtc.raw_udp().unwrap();
    tokio::time::sleep(Duration::from_millis(50)).await;
    let stun_server = UdpSocket::bind("127.0.0.1:0").unwrap();
    stun_server
        .set_read_timeout(Some(Duration::from_millis(500)))
        .unwrap();
    // We send through the seam; the "server" sees it come from the WebRTC port.
    let req = stun_msg(0x0001);
    assert!(raw.send(None, stun_server.local_addr().unwrap(), req.clone()));
    let mut buf = [0u8; 64];
    let (n, from) = stun_server.recv_from(&mut buf).expect("seam sent it");
    assert_eq!(&buf[..n], &req[..]);
    assert_eq!(from.port(), s.addr.port(), "from the WebRTC port");
    stun_server.send_to(&stun_msg(0x0101), from).unwrap();
    let got = tokio::time::timeout(Duration::from_secs(2), raw.rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(got.data, stun_msg(0x0101));
    assert_eq!(got.remote, stun_server.local_addr().unwrap());
    // A request to us is not a response: not passed on, not answered.
    stun_server.send_to(&stun_msg(0x0001), from).unwrap();
    assert!(
        tokio::time::timeout(Duration::from_millis(300), raw.rx.recv())
            .await
            .is_err()
    );
    assert!(stun_server.recv_from(&mut buf).is_err(), "no reply");
}

fn stun_msg(typ: u16) -> Vec<u8> {
    let mut v = vec![0u8; 20];
    v[..2].copy_from_slice(&typ.to_be_bytes());
    v[4..8].copy_from_slice(&[0x21, 0x12, 0xa4, 0x42]);
    v[8..20].copy_from_slice(b"transaction!");
    v
}

const DAY_MS: u64 = 86_400_000;

#[cfg(feature = "sw-encoder")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn resume_after_redial_without_password() {
    let s = server().await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    let mut d = dial(opts(s.addr, &s.id));
    assert!(d.wait_open().await);
    let (st, _, _) = d.request(1, "POST", "/api/remote/resume-token", b"").await;
    assert_eq!(st, 401, "login required");
    let (st, _, _) = d
        .request(
            2,
            "POST",
            "/api/login",
            format!(r#"{{"password":"{PW}"}}"#).as_bytes(),
        )
        .await;
    assert_eq!(st, 200);
    let (st, _, body) = d.request(3, "POST", "/api/remote/resume-token", b"").await;
    assert_eq!(st, 200);
    let v: Value = serde_json::from_slice(&body).unwrap();
    let token = v["token"].as_str().unwrap().to_owned();
    assert!(token.starts_with("ukr1."));
    assert_eq!(v["id"].as_str().unwrap().len(), 32);
    let exp = v["expires"].as_u64().unwrap();
    assert!(exp > unix() as u64 + 29 * 86_400, "{v}");
    drop(d);
    assert!(wait_tunnels(&s.rtc, 0, Duration::from_secs(8)).await);

    // A new dial: not logged in; a tampered token fails; the token works.
    let mut d = dial(opts(s.addr, &s.id));
    assert!(d.wait_open().await);
    let (st, _, _) = d.request(1, "GET", "/api/remote/endpoint", b"").await;
    assert_eq!(st, 401);
    let mut bad = token.clone().into_bytes();
    let n = bad.len() - 5;
    bad[n] = if bad[n] == b'A' { b'B' } else { b'A' };
    let body = format!(r#"{{"token":"{}"}}"#, String::from_utf8(bad).unwrap());
    let (st, _, b) = d
        .request(2, "POST", "/api/remote/resume", body.as_bytes())
        .await;
    assert_eq!(st, 401);
    assert_eq!(
        serde_json::from_slice::<Value>(&b).unwrap()["error"],
        "invalid_token"
    );
    let body = format!(r#"{{"token":"{token}"}}"#);
    let (st, headers, b) = d
        .request(3, "POST", "/api/remote/resume", body.as_bytes())
        .await;
    assert_eq!(st, 200, "{}", String::from_utf8_lossy(&b));
    assert!(!headers
        .iter()
        .any(|(k, _)| k.eq_ignore_ascii_case("set-cookie")));
    let v: Value = serde_json::from_slice(&b).unwrap();
    assert_eq!(v["ok"], true);
    let fresh = v["token"].as_str().unwrap().to_owned();
    assert_ne!(fresh, token, "sliding renewal");
    // Logged in: a route and the control channel work.
    let (st, _, _) = d.request(4, "GET", "/api/remote/endpoint", b"").await;
    assert_eq!(st, 200);
    d.send(2, vec![7, 0, 0, 0, 0, 0, 0, 0, 9]);
    let m = d.control_until("pong").await;
    assert_eq!(m.last().unwrap()["t"], 9);

    // Revoke the fresh token by id: it stops working; the old one still works.
    let body = format!(r#"{{"id":"{}"}}"#, v["id"].as_str().unwrap());
    let (st, _, b) = d
        .request(5, "POST", "/api/remote/revoke-resume", body.as_bytes())
        .await;
    assert_eq!(st, 200);
    assert_eq!(
        serde_json::from_slice::<Value>(&b).unwrap()["revoked"],
        "id"
    );
    let body = format!(r#"{{"token":"{fresh}"}}"#);
    let (st, _, b) = d
        .request(6, "POST", "/api/remote/resume", body.as_bytes())
        .await;
    assert_eq!(st, 401);
    assert_eq!(
        serde_json::from_slice::<Value>(&b).unwrap()["error"],
        "revoked"
    );
}

/// Direct HTTPS requests to the router, as a browser on the LAN makes them.
#[cfg(feature = "sw-encoder")]
async fn call(
    app: &axum::Router,
    req: axum::http::Request<axum::body::Body>,
) -> (u16, Value, axum::http::HeaderMap) {
    use tower::ServiceExt;
    let app = app
        .clone()
        .layer(axum::extract::connect_info::MockConnectInfo(
            SocketAddr::from(([192, 0, 2, 9], 4444)),
        ));
    let r = app.oneshot(req).await.unwrap();
    let st = r.status().as_u16();
    let h = r.headers().clone();
    let b = axum::body::to_bytes(r.into_body(), 1 << 20).await.unwrap();
    (st, serde_json::from_slice(&b).unwrap_or(Value::Null), h)
}

#[cfg(feature = "sw-encoder")]
fn post(path: &str, cookie: Option<&str>, body: String) -> axum::http::Request<axum::body::Body> {
    let mut b = axum::http::Request::post(path)
        .header("host", "kvm.test")
        .header("content-type", "application/json");
    if let Some(c) = cookie {
        b = b.header("cookie", c);
    }
    b.body(axum::body::Body::from(body)).unwrap()
}

#[cfg(feature = "sw-encoder")]
fn cookie_of(h: &axum::http::HeaderMap) -> String {
    h.get("set-cookie")
        .unwrap()
        .to_str()
        .unwrap()
        .split(';')
        .next()
        .unwrap()
        .to_owned()
}

#[cfg(feature = "sw-encoder")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn resume_refusals_direct() {
    let s = server().await;
    let app = &s.app;
    let (st, _, h) = call(
        app,
        post("/api/login", None, format!(r#"{{"password":"{PW}"}}"#)),
    )
    .await;
    assert_eq!(st, 200);
    let c = cookie_of(&h);
    let issue = || async {
        let (st, v, _) = call(
            app,
            post("/api/remote/resume-token", Some(&c), String::new()),
        )
        .await;
        assert_eq!(st, 200, "{v}");
        v["token"].as_str().unwrap().to_owned()
    };
    let resume = |t: String| async move {
        let (st, v, h) = call(
            app,
            post("/api/remote/resume", None, format!(r#"{{"token":"{t}"}}"#)),
        )
        .await;
        (st, v["error"].as_str().unwrap_or("").to_owned(), h)
    };

    // Direct HTTPS works like the tunnel: a session cookie and a fresh token.
    let t = issue().await;
    let (st, _, h) = resume(t.clone()).await;
    assert_eq!(st, 200);
    assert!(cookie_of(&h).starts_with("unkvm_session="));

    // Expired.
    s.clock.advance(30 * DAY_MS);
    assert_eq!(resume(t.clone()).await.1, "expired");
    s.clock.advance(1_000);
    s.clock
        .0
         .0
        .fetch_sub(30 * DAY_MS + 1_000, Ordering::Relaxed);
    assert_eq!(resume(t.clone()).await.0, 200);

    // Clock not synchronised: refused with its own code, not counted.
    s.clock.set_synced(false);
    for _ in 0..8 {
        let (st, code, _) = resume(t.clone()).await;
        assert_eq!((st, code.as_str()), (503, "clock_unsynchronized"));
    }
    let (st, v, _) = call(
        app,
        post("/api/remote/resume-token", Some(&c), String::new()),
    )
    .await;
    assert_eq!(
        (st, v["error"].as_str()),
        (503, Some("clock_unsynchronized"))
    );
    s.clock.set_synced(true);

    // Never from a query string.
    let mut q = post(
        &format!("/api/remote/resume?token={t}"),
        None,
        String::new(),
    );
    *q.body_mut() = axum::body::Body::empty();
    assert_ne!(call(app, q).await.0, 200);

    // Sign out everywhere.
    s.clock.advance(1);
    let (st, v, _) = call(
        app,
        post("/api/remote/revoke-resume", Some(&c), String::new()),
    )
    .await;
    assert_eq!((st, v["revoked"].as_str()), (200, Some("all")));
    assert_eq!(resume(t.clone()).await.1, "revoked");
    s.clock.advance(1);
    let t2 = issue().await;
    assert_eq!(resume(t2.clone()).await.0, 200);
    let (st, _, _) = call(
        app,
        post(
            "/api/remote/revoke-resume",
            Some(&c),
            r#"{"id":"xyz"}"#.into(),
        ),
    )
    .await;
    assert_eq!(st, 400);
    let (st, _, _) = call(
        app,
        post(
            "/api/remote/revoke-resume",
            Some(&c),
            r#"{"what":1}"#.into(),
        ),
    )
    .await;
    assert_eq!(st, 400, "an unknown body never revokes everything");
    // Logout as the page does it: name the token itself; only that one stops.
    let t3 = issue().await;
    let (st, v, _) = call(
        app,
        post(
            "/api/remote/revoke-resume",
            Some(&c),
            format!(r#"{{"token":"{t3}"}}"#),
        ),
    )
    .await;
    assert_eq!((st, v["revoked"].as_str()), (200, Some("id")));
    let (st, code, _) = resume(t3).await;
    assert_eq!((st, code.as_str()), (401, "revoked"));
    assert_eq!(resume(t2.clone()).await.0, 200, "the others still work");

    // A new password invalidates every token.
    let cheap = argon2::Params::new(256, 1, 1, None).unwrap();
    s.auth
        .set_password_hash(password::hash("a whole new password", &cheap).unwrap());
    assert_eq!(resume(t2.clone()).await.1, "invalid_token");

    // Failures count with password failures: 5 free (one used above), then 429.
    let mut codes = vec![];
    for _ in 0..5 {
        codes.push(resume("ukr1.AAAA".into()).await.0);
    }
    assert_eq!(codes, [401, 401, 401, 401, 429], "{codes:?}");
    let (st, _, h) = resume(t2).await;
    assert_eq!(st, 429);
    assert!(h.contains_key("retry-after"));
    let (st, _, _) = call(
        app,
        post(
            "/api/login",
            None,
            r#"{"password":"a whole new password"}"#.into(),
        ),
    )
    .await;
    assert_eq!(st, 429, "the same limiter as password logins");
}

#[cfg(feature = "sw-encoder")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn resume_disabled_with_zero_days() {
    let s = server().await;
    let (st, _, h) = call(
        &s.app,
        post("/api/login", None, format!(r#"{{"password":"{PW}"}}"#)),
    )
    .await;
    assert_eq!(st, 200);
    let c = cookie_of(&h);
    let off = Remote::for_tests(
        s.id.clone(),
        s.rtc.clone(),
        Default::default(),
        Default::default(),
        Some(super::resume::Resume::new(
            s.id.resume_root,
            0,
            Box::new(s.clock.clone()),
        )),
    );
    let _ = off.auth.set(s.auth.clone());
    off.on.store(true, Ordering::Release);
    let state = crate::web::AppState {
        webrtc: Some(s.rtc.clone()),
        remote: Some(off),
        ..Default::default()
    };
    let app = crate::web::app_with(s.auth.clone(), s.ctrl.clone(), &state);
    let (st, v, _) = call(
        &app,
        post("/api/remote/resume-token", Some(&c), String::new()),
    )
    .await;
    assert_eq!((st, v["error"].as_str()), (404, Some("resume_disabled")));
    let (st, v, _) = call(
        &app,
        post(
            "/api/remote/resume",
            None,
            r#"{"token":"ukr1.AAAA"}"#.into(),
        ),
    )
    .await;
    assert_eq!((st, v["error"].as_str()), (404, Some("resume_disabled")));
}

// ---- the mjpeg channel

/// A source that only offers its tap; the test publishes the pictures.
struct ManualSource(Arc<std::sync::Mutex<Option<Arc<crate::video::JpegTap>>>>);
impl crate::video::VideoSource for ManualSource {
    fn next_frame(&mut self) -> anyhow::Result<crate::video::SourceEvent> {
        std::thread::sleep(Duration::from_millis(10));
        Ok(crate::video::SourceEvent::Idle)
    }
    fn attach_jpeg_tap(&mut self, tap: Arc<crate::video::JpegTap>) -> bool {
        *self.0.lock().unwrap() = Some(tap);
        true
    }
}

const JPEG_720P: &[u8] = include_bytes!("../video/fixtures/720p_420.jpg");
const JPEG_1080P: &[u8] = include_bytes!("../video/fixtures/1080p_420.jpg");

/// A real JPEG made different from the others by a comment segment.
fn picture(base: &[u8], tag: u32) -> Vec<u8> {
    let mut j = base[..2].to_vec();
    j.extend_from_slice(&[0xFF, 0xFE, 0x00, 0x06]);
    j.extend_from_slice(&tag.to_be_bytes());
    j.extend_from_slice(&base[2..]);
    j
}

#[cfg(feature = "sw-encoder")]
struct Mjpeg {
    s: Server,
    tap: Arc<crate::video::JpegTap>,
    d: Dialer,
    re: super::chunk::Reassembler,
    /// Text messages seen on the channel.
    texts: Vec<Value>,
}

#[cfg(feature = "sw-encoder")]
impl Mjpeg {
    /// A server with a manual JPEG source and a logged-in tunnel.
    async fn new() -> Self {
        let slot = Arc::new(std::sync::Mutex::new(None));
        let s = server_with(Box::new(ManualSource(slot.clone()))).await;
        tokio::time::sleep(Duration::from_millis(100)).await;
        let mut d = dial(opts(s.addr, &s.id));
        assert!(d.wait_open().await, "three channels open");
        // Not logged in: refused.
        d.send(3, br#"{"start":true}"#.to_vec());
        let mut m = Mjpeg {
            tap: crate::video::JpegTap::new(),
            s,
            d,
            re: Default::default(),
            texts: vec![],
        };
        let e = m.text_until("error").await;
        assert_eq!(e["code"], "login_required");
        let (st, _, _) =
            m.d.request(
                1,
                "POST",
                "/api/login",
                format!(r#"{{"password":"{PW}"}}"#).as_bytes(),
            )
            .await;
        assert_eq!(st, 200);
        m.d.send(3, br#"{"start":true}"#.to_vec());
        m.wait_viewer().await;
        m.tap = slot.lock().unwrap().clone().unwrap();
        m
    }

    async fn wait_viewer(&self) {
        let end = Instant::now() + Duration::from_secs(5);
        while self.s.hub.clients().is_empty() {
            assert!(Instant::now() < end, "viewer started");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    /// Publish a distinct picture; the bytes a viewer gets.
    fn publish(&self, base: &[u8], tag: u32) -> Vec<u8> {
        let r = self
            .tap
            .publish(&picture(base, tag), crate::video::now_us());
        assert_eq!(r, crate::video::jpeg_tap::Publish::Fresh);
        self.tap.latest().unwrap().data.to_vec()
    }

    /// The next whole message on `mjpeg` (picture or keepalive), acked at once.
    async fn next_message(
        &mut self,
        within: Duration,
    ) -> Option<(crate::web::mjpeg::Header, Vec<u8>)> {
        let end = Instant::now() + within;
        loop {
            let left = end.checked_duration_since(Instant::now())?;
            let DEvent::Data(3, data) = self.d.next(left).await? else {
                continue;
            };
            if let Ok(v) = serde_json::from_slice::<Value>(&data) {
                self.texts.push(v);
                continue;
            }
            for o in self.re.push(&data) {
                match o {
                    super::chunk::Out::Complete { seq, data } => {
                        let (h, jpeg) = crate::web::mjpeg::Header::parse(&data).unwrap();
                        assert_eq!(h.seq, seq, "chunk seq is the picture's seq");
                        self.d.send(3, format!(r#"{{"ack":{seq}}}"#).into_bytes());
                        return Some((h, jpeg.to_vec()));
                    }
                    super::chunk::Out::Discarded(seq) => {
                        self.d.send(3, format!(r#"{{"ack":{seq}}}"#).into_bytes());
                    }
                }
            }
        }
    }

    async fn next_picture(&mut self, within: Duration) -> Option<Vec<u8>> {
        let end = Instant::now() + within;
        loop {
            let left = end.checked_duration_since(Instant::now())?;
            let (h, jpeg) = self.next_message(left).await?;
            if h.kind == crate::web::mjpeg::KIND_FRAME {
                return Some(jpeg);
            }
        }
    }

    /// The hub's records once the viewer has published new ones (every second).
    async fn fresh_stats(&mut self) -> Vec<crate::web::mjpeg::ClientStats> {
        tokio::time::sleep(Duration::from_millis(1100)).await;
        self.s.hub.clients()
    }

    async fn text_until(&mut self, ty: &str) -> Value {
        let end = Instant::now() + Duration::from_secs(8);
        loop {
            if let Some(i) = self.texts.iter().position(|v| v["type"] == ty) {
                return self.texts.remove(i);
            }
            let left = end
                .checked_duration_since(Instant::now())
                .unwrap_or_else(|| panic!("no {ty} message; saw {:?}", self.texts));
            match self.d.next(left).await {
                Some(DEvent::Data(3, data)) => match serde_json::from_slice::<Value>(&data) {
                    Ok(v) => self.texts.push(v),
                    Err(_) => {
                        // A picture chunk meanwhile: keep the window open.
                        for o in self.re.push(&data) {
                            let seq = match o {
                                super::chunk::Out::Complete { seq, .. } => seq,
                                super::chunk::Out::Discarded(seq) => seq,
                            };
                            self.d.send(3, format!(r#"{{"ack":{seq}}}"#).into_bytes());
                        }
                    }
                },
                Some(_) => {}
                None => panic!("no {ty} message; saw {:?}", self.texts),
            }
        }
    }
}

#[cfg(feature = "sw-encoder")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn mjpeg_pictures_through_the_tunnel() {
    let mut m = Mjpeg::new().await;
    // 62 KB pictures: four chunks each; every one arrives whole and untouched.
    for tag in 1..=12u32 {
        let want = m.publish(JPEG_720P, tag);
        let got = m
            .next_picture(Duration::from_secs(5))
            .await
            .expect("picture");
        assert_eq!(got.len(), want.len(), "picture {tag}");
        assert!(got == want, "picture {tag} intact");
        tokio::time::sleep(Duration::from_millis(30)).await;
    }
    // A 1080p picture (more chunks) too.
    let want = m.publish(JPEG_1080P, 99);
    assert!(m.next_picture(Duration::from_secs(5)).await.unwrap() == want);
    let st = m.text_until("stats").await;
    assert_eq!(st["transport"], "datachannel");
    assert!(st.get("dropped_backpressure").is_some(), "{st}");
    let c = m.fresh_stats().await;
    assert_eq!(c.len(), 1);
    assert_eq!(c[0].transport, "datachannel");
    assert!(c[0].sent >= 13, "{c:?}");
    assert_eq!(c[0].dropped, 0, "nothing skipped on a fast link: {c:?}");

    // A cap from the browser applies to this viewer, as on a WebSocket.
    m.d.send(3, br#"{"max_kbps":500}"#.to_vec());
    let end = Instant::now() + Duration::from_secs(4);
    while m.text_until("stats").await["max_kbps"] != 500 {
        assert!(Instant::now() < end, "the cap shows in the stats");
    }

    // The browser stops: the viewer's place is released, the tunnel stays.
    m.d.send(3, br#"{"stop":true}"#.to_vec());
    let end = Instant::now() + Duration::from_secs(3);
    while !m.s.hub.clients().is_empty() {
        assert!(Instant::now() < end, "the viewer's place is released");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(tunnels(&m.s.rtc).await, 1);
    // And starts again; a start while one runs replaces it (no "stopped" for the page's own stop).
    m.d.send(3, br#"{"start":true}"#.to_vec());
    m.wait_viewer().await;
    m.d.send(3, br#"{"start":true}"#.to_vec());
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(m.s.hub.clients().len(), 1, "replaced, not added");
    let want = m.publish(JPEG_720P, 200);
    assert!(m.next_picture(Duration::from_secs(5)).await.unwrap() == want);
    assert!(
        !m.texts.iter().any(|v| v["type"] == "stopped"),
        "{:?}",
        m.texts
    );

    // Logout ends the stream; closing the tunnel ends everything.
    let (st, _, _) = m.d.request(9, "POST", "/api/logout", b"").await;
    assert!(st == 200 || st == 204, "{st}");
    m.text_until("stopped").await;
    assert!(m.s.hub.clients().is_empty());
    m.d.send(3, br#"{"start":true}"#.to_vec());
    assert_eq!(m.text_until("error").await["code"], "login_required");
    let rtc = m.s.rtc.clone();
    drop(m.d);
    assert!(wait_tunnels(&rtc, 0, Duration::from_secs(8)).await);
}

#[cfg(feature = "sw-encoder")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_stalled_link_drops_pictures_at_the_source_instead_of_queueing_them() {
    let mut m = Mjpeg::new().await;
    let first = m.publish(JPEG_720P, 1);
    assert!(m.next_picture(Duration::from_secs(5)).await.unwrap() == first);
    let sent_before = m.fresh_stats().await[0].sent;

    // The link stalls (nothing read, nothing acknowledged) while 30 pictures come.
    m.d.stall.store(true, Ordering::Release);
    let mut newest = vec![];
    let mut max_backlog = 0;
    for tag in 2..=31u32 {
        newest = m.publish(JPEG_720P, tag);
        tokio::time::sleep(Duration::from_millis(50)).await;
        if let Some(t) =
            m.s.rtc
                .snapshot()
                .await
                .and_then(|s| s.tunnels.first().cloned())
        {
            max_backlog = max_backlog.max(t.mjpeg_backlog);
        }
    }
    let c = m.fresh_stats().await[0].clone();
    let handed = c.sent - sent_before;
    assert!(
        handed <= 3,
        "at most what fits under the low-water mark: {c:?}"
    );
    assert!(
        max_backlog <= crate::webrtc::tunnel::MJPEG_LOW_WATER + 2 * 70_000,
        "bounded: {max_backlog}"
    );

    // The link is back: the newest picture arrives soon, not a queue of old ones.
    m.d.stall.store(false, Ordering::Release);
    let end = Instant::now() + Duration::from_secs(6);
    let mut after = 0;
    loop {
        let left = end
            .checked_duration_since(Instant::now())
            .expect("newest picture");
        let p = m.next_picture(left).await.expect("newest picture");
        after += 1;
        if p == newest {
            break;
        }
    }
    assert!(after <= 4, "{after} pictures until the newest");
    // Skipped pictures are counted when the next one goes out.
    let c = m.fresh_stats().await[0].clone();
    assert!(
        c.dropped_backpressure >= 25,
        "skipped at the source, counted as backpressure: {c:?}"
    );
    assert_eq!(c.dropped_cap, 0);
    assert_eq!(c.dropped, c.dropped_backpressure);
    assert_eq!(
        m.s.rtc.snapshot().await.unwrap().tunnels.len(),
        1,
        "the tunnel survived the stall"
    );
}

/// CPU seconds (user + system) of this process's threads with this name.
fn thread_cpu_s(name: &str) -> f64 {
    let mut ticks = 0u64;
    for e in std::fs::read_dir("/proc/self/task")
        .into_iter()
        .flatten()
        .flatten()
    {
        let Ok(st) = std::fs::read_to_string(e.path().join("stat")) else {
            continue;
        };
        let (Some(a), Some(b)) = (st.find('('), st.rfind(')')) else {
            continue;
        };
        if &st[a + 1..b] != name {
            continue;
        }
        let f: Vec<&str> = st[b + 2..].split_whitespace().collect();
        ticks += f[11].parse::<u64>().unwrap_or(0) + f[12].parse::<u64>().unwrap_or(0);
    }
    ticks as f64 / 100.0
}

/// Throughput and CPU of the mjpeg channel on loopback: as many 62 KB (720p)
/// pictures as the tunnel takes for 5 s. A measurement, not a check:
/// `cargo test --release -- --ignored mjpeg_tunnel_throughput --nocapture`.
#[cfg(feature = "sw-encoder")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore]
async fn mjpeg_tunnel_throughput() {
    for (label, base, kbps) in [
        ("720p 62 KB, no cap", JPEG_720P, 0u32),
        ("1080p 87 KB, no cap", JPEG_1080P, 0),
        ("720p 62 KB, 20 Mbit/s cap", JPEG_720P, 20_000),
    ] {
        let mut m = Mjpeg::new().await;
        if kbps > 0 {
            m.d.send(3, format!(r#"{{"max_kbps":{kbps}}}"#).into_bytes());
        }
        let stop = Arc::new(AtomicBool::new(false));
        let (tap, stop2) = (m.tap.clone(), stop.clone());
        let base = base.to_vec();
        // A new picture every 2 ms: the viewer always has a newer one than it can send.
        let publisher = std::thread::spawn(move || {
            let mut tag = 1u32;
            while !stop2.load(Ordering::Acquire) {
                tap.publish(&picture(&base, tag), crate::video::now_us());
                tag += 1;
                std::thread::sleep(Duration::from_millis(2));
            }
        });
        // Warm up, then measure.
        let warm = Instant::now() + Duration::from_secs(1);
        while Instant::now() < warm {
            m.next_picture(Duration::from_secs(2)).await;
        }
        let (e0, d0) = (thread_cpu_s("webrtc"), thread_cpu_s("dialer"));
        let t0 = Instant::now();
        let (mut n, mut bytes) = (0u64, 0u64);
        while t0.elapsed() < Duration::from_secs(5) {
            if let Some(p) = m.next_picture(Duration::from_secs(2)).await {
                n += 1;
                bytes += p.len() as u64;
            }
        }
        let secs = t0.elapsed().as_secs_f64();
        let (e1, d1) = (thread_cpu_s("webrtc"), thread_cpu_s("dialer"));
        stop.store(true, Ordering::Release);
        publisher.join().unwrap();
        let c = m.fresh_stats().await;
        let mb = bytes as f64 / 1e6;
        println!(
            "{label}: {:.1} pictures/s, {:.1} MB/s ({:.0} Mbit/s); engine thread {:.0}% CPU = {:.2} ms per picture, {:.1} ms per MB; \
             test browser {:.0}% CPU; skipped for backpressure {} of {}",
            n as f64 / secs,
            mb / secs,
            mb * 8.0 / secs,
            (e1 - e0) / secs * 100.0,
            (e1 - e0) * 1000.0 / n.max(1) as f64,
            (e1 - e0) * 1000.0 / mb.max(1e-9),
            (d1 - d0) / secs * 100.0,
            c[0].dropped_backpressure,
            c[0].dropped,
        );
        drop(m);
        tokio::time::sleep(Duration::from_millis(300)).await;
    }
}

// ---- switched on and off at run time (PUT /api/remote/settings)

/// A dial that the server never answers: nothing comes back within `wait`.
#[cfg(feature = "sw-encoder")]
async fn dial_is_ignored(s: &Server, wait: Duration) -> bool {
    let d = dial(opts(s.addr, &s.id));
    tokio::time::sleep(wait).await;
    let got = d.received.load(Ordering::Relaxed);
    drop(d);
    got == 0 && tunnels(&s.rtc).await == 0
}

#[cfg(feature = "sw-encoder")]
fn put(path: &str, cookie: Option<&str>, body: &str) -> axum::http::Request<axum::body::Body> {
    let mut r = post(path, cookie, body.to_owned());
    *r.method_mut() = axum::http::Method::PUT;
    r
}

#[cfg(feature = "sw-encoder")]
fn get(path: &str, cookie: Option<&str>) -> axum::http::Request<axum::body::Body> {
    let mut b = axum::http::Request::get(path).header("host", "kvm.test");
    if let Some(c) = cookie {
        b = b.header("cookie", c);
    }
    b.body(axum::body::Body::empty()).unwrap()
}

#[cfg(feature = "sw-encoder")]
async fn login(s: &Server) -> String {
    let (st, _, h) = call(
        &s.app,
        post("/api/login", None, format!(r#"{{"password":"{PW}"}}"#)),
    )
    .await;
    assert_eq!(st, 200);
    cookie_of(&h)
}

#[cfg(feature = "sw-encoder")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn off_on_off_at_run_time() {
    let s = server().await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    // Off: the record says so, a dial gets no answer at all.
    s.remote.set_enabled(false, None).await.unwrap();
    s.remote.set_enabled(false, None).await.unwrap(); // idempotent
    let r = s.remote.record(false);
    assert_eq!(r["enabled"], false);
    assert_eq!(r["reason"], super::OFF_REASON);
    assert!(r.get("gate_key").is_none(), "no secrets while off: {r}");
    assert!(dial_is_ignored(&s, Duration::from_millis(1500)).await);

    // On: a dial opens, logs in, reads the record.
    s.remote.set_enabled(true, None).await.unwrap();
    s.remote.set_enabled(true, None).await.unwrap(); // idempotent
    let mut d = dial(opts(s.addr, &s.id));
    assert!(
        d.wait_open().await,
        "both channels open after the switch-on"
    );
    let (st, _, _) = d
        .request(
            1,
            "POST",
            "/api/login",
            format!(r#"{{"password":"{PW}"}}"#).as_bytes(),
        )
        .await;
    assert_eq!(st, 200);
    let (st, _, body) = d.request(2, "GET", "/api/remote/endpoint", b"").await;
    assert_eq!(st, 200);
    let v: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(v["enabled"], true);

    // Off again: the live tunnel is closed, its login ended, the next dial ignored.
    let sessions = s.auth.session_count();
    s.remote.set_enabled(false, None).await.unwrap();
    assert!(
        wait_tunnels(&s.rtc, 0, Duration::from_secs(3)).await,
        "the tunnel is closed at once"
    );
    let end = Instant::now() + Duration::from_secs(3);
    while s.auth.session_count() >= sessions && Instant::now() < end {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(
        s.auth.session_count() < sessions,
        "the tunnel's login ended"
    );
    drop(d);
    assert!(dial_is_ignored(&s, Duration::from_millis(1500)).await);
    // Resume tokens are refused while off.
    let (st, v, _) = call(
        &s.app,
        post(
            "/api/remote/resume",
            None,
            r#"{"token":"ukr1.AAAA"}"#.into(),
        ),
    )
    .await;
    assert_eq!((st, v["error"].as_str()), (404, Some("resume_disabled")));
}

#[cfg(feature = "sw-encoder")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn rapid_switching_ends_in_the_last_state() {
    let s = server().await;
    let mut hs = Vec::new();
    for i in 0..24 {
        let r = s.remote.clone();
        hs.push(tokio::spawn(async move {
            r.set_enabled(i % 2 == 0, None).await
        }));
    }
    for h in hs {
        h.await.unwrap().unwrap();
    }
    for on in [false, true, false, true] {
        s.remote.set_enabled(on, None).await.unwrap();
        assert_eq!(s.remote.is_on(), on);
        assert_eq!(s.remote.record(false)["enabled"], on);
    }
    let mut d = dial(opts(s.addr, &s.id));
    assert!(d.wait_open().await, "a dial works after the storm");
    assert_eq!(tunnels(&s.rtc).await, 1);
}

#[cfg(feature = "sw-encoder")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn off_through_the_tunnel_answers_first_then_closes_it() {
    let s = server().await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    let mut d = dial(opts(s.addr, &s.id));
    assert!(d.wait_open().await);
    // Not logged in: refused.
    let (st, _, _) = d
        .request(1, "PUT", "/api/remote/settings", br#"{"enabled":false}"#)
        .await;
    assert_eq!(st, 401);
    let (st, _, _) = d
        .request(
            2,
            "POST",
            "/api/login",
            format!(r#"{{"password":"{PW}"}}"#).as_bytes(),
        )
        .await;
    assert_eq!(st, 200);
    // On over the tunnel: already on, nothing changes.
    let (st, _, body) = d
        .request(3, "PUT", "/api/remote/settings", br#"{"enabled":true}"#)
        .await;
    assert_eq!(st, 200);
    let v: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(
        (v["enabled"].clone(), v["via_tunnel"].clone()),
        (true.into(), true.into())
    );
    assert!(v.get("closing_tunnel").is_none());
    // Off over the tunnel: the answer arrives, then the tunnel closes.
    let (st, _, body) = d
        .request(4, "PUT", "/api/remote/settings", br#"{"enabled":false}"#)
        .await;
    assert_eq!(st, 200, "{}", String::from_utf8_lossy(&body));
    let v: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(v["enabled"], false);
    assert_eq!(v["closing_tunnel"], true);
    assert_eq!(v["source"], "runtime");
    assert!(!s.remote.is_on());
    assert!(
        wait_tunnels(&s.rtc, 0, Duration::from_secs(4)).await,
        "the tunnel closes about a second after its answer"
    );
    drop(d);
    assert!(dial_is_ignored(&s, Duration::from_millis(1500)).await);
}

#[cfg(feature = "sw-encoder")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn settings_route_login_and_validation() {
    let s = server().await;
    let (st, _, _) = call(&s.app, get("/api/remote/settings", None)).await;
    assert_eq!(st, 401);
    let (st, _, _) = call(
        &s.app,
        put("/api/remote/settings", None, r#"{"enabled":false}"#),
    )
    .await;
    assert_eq!(st, 401);
    assert!(s.remote.is_on(), "a refused request changes nothing");
    let c = login(&s).await;
    let (st, v, _) = call(&s.app, get("/api/remote/settings", Some(&c))).await;
    assert_eq!(st, 200);
    assert_eq!(v["enabled"], true);
    assert_eq!(v["source"], "config");
    assert_eq!(v["available"], true);
    assert_eq!(v["via_tunnel"], false);
    assert_eq!(v["tunnels"], 0);
    for bad in [
        r#"{"enabled":"yes"}"#,
        r#"{"bogus":1}"#,
        r#"{"resume_days":366}"#,
        r#"{"stun":"sometimes"}"#,
        "not json",
    ] {
        let (st, _, _) = call(&s.app, put("/api/remote/settings", Some(&c), bad)).await;
        assert_eq!(st, 400, "{bad}");
    }
    assert!(s.remote.is_on());
    // resume_days applies at once to new tokens.
    let (st, v, _) = call(
        &s.app,
        put("/api/remote/settings", Some(&c), r#"{"resume_days":7}"#),
    )
    .await;
    assert_eq!((st, v["resume_days"].as_u64()), (200, Some(7)));
    let (st, v, _) = call(
        &s.app,
        post("/api/remote/resume-token", Some(&c), String::new()),
    )
    .await;
    assert_eq!(st, 200);
    let now = super::dial::Clock::unix_ms(&s.clock) / 1000;
    let exp = v["expires"].as_u64().unwrap();
    assert!(exp.abs_diff(now + 7 * 86_400) < 120, "{exp} vs {now}");
    // Off directly; on again; both idempotent.
    for (body, on) in [
        (r#"{"enabled":false}"#, false),
        (r#"{"enabled":false}"#, false),
        (r#"{"enabled":true}"#, true),
        (r#"{"enabled":true}"#, true),
    ] {
        let (st, v, _) = call(&s.app, put("/api/remote/settings", Some(&c), body)).await;
        assert_eq!((st, v["enabled"].as_bool()), (200, Some(on)), "{body}");
        assert!(v.get("closing_tunnel").is_none());
    }
}

#[tokio::test]
async fn switching_on_without_a_key_or_an_engine_is_refused_with_the_reason() {
    use crate::web::AppState;
    let dir = tempdir("nokey");
    let mut cfg = crate::config::Config::default();
    let cheap = argon2::Params::new(256, 1, 1, None).unwrap();
    cfg.auth.password_hash = password::hash(PW, &cheap).unwrap();
    let auth = Auth::with_params(&cfg.auth, None, cheap);
    let store = super::settings::Store::new(None, Arc::new(|_: &std::path::Path| false), &cfg);
    let remote = Remote::setup(&cfg, &dir, None, Default::default(), None, store);
    let ctrl = Control::new(
        Arc::new(crate::hid::MockHid::new()),
        crate::config::Control { paste_delay_ms: 0 },
    );
    let state = AppState {
        remote: Some(remote.clone()),
        ..Default::default()
    };
    let app = crate::web::app_with(auth.clone(), ctrl, &state);
    let (_, _, h) = call(
        &app,
        axum::http::Request::post("/api/login")
            .header("host", "kvm.test")
            .header("content-type", "application/json")
            .body(axum::body::Body::from(format!(r#"{{"password":"{PW}"}}"#)))
            .unwrap(),
    )
    .await;
    let c = h["set-cookie"]
        .to_str()
        .unwrap()
        .split(';')
        .next()
        .unwrap()
        .to_owned();
    let req = |body: &'static str| {
        axum::http::Request::put("/api/remote/settings")
            .header("host", "kvm.test")
            .header("cookie", c.clone())
            .header("content-type", "application/json")
            .body(axum::body::Body::from(body))
            .unwrap()
    };
    let (st, v, _) = call(&app, req(r#"{"enabled":true}"#)).await;
    assert_eq!(st, 409);
    assert_eq!(v["code"], "unavailable");
    assert!(
        v["error"].as_str().unwrap().contains("WebRTC engine"),
        "{v}"
    );
    assert!(!remote.is_on());
    let (st, v, _) = call(&app, req(r#"{"enabled":false}"#)).await;
    assert_eq!((st, v["available"].as_bool()), (200, Some(false)));
    assert!(v["unavailable_reason"].as_str().unwrap().contains("WebRTC"));
    let _ = std::fs::remove_dir_all(&dir);
}

#[cfg(feature = "sw-encoder")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn no_tls_key_is_refused_with_the_reason() {
    let s = server().await;
    let dir = tempdir("nokey2");
    let mut cfg = crate::config::Config::default();
    cfg.remote.enabled = false;
    let store = super::settings::Store::new(None, Arc::new(|_: &std::path::Path| false), &cfg);
    let remote = Remote::setup(
        &cfg,
        &dir,
        Some(s.rtc.clone()),
        Default::default(),
        None,
        store,
    );
    let e = remote.set_enabled(true, None).await.unwrap_err();
    assert!(e.0.contains("no TLS private key"), "{e:?}");
    assert_eq!(remote.record(false)["reason"].as_str(), Some(e.0.as_str()));
    let _ = std::fs::remove_dir_all(&dir);
}

fn tempdir(tag: &str) -> std::path::PathBuf {
    let base = std::env::var_os("TMPDIR").map_or_else(std::env::temp_dir, Into::into);
    let d = base.join(format!(
        "unkvm-remote-{tag}-{}-{}",
        std::process::id(),
        fastrand_u32()
    ));
    std::fs::create_dir_all(&d).unwrap();
    d
}

#[cfg(feature = "sw-encoder")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_switch_is_saved_in_the_config_file_unless_it_is_read_only() {
    let dir = tempdir("persist");
    let path = dir.join("config.toml");
    let original = "# my settings\n[auth]\npassword_hash = \"$argon2id$v=19$keep-me\"\n\n[remote]\nenabled = true # on\n";
    std::fs::write(&path, original).unwrap();
    let ro = Arc::new(AtomicBool::new(false));
    let ro2 = ro.clone();
    let mut cfg = crate::config::Config::default();
    cfg.remote.enabled = true;
    let store = super::settings::Store::new(
        Some(path.clone()),
        Arc::new(move |_: &std::path::Path| ro2.load(Ordering::Relaxed)),
        &cfg,
    );
    let s = server_opts(
        Box::new(crate::video::TestPatternSource::new(64, 64, 30).unwrap()),
        None,
        store,
    )
    .await;
    let c = login(&s).await;
    let load = || crate::config::Config::load(Some(&path)).unwrap();
    // A change stays in memory until it is saved.
    let (st, v, _) = call(
        &s.app,
        put("/api/remote/settings", Some(&c), r#"{"enabled":false}"#),
    )
    .await;
    assert_eq!(st, 200);
    assert_eq!(v["persisted"], false);
    assert_eq!(v["config_enabled"], true);
    assert_eq!(v["source"], "runtime");
    assert_eq!(std::fs::read_to_string(&path).unwrap(), original);
    assert_eq!(super::settings::unsaved(&s.remote, &load()).len(), 1);
    // Writable: saved, the rest of the file kept.
    let saved = super::settings::save(&s.remote, &load()).await;
    assert_eq!(saved, crate::state::Saved::Config);
    let (_, v, _) = call(&s.app, get("/api/remote/settings", Some(&c))).await;
    assert_eq!(v["persisted"], true);
    assert_eq!(v["config_enabled"], false);
    assert_eq!(v["source"], "config");
    let text = std::fs::read_to_string(&path).unwrap();
    assert!(text.contains("enabled = false"), "{text}");
    assert!(
        text.contains("password_hash = \"$argon2id$v=19$keep-me\""),
        "{text}"
    );
    assert!(text.contains("# my settings"), "{text}");
    let parsed: crate::config::Config = toml::from_str(&text).unwrap();
    assert!(!parsed.remote.enabled);
    // Read-only: in force, kept in memory, the file untouched.
    ro.store(true, Ordering::Relaxed);
    let before = std::fs::read_to_string(&path).unwrap();
    let (st, v, _) = call(
        &s.app,
        put("/api/remote/settings", Some(&c), r#"{"enabled":true}"#),
    )
    .await;
    assert_eq!(st, 200);
    assert_eq!(v["enabled"], true);
    assert_eq!(v["persisted"], false);
    assert_eq!(v["source"], "runtime");
    assert_eq!(v["config_enabled"], false);
    let saved = super::settings::save(&s.remote, &load()).await;
    assert_eq!(saved, crate::state::Saved::ReadOnly);
    assert_eq!(std::fs::read_to_string(&path).unwrap(), before);
    let (_, v, _) = call(&s.app, get("/api/remote/settings", Some(&c))).await;
    assert_eq!(
        (v["source"].as_str(), v["persisted"].as_bool()),
        (Some("runtime"), Some(false))
    );
    // Back to what the file says: nothing to save, so nothing is missing.
    let (_, v, _) = call(
        &s.app,
        put("/api/remote/settings", Some(&c), r#"{"enabled":false}"#),
    )
    .await;
    assert_eq!(
        (v["source"].as_str(), v["persisted"].as_bool()),
        (Some("config"), Some(true))
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// Remote access with the NAT module, against a fake router and a fake STUN server: on starts
/// mapping and STUN, off releases the mapping, clears the public addresses and sends nothing more.
#[cfg(feature = "sw-encoder")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn nat_follows_the_switch_and_is_silent_when_off() {
    use crate::nat::{control::FindFn, testutil, NatConfig, NatControl};
    let f = testutil::start(testutil::Fake::with(|s| s.upnp = true)).await;
    let seen: SocketAddr = "203.0.113.7:51000".parse().unwrap();
    let (stun_addr, h, count) = crate::nat::stun::tests::fake_server(seen).await;
    let t = f.target.clone();
    let find: FindFn = Arc::new(move || Some(t.clone()));
    let base = NatConfig {
        stun_servers: vec![stun_addr.to_string()],
        stun_interval_secs: 1,
        ..NatConfig::default()
    };
    let public = super::public::PublicAddrs::default();
    let nat = NatControl::start(
        base,
        false,
        18090,
        0,
        Box::new(|| None),
        Some(public.clone()),
        Some(find),
    )
    .await;
    let s = server_opts(
        Box::new(crate::video::TestPatternSource::new(64, 64, 30).unwrap()),
        Some(nat.clone()),
        super::settings::Store::memory(true),
    )
    .await;
    // Started on (the config says so): mapped and seen.
    let wait = |pred: fn(&crate::nat::NatStatus) -> bool| {
        let n = nat.clone();
        async move {
            let end = Instant::now() + Duration::from_secs(10);
            while Instant::now() < end {
                if pred(&n.handle().status()) {
                    return true;
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            false
        }
    };
    assert!(wait(|s| s.stun.is_some() && !s.mappings.is_empty()).await);
    assert!(!f.state.lock().unwrap().entries.is_empty());
    // NAT's own public list is published separately from the test server's; check its own.
    assert!(public.get().iter().any(|a| a.source == "portmap"));
    // Off: the mapping is removed from the router, the addresses withdrawn, nothing more sent.
    s.remote.set_enabled(false, None).await.unwrap();
    let st = nat.handle().status();
    assert_eq!(st.state, "off");
    assert!(st.public_addrs.is_empty() && st.mappings.is_empty() && st.stun.is_none());
    assert!(
        f.state.lock().unwrap().entries.is_empty(),
        "released as on a clean stop"
    );
    assert!(public.get().is_empty(), "published addresses cleared");
    let (stun_n, ssdp_n, adds, deletes) = {
        let g = f.state.lock().unwrap();
        (
            count.load(Ordering::SeqCst),
            g.ssdp_requests,
            g.adds.len(),
            g.deletes.len(),
        )
    };
    tokio::time::sleep(Duration::from_millis(2500)).await;
    {
        let g = f.state.lock().unwrap();
        assert_eq!(count.load(Ordering::SeqCst), stun_n, "no STUN after off");
        assert_eq!(
            (g.ssdp_requests, g.adds.len(), g.deletes.len()),
            (ssdp_n, adds, deletes),
            "nothing to the router after off"
        );
    }
    // On again, then rapid off/on: ends running with one mapping.
    s.remote.set_enabled(true, None).await.unwrap();
    s.remote.set_enabled(false, None).await.unwrap();
    s.remote.set_enabled(true, None).await.unwrap();
    assert!(wait(|s| s.stun.is_some() && !s.mappings.is_empty()).await);
    // port_mapping off at run time: the mapping is released, STUN goes on.
    nat.set_modes(Some(crate::nat::Mode::Off), None).await;
    assert!(f.state.lock().unwrap().entries.is_empty());
    assert!(wait(|s| s.stun.is_some() && s.mappings.is_empty() && s.state == "running").await);
    nat.shutdown().await;
    h.abort();
}

/// The camera channel: a start needs a login, then chunked frame messages are reassembled,
/// handed to the camera and acked; the state says what the target's host streams.
#[cfg(feature = "sw-encoder")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn camera_frames_through_the_tunnel() {
    let s = server().await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    let mut d = dial(opts(s.addr, &s.id));
    assert!(d.wait_open().await);
    let text = |d: &Dialer, v: &str| assert!(d.write(4, false, v.as_bytes().to_vec()));
    async fn camera_text(d: &mut Dialer, pred: impl Fn(&Value) -> bool) -> Value {
        loop {
            match d.next(Duration::from_secs(8)).await {
                Some(DEvent::Data(4, m)) => {
                    let v: Value = serde_json::from_slice(&m).unwrap();
                    if pred(&v) {
                        return v;
                    }
                }
                Some(_) => {}
                None => panic!("nothing on camera"),
            }
        }
    }
    text(&d, r#"{"start":true}"#);
    let e = camera_text(&mut d, |v| v["type"] == "error").await;
    assert_eq!(e["code"], "login_required");
    let (st, _, _) = d
        .request(
            1,
            "POST",
            "/api/login",
            format!(r#"{{"password":"{PW}"}}"#).as_bytes(),
        )
        .await;
    assert_eq!(st, 200);
    text(&d, r#"{"start":true}"#);
    let st = camera_text(&mut d, |v| v["type"] == "state" && v["streaming"] == true).await;
    assert_eq!(
        (st["width"].as_u64(), st["height"].as_u64()),
        (Some(320), Some(240))
    );
    // Noise makes a JPEG of several chunks.
    let px: Vec<u8> = (0..320 * 240 * 3u32)
        .map(|i| (i.wrapping_mul(2_654_435_761) >> 13) as u8)
        .collect();
    let jpeg = crate::camera::uvc::compress_rgb(&px, 320, 240, 60).unwrap();
    assert!(
        jpeg.len() > super::chunk::MAX_MESSAGE,
        "{} bytes",
        jpeg.len()
    );
    for seq in 1..=5u32 {
        let msg =
            crate::camera::Frame::new(seq, 320, 240, crate::camera::uvc::wall_ms(), &jpeg).data;
        for c in super::chunk::split(seq, &msg, super::chunk::MAX_MESSAGE) {
            assert!(d.write(4, true, c));
        }
        let a = camera_text(&mut d, |v| v.get("ack").is_some()).await;
        assert_eq!(a["ack"], seq);
    }
    let cs = s.camera.status();
    assert_eq!((cs.frames, cs.dropped), (5, 0), "{cs:?}");
    assert!(cs.holder.unwrap().starts_with("tunnel "));
    // Handed to the host at the sink's next tick (acks come when a frame is taken).
    let end = Instant::now() + Duration::from_secs(3);
    while s.camera.status().host.unwrap().frames_sent < 1 {
        assert!(Instant::now() < end, "a frame reached the host");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    // A stop releases the camera.
    text(&d, r#"{"stop":true}"#);
    let end = Instant::now() + Duration::from_secs(2);
    while s.camera.status().holder.is_some() {
        assert!(Instant::now() < end, "released");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// An MCP pairing request is approved through the remote tunnel, the way a phone on another
/// network does it: the approval is an ordinary logged-in API call on the `api` channel.
#[cfg(feature = "sw-encoder")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn mcp_pairing_is_approved_through_the_tunnel() {
    use crate::mcp::hub::LoginState;
    let s = server().await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    let hub = s.mcp.hub().clone();
    let sid = hub
        .create(
            crate::mcp::hub::ClientInfo {
                name: "claude-code".into(),
                version: "2".into(),
            },
            None,
            None,
        )
        .unwrap();
    let Some(LoginState::Pending { code, .. }) = hub.login(&sid) else {
        panic!("no code")
    };
    let mut d = dial(opts(s.addr, &s.id));
    assert!(d.wait_open().await);
    let approve = serde_json::json!({ "code": code, "scopes": ["view"] }).to_string();
    // Not logged in through the tunnel: refused.
    let (st, _, _) = d
        .request(1, "POST", "/api/mcp/pairing/approve", approve.as_bytes())
        .await;
    assert_eq!(st, 401);
    let (st, _, _) = d
        .request(
            2,
            "POST",
            "/api/login",
            format!(r#"{{"password":"{PW}"}}"#).as_bytes(),
        )
        .await;
    assert_eq!(st, 200);
    let (st, _, body) = d.request(3, "GET", "/api/mcp", b"").await;
    assert_eq!(st, 200);
    let v: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(v["pending"][0]["code"], code.as_str());
    let (st, _, body) = d
        .request(4, "POST", "/api/mcp/pairing/approve", approve.as_bytes())
        .await;
    assert_eq!(st, 200, "{}", String::from_utf8_lossy(&body));
    assert!(matches!(
        hub.login_state(&sid),
        Some(LoginState::Authorised(_))
    ));
    // `/mcp` itself is not served through the tunnel.
    let (st, _, _) = d
        .request(
            5,
            "POST",
            "/mcp",
            br#"{"jsonrpc":"2.0","id":1,"method":"ping"}"#,
        )
        .await;
    assert_ne!(st, 200);
}
