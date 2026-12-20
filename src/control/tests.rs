// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Ahmet OZER

//! Integration tests: a real server on an ephemeral port, a real WebSocket
//! client, logged in through the real auth guard.

use super::codec::{encode, ClientMsg};
use super::*;
use crate::auth;
use crate::hid::{HidState, MockHid};
use axum::{body::Body, extract::connect_info::MockConnectInfo, http::Request};
use futures_util::{SinkExt, StreamExt};
use std::net::SocketAddr;
use std::sync::Mutex;
use std::time::Instant;
use tokio::sync::watch;
use tokio::task::JoinHandle;
use tokio_tungstenite::tungstenite::{client::IntoClientRequest, Message as WsMsg};
use tower::ServiceExt;

const PW: &str = "correct horse battery";

/// Wraps another backend: timestamps every call and can be slowed down.
struct Probe {
    inner: Arc<MockHid>,
    delay: Duration,
    at: Mutex<Vec<(HidEvent, Instant)>>,
}

impl Probe {
    fn new(delay: Duration) -> Arc<Self> {
        Arc::new(Self {
            inner: Arc::new(MockHid::new()),
            delay,
            at: Mutex::new(vec![]),
        })
    }
    fn note(&self, e: HidEvent) {
        self.at.lock().unwrap().push((e, Instant::now()));
        std::thread::sleep(self.delay);
    }
    fn events(&self) -> Vec<HidEvent> {
        self.at.lock().unwrap().iter().map(|x| x.0).collect()
    }
}

impl HidBackend for Probe {
    fn key(&self, key: Key, down: bool) {
        self.note(HidEvent::Key { key, down });
        self.inner.key(key, down)
    }
    fn mouse_button(&self, button: MouseButton, down: bool) {
        self.note(HidEvent::MouseButton { button, down });
        self.inner.mouse_button(button, down)
    }
    fn mouse_abs(&self, x: i16, y: i16) {
        self.note(HidEvent::MouseAbs { x, y });
        self.inner.mouse_abs(x, y)
    }
    fn mouse_rel(&self, dx: i8, dy: i8) {
        self.note(HidEvent::MouseRel { dx, dy });
        self.inner.mouse_rel(dx, dy)
    }
    fn wheel(&self, dy: i8) {
        self.note(HidEvent::Wheel { dy });
        self.inner.wheel(dy)
    }
    fn clear(&self) {
        self.note(HidEvent::Clear);
        self.inner.clear()
    }
    fn state(&self) -> watch::Receiver<HidState> {
        self.inner.state()
    }
}

struct Server {
    addr: SocketAddr,
    cookie: String,
    ctrl: Control,
    app: Router,
    task: JoinHandle<()>,
}

impl Drop for Server {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn start(hid: Arc<dyn HidBackend>) -> Server {
    let cfg = config::Auth {
        password_hash: auth::password::hash(PW, &auth::password::params()).unwrap(),
        ..Default::default()
    };
    let a = auth::Auth::new(&cfg, None);
    let ctrl = Control::new(hid, config::Control { paste_delay_ms: 0 });
    let app = crate::web::app(a, ctrl.clone());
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
        ctrl,
        app,
        task,
    }
}

type Ws =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

impl Server {
    async fn connect(&self) -> Ws {
        let mut req = format!("ws://{}/api/control", self.addr)
            .into_client_request()
            .unwrap();
        let h = req.headers_mut();
        h.insert("cookie", self.cookie.parse().unwrap());
        h.insert("origin", format!("http://{}", self.addr).parse().unwrap());
        let (ws, _) = tokio_tungstenite::connect_async(req).await.unwrap();
        ws
    }
}

async fn recv_json(ws: &mut Ws) -> Value {
    loop {
        let m = tokio::time::timeout(Duration::from_secs(5), ws.next())
            .await
            .expect("timeout waiting for server message")
            .expect("socket closed")
            .unwrap();
        if let WsMsg::Text(t) = m {
            return serde_json::from_str(&t).unwrap();
        }
    }
}

async fn recv_type(ws: &mut Ws, ty: &str) -> Value {
    loop {
        let v = recv_json(ws).await;
        if v["type"] == ty {
            return v;
        }
    }
}

async fn send_msg(ws: &mut Ws, m: &ClientMsg) {
    ws.send(WsMsg::Binary(encode(m).into())).await.unwrap();
}

async fn wait_for(what: &str, mut f: impl FnMut() -> bool) {
    for _ in 0..1000 {
        if f() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    panic!("timed out waiting for {what}");
}

fn key(n: &str) -> Key {
    Key::from_web_name(n).unwrap()
}

#[tokio::test]
async fn initial_state_messages() {
    let hid = Arc::new(MockHid::new());
    let s = start(hid).await;
    let mut ws = s.connect().await;
    let a = recv_json(&mut ws).await;
    assert_eq!(a["type"], "hid");
    assert_eq!(a["online"], true);
    assert_eq!(a["leds"]["num"], false);
    assert_eq!(a["mouse_absolute"], true);
    let st = recv_json(&mut ws).await;
    assert_eq!(st["type"], "hid_stats");
    assert_eq!(st["can_reset"], false);
    assert_eq!(st["events_sent"], 0);
    assert_eq!(st["errors"]["timeout"], 0);
    let v = recv_json(&mut ws).await;
    assert_eq!(v["type"], "video");
    assert_eq!(v["source"], "none");
    assert_eq!(v["signal"], "idle");
    let c = recv_json(&mut ws).await;
    assert_eq!(
        (c["type"].as_str(), c["count"].as_u64()),
        (Some("clients"), Some(1))
    );
}

#[tokio::test]
async fn every_message_type_reaches_the_backend() {
    let hid = Probe::new(Duration::ZERO);
    let s = start(hid.clone()).await;
    let mut ws = s.connect().await;
    let a = key("KeyA");
    for m in [
        ClientMsg::Key { key: a, down: true },
        ClientMsg::Button {
            button: MouseButton::Right,
            down: true,
        },
        ClientMsg::Abs { x: -1234, y: 4321 },
        ClientMsg::Key {
            key: a,
            down: false,
        },
        ClientMsg::Rel(vec![(5, -6)]),
        ClientMsg::Wheel(-2),
        ClientMsg::Button {
            button: MouseButton::Right,
            down: false,
        },
    ] {
        send_msg(&mut ws, &m).await;
    }
    wait_for("events", || hid.events().len() >= 7).await;
    assert_eq!(
        hid.events(),
        vec![
            HidEvent::Key { key: a, down: true },
            HidEvent::MouseButton {
                button: MouseButton::Right,
                down: true
            },
            HidEvent::MouseAbs { x: -1234, y: 4321 },
            HidEvent::Key {
                key: a,
                down: false
            },
            HidEvent::MouseRel { dx: 5, dy: -6 },
            HidEvent::Wheel { dy: -2 },
            HidEvent::MouseButton {
                button: MouseButton::Right,
                down: false
            },
        ]
    );
}

#[tokio::test]
async fn ping_is_echoed() {
    let s = start(Arc::new(MockHid::new())).await;
    let mut ws = s.connect().await;
    send_msg(&mut ws, &ClientMsg::Ping(1_700_000_000_123)).await;
    let p = recv_type(&mut ws, "pong").await;
    assert_eq!(p["t"].as_u64(), Some(1_700_000_000_123));
}

#[tokio::test]
async fn malformed_messages_are_ignored_and_the_socket_stays_open() {
    let hid = Probe::new(Duration::ZERO);
    let s = start(hid.clone()).await;
    let mut ws = s.connect().await;
    for bad in [
        vec![],
        vec![0],
        vec![99, 1, 2],
        vec![1, 255, 1],
        vec![1, 0],
        vec![3, 1],
        vec![2, 9, 1],
    ] {
        ws.send(WsMsg::Binary(bad.into())).await.unwrap();
    }
    ws.send(WsMsg::Text("{\"hello\":1}".into())).await.unwrap();
    let a = key("KeyB");
    send_msg(&mut ws, &ClientMsg::Key { key: a, down: true }).await;
    send_msg(&mut ws, &ClientMsg::Ping(7)).await;
    recv_type(&mut ws, "pong").await;
    wait_for("key", || !hid.events().is_empty()).await;
    assert_eq!(hid.events()[0], HidEvent::Key { key: a, down: true });
}

#[tokio::test]
async fn burst_of_1000_moves_against_a_slow_backend() {
    // The probe does not coalesce and takes 2 ms per call: 1000 calls would take 2 s.
    let hid = Probe::new(Duration::from_millis(2));
    let s = start(hid.clone()).await;
    let mut ws = s.connect().await;
    let t0 = Instant::now();
    for i in 0..1000i16 {
        send_msg(&mut ws, &ClientMsg::Abs { x: i, y: -i }).await;
    }
    send_msg(&mut ws, &ClientMsg::Ping(1)).await;
    recv_type(&mut ws, "pong").await;
    let sent_in = t0.elapsed();
    wait_for("last position", || {
        hid.events().last() == Some(&HidEvent::MouseAbs { x: 999, y: -999 })
    })
    .await;
    let n = hid.events().len();
    println!("burst: 1000 moves sent in {sent_in:?}, backend saw {n} calls");
    assert!(n < 600, "backend saw {n} moves");
}

#[tokio::test]
async fn keys_held_when_the_socket_drops_are_released() {
    let hid = Probe::new(Duration::ZERO);
    let s = start(hid.clone()).await;
    let mut ws = s.connect().await;
    let (a, c) = (key("KeyA"), key("ControlLeft"));
    send_msg(&mut ws, &ClientMsg::Key { key: a, down: true }).await;
    send_msg(&mut ws, &ClientMsg::Key { key: c, down: true }).await;
    send_msg(
        &mut ws,
        &ClientMsg::Key {
            key: c,
            down: false,
        },
    )
    .await;
    send_msg(
        &mut ws,
        &ClientMsg::Button {
            button: MouseButton::Left,
            down: true,
        },
    )
    .await;
    wait_for("presses", || hid.events().len() >= 4).await;
    drop(ws); // no close handshake
    wait_for("release", || hid.events().len() >= 7).await;
    let ev = hid.events();
    assert!(ev.contains(&HidEvent::Key {
        key: a,
        down: false
    }));
    assert!(ev.contains(&HidEvent::MouseButton {
        button: MouseButton::Left,
        down: false
    }));
    // Control was already released: exactly one release for it.
    assert_eq!(
        ev.iter()
            .filter(|e| **e
                == HidEvent::Key {
                    key: c,
                    down: false
                })
            .count(),
        1
    );
    assert_eq!(ev.last(), Some(&HidEvent::Clear));
    wait_for("client count", || s.ctrl.clients() == 0).await;
}

#[tokio::test]
async fn release_all_releases_this_clients_keys_only() {
    let hid = Probe::new(Duration::ZERO);
    let s = start(hid.clone()).await;
    let mut ws1 = s.connect().await;
    let mut ws2 = s.connect().await;
    let (a, b) = (key("KeyA"), key("KeyB"));
    send_msg(&mut ws1, &ClientMsg::Key { key: a, down: true }).await;
    send_msg(&mut ws2, &ClientMsg::Key { key: b, down: true }).await;
    wait_for("presses", || hid.events().len() >= 2).await;
    send_msg(&mut ws1, &ClientMsg::ReleaseAll).await;
    wait_for("release", || hid.events().len() >= 3).await;
    assert_eq!(
        hid.events()[2],
        HidEvent::Key {
            key: a,
            down: false
        }
    );
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(hid.events().len(), 3);
    // Closing one of two clients does not clear the device.
    drop(ws1);
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(!hid.events().contains(&HidEvent::Clear));
}

#[tokio::test]
async fn state_changes_are_pushed() {
    let hid = Arc::new(MockHid::new());
    let s = start(hid.clone()).await;
    let mut ws = s.connect().await;
    let mut ws2 = s.connect().await;
    recv_type(&mut ws, "clients").await;
    // The first socket hears about the second.
    let mut n = 0;
    while n < 2 {
        n = recv_type(&mut ws, "clients").await["count"]
            .as_u64()
            .unwrap();
    }
    let mut st = hid.state().borrow().clone();
    st.leds.caps = true;
    st.mouse_absolute = false;
    hid.set_state(st);
    let h = loop {
        let h = recv_type(&mut ws, "hid").await;
        if h["leds"]["caps"] == true {
            break h;
        }
    };
    assert_eq!(h["mouse_absolute"], false);
    s.ctrl.set_video(VideoState {
        source: "test".into(),
        signal: VideoSignal::Ok,
        width: 1280,
        height: 720,
        still_s: 25,
        encoder_error: Some(
            "H.264 encoder /dev/video11: start streaming: No such process (os error 3)".into(),
        ),
    });
    let v = loop {
        let v = recv_type(&mut ws2, "video").await;
        if v["source"] == "test" {
            break v;
        }
    };
    assert_eq!(
        (
            v["signal"].as_str(),
            v["width"].as_u64(),
            v["still_s"].as_u64()
        ),
        (Some("ok"), Some(1280), Some(25))
    );
    assert!(v["encoder_error"].as_str().unwrap().contains("os error 3"));
}

#[tokio::test]
async fn unauthenticated_and_cross_origin_upgrades_are_refused() {
    let s = start(Arc::new(MockHid::new())).await;
    let url = format!("ws://{}/api/control", s.addr);
    let r = tokio_tungstenite::connect_async(url.clone()).await;
    assert!(r.is_err());
    let mut req = url.into_client_request().unwrap();
    req.headers_mut()
        .insert("cookie", s.cookie.parse().unwrap());
    req.headers_mut()
        .insert("origin", "http://evil.example".parse().unwrap());
    assert!(tokio_tungstenite::connect_async(req).await.is_err());
}

#[tokio::test]
async fn logout_closes_the_socket_and_releases_keys() {
    let hid = Probe::new(Duration::ZERO);
    let s = start(hid.clone()).await;
    let mut ws = s.connect().await;
    let a = key("KeyA");
    send_msg(&mut ws, &ClientMsg::Key { key: a, down: true }).await;
    wait_for("press", || !hid.events().is_empty()).await;
    let r = s
        .app
        .clone()
        .layer(MockConnectInfo(SocketAddr::from(([192, 0, 2, 7], 5555))))
        .oneshot(
            Request::post("/api/logout")
                .header("host", "kvm.test")
                .header("cookie", &s.cookie)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert!(r.status().is_success(), "{}", r.status());
    wait_for("release", || {
        hid.events().contains(&HidEvent::Key {
            key: a,
            down: false,
        })
    })
    .await;
    // The server end is gone: the stream ends.
    let end = tokio::time::timeout(Duration::from_secs(5), async {
        while let Some(m) = ws.next().await {
            if m.is_err() {
                break;
            }
        }
    })
    .await;
    assert!(end.is_ok());
}

#[tokio::test]
async fn keymap_matches_wire_ids() {
    let s = start(Arc::new(MockHid::new())).await;
    let r = s
        .app
        .clone()
        .layer(MockConnectInfo(SocketAddr::from(([192, 0, 2, 7], 5555))))
        .oneshot(
            Request::get("/api/keymap")
                .header("host", "kvm.test")
                .header("cookie", &s.cookie)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    use http_body_util::BodyExt;
    let b = r.into_body().collect().await.unwrap().to_bytes();
    let v: Value = serde_json::from_slice(&b).unwrap();
    let keys = v["keys"].as_array().unwrap();
    assert_eq!(keys.len(), Key::all().count());
    for (i, k) in Key::all().enumerate() {
        assert_eq!(keys[i], k.web_name());
        assert_eq!(k.id() as usize, i);
    }
}

async fn post_paste(s: &Server, uri: &str, body: &str) -> (u16, Value) {
    use http_body_util::BodyExt;
    let r = s
        .app
        .clone()
        .layer(MockConnectInfo(SocketAddr::from(([192, 0, 2, 7], 5555))))
        .oneshot(
            Request::post(uri)
                .header("host", "kvm.test")
                .header("cookie", &s.cookie)
                .body(Body::from(body.to_owned()))
                .unwrap(),
        )
        .await
        .unwrap();
    let st = r.status().as_u16();
    let b = r.into_body().collect().await.unwrap().to_bytes();
    (st, serde_json::from_slice(&b).unwrap_or(Value::Null))
}

#[tokio::test]
async fn paste_types_us_text() {
    let hid = Probe::new(Duration::ZERO);
    let s = start(hid.clone()).await;
    let (st, v) = post_paste(&s, "/api/hid/paste", "aB\u{e9}\r\n").await;
    assert_eq!(st, 200);
    assert_eq!(
        (v["typed"].as_u64(), v["skipped"].as_u64()),
        (Some(3), Some(1))
    );
    let (a, b, sh, en) = (key("KeyA"), key("KeyB"), key("ShiftLeft"), key("Enter"));
    let d = |key, down| HidEvent::Key { key, down };
    assert_eq!(
        hid.events(),
        vec![
            d(a, true),
            d(a, false),
            d(sh, true),
            d(b, true),
            d(b, false),
            d(sh, false),
            d(en, true),
            d(en, false),
        ]
    );
}

#[tokio::test]
async fn paste_honours_delay() {
    let hid = Probe::new(Duration::ZERO);
    let s = start(hid.clone()).await;
    let t0 = Instant::now();
    let (st, v) = post_paste(&s, "/api/hid/paste?delay_ms=20", "abc").await;
    assert_eq!(st, 200);
    assert_eq!(v["typed"], 3);
    // 3 keys, two sleeps each.
    assert!(
        t0.elapsed() >= Duration::from_millis(120),
        "{:?}",
        t0.elapsed()
    );
}

#[tokio::test]
async fn paste_needs_login() {
    let s = start(Arc::new(MockHid::new())).await;
    let r = s
        .app
        .clone()
        .layer(MockConnectInfo(SocketAddr::from(([192, 0, 2, 7], 5555))))
        .oneshot(
            Request::post("/api/hid/paste")
                .header("host", "kvm.test")
                .body(Body::from("x"))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(r.status(), 401);
}

#[tokio::test]
async fn round_trip_to_backend_is_under_1ms() {
    let hid = Probe::new(Duration::ZERO);
    let s = start(hid.clone()).await;
    let mut ws = s.connect().await;
    let mut lat = vec![];
    // Alternate wheel direction so nothing merges; 4 = skip warm-up.
    for i in 0..204 {
        let before = hid.events().len();
        let t0 = Instant::now();
        send_msg(&mut ws, &ClientMsg::Wheel(if i % 2 == 0 { 1 } else { -1 })).await;
        let at = loop {
            if let Some(x) = hid.at.lock().unwrap().get(before) {
                break x.1;
            }
            tokio::task::yield_now().await;
        };
        if i >= 4 {
            lat.push(at.saturating_duration_since(t0));
        }
    }
    lat.sort();
    let p50 = lat[lat.len() / 2];
    let p99 = lat[lat.len() * 99 / 100];
    println!(
        "round trip client send -> backend call over loopback: min {:?} p50 {:?} p99 {:?} max {:?}",
        lat[0],
        p50,
        p99,
        lat[lat.len() - 1]
    );
    assert!(p50 < Duration::from_millis(1), "p50 {p50:?}");
}

/// The bytes the web UI's encoders produce (web/src/lib/input/*.test.ts assert the same vectors),
/// sent raw through the real socket, then the tab closes with Ctrl still held.
#[tokio::test]
async fn web_ui_encoded_bytes_reach_the_backend() {
    let hid = Probe::new(Duration::ZERO);
    let s = start(hid.clone()).await;
    let mut ws = s.connect().await;
    let id = |n: &str| key(n).id();
    let raw: Vec<Vec<u8>> = vec![
        vec![3, 0, 0, 0, 0],          // absolute, centre of the picture
        vec![2, 0, 1],                // left down (tap)
        vec![2, 0, 0],                // left up
        vec![3, 0x80, 0, 0x7f, 0xff], // top-left x, bottom y
        vec![2, 1, 1],                // right down (two-finger tap)
        vec![2, 1, 0],
        vec![4, 127, 0x9c, 73, 0], // relative: 200 right as two steps, 100 up as one
        vec![5, 0xfe],             // wheel -2
        vec![1, id("ControlLeft"), 1],
        vec![1, id("KeyC"), 1],
        vec![1, id("KeyC"), 0],
        vec![1, id("ControlLeft"), 0],
        vec![1, id("AltLeft"), 1], // still held when the tab closes
    ];
    for m in raw {
        ws.send(WsMsg::Binary(m.into())).await.unwrap();
    }
    wait_for("events", || hid.events().len() >= 14).await;
    let ev = hid.events();
    assert_eq!(
        &ev[..14],
        &[
            HidEvent::MouseAbs { x: 0, y: 0 },
            HidEvent::MouseButton {
                button: MouseButton::Left,
                down: true
            },
            HidEvent::MouseButton {
                button: MouseButton::Left,
                down: false
            },
            HidEvent::MouseAbs {
                x: -32768,
                y: 32767
            },
            HidEvent::MouseButton {
                button: MouseButton::Right,
                down: true
            },
            HidEvent::MouseButton {
                button: MouseButton::Right,
                down: false
            },
            HidEvent::MouseRel { dx: 127, dy: -100 },
            HidEvent::MouseRel { dx: 73, dy: 0 },
            HidEvent::Wheel { dy: -2 },
            HidEvent::Key {
                key: key("ControlLeft"),
                down: true
            },
            HidEvent::Key {
                key: key("KeyC"),
                down: true
            },
            HidEvent::Key {
                key: key("KeyC"),
                down: false
            },
            HidEvent::Key {
                key: key("ControlLeft"),
                down: false
            },
            HidEvent::Key {
                key: key("AltLeft"),
                down: true
            },
        ]
    );
    drop(ws);
    wait_for("release on close", || {
        hid.events().contains(&HidEvent::Key {
            key: key("AltLeft"),
            down: false,
        })
    })
    .await;
}

async fn post_log(s: &Server, cookie: Option<&str>, body: &str) -> u16 {
    let mut b = Request::post("/api/client-log")
        .header("host", "kvm.test")
        .header("content-type", "application/json")
        .header("user-agent", "TestAgent/1.0");
    if let Some(c) = cookie {
        b = b.header("cookie", c);
    }
    s.app
        .clone()
        .layer(MockConnectInfo(SocketAddr::from(([192, 0, 2, 7], 5555))))
        .oneshot(b.body(Body::from(body.to_owned())).unwrap())
        .await
        .unwrap()
        .status()
        .as_u16()
}

#[tokio::test]
async fn client_log_needs_login_and_accepts_reports() {
    let s = start(Arc::new(MockHid::new())).await;
    let body =
        json!({ "kind": "input-attach", "message": "TypeError: x is not a function" }).to_string();
    assert_eq!(post_log(&s, None, &body).await, 401);
    assert_eq!(post_log(&s, Some(&s.cookie), &body).await, 204);
    // Not the expected shape: rejected by the JSON extractor, nothing logged.
    assert_eq!(post_log(&s, Some(&s.cookie), "not json").await, 400);
    // Over the body limit.
    let big = json!({ "kind": "touch", "message": "x".repeat(5000) }).to_string();
    assert_eq!(post_log(&s, Some(&s.cookie), &big).await, 413);
}

/// A backend whose reset answers with `result` after `delay` (or is refused with `refuse`),
/// counting the calls and keeping the levels; `by` as its stats say.
struct Resettable {
    inner: MockHid,
    result: Result<String, crate::hid::ResetError>,
    refuse: Option<crate::hid::ResetError>,
    by: Option<String>,
    delay: Duration,
    calls: std::sync::atomic::AtomicU32,
    levels: std::sync::Mutex<Vec<crate::hid::ResetLevel>>,
}

impl Resettable {
    fn new(result: Result<String, crate::hid::ResetError>, delay: Duration) -> Arc<Self> {
        Arc::new(Self {
            inner: MockHid::new(),
            result,
            refuse: None,
            by: None,
            delay,
            calls: Default::default(),
            levels: Default::default(),
        })
    }
    fn helper(
        result: Result<String, crate::hid::ResetError>,
        refuse: Option<crate::hid::ResetError>,
    ) -> Arc<Self> {
        Arc::new(Self {
            inner: MockHid::new(),
            result,
            refuse,
            by: Some("helper".into()),
            delay: Duration::ZERO,
            calls: Default::default(),
            levels: Default::default(),
        })
    }
}

impl HidBackend for Resettable {
    fn key(&self, key: Key, down: bool) {
        self.inner.key(key, down)
    }
    fn mouse_button(&self, button: MouseButton, down: bool) {
        self.inner.mouse_button(button, down)
    }
    fn mouse_abs(&self, x: i16, y: i16) {
        self.inner.mouse_abs(x, y)
    }
    fn mouse_rel(&self, dx: i8, dy: i8) {
        self.inner.mouse_rel(dx, dy)
    }
    fn wheel(&self, dy: i8) {
        self.inner.wheel(dy)
    }
    fn clear(&self) {
        self.inner.clear()
    }
    fn state(&self) -> watch::Receiver<HidState> {
        self.inner.state()
    }
    fn stats(&self) -> crate::hid::HidStats {
        crate::hid::HidStats {
            reset_by: self.by.clone(),
            ..Default::default()
        }
    }
    fn reset(
        &self,
        level: crate::hid::ResetLevel,
    ) -> Result<crate::hid::ResetDone, crate::hid::ResetError> {
        self.calls
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        self.levels.lock().unwrap().push(level);
        if let Some(e) = &self.refuse {
            return Err(e.clone());
        }
        let (tx, rx) = tokio::sync::oneshot::channel();
        let (r, d) = (self.result.clone(), self.delay);
        tokio::spawn(async move {
            tokio::time::sleep(d).await;
            let _ = tx.send(r);
        });
        Ok(rx)
    }
}

#[tokio::test]
async fn reset_without_a_reset_line_is_a_clear_error() {
    let s = start(Arc::new(MockHid::new())).await;
    let (st, v) = post_paste(&s, "/api/hid/reset", "").await;
    assert_eq!(st, 409);
    assert_eq!(v["ok"], false);
    assert_eq!(v["code"], "unsupported");
    assert!(v["error"].as_str().unwrap().contains("mock"), "{v}");
    let (st, v) = post_paste(&s, "/api/hid/reset", "").await;
    assert_eq!(st, 409, "a refusal does not count for the rate limit: {v}");
}

#[tokio::test]
async fn reset_reports_success_and_is_rate_limited() {
    let hid = Resettable::new(Ok("pulsed".into()), Duration::from_millis(20));
    let s = start(hid.clone()).await;
    let (st, v) = post_paste(&s, "/api/hid/reset", "").await;
    assert_eq!(st, 200, "{v}");
    assert_eq!(v["ok"], true);
    assert_eq!(v["by"], "local");
    assert_eq!(v["level"], "reset");
    assert_eq!(v["message"], "pulsed");
    assert_eq!(v["state"]["online"], true);
    assert!(v["took_ms"].as_u64().unwrap() >= 20);
    let (st, v) = post_paste(&s, "/api/hid/reset", "").await;
    assert_eq!(st, 429, "{v}");
    assert_eq!(v["code"], "rate_limited");
    assert!((1..=3).contains(&v["retry_after"].as_u64().unwrap()));
    assert_eq!(
        hid.calls.load(std::sync::atomic::Ordering::Relaxed),
        1,
        "a refused request does not reach the backend"
    );
}

#[tokio::test]
async fn reset_failure_is_reported() {
    let hid = Resettable::new(
        Err(crate::hid::ResetError::Failed("reset line: EBUSY".into())),
        Duration::ZERO,
    );
    let s = start(hid).await;
    let (st, v) = post_paste(&s, "/api/hid/reset", "").await;
    assert_eq!(st, 502);
    assert_eq!(v["code"], "failed");
    assert!(v["error"].as_str().unwrap().contains("EBUSY"));
}

#[tokio::test]
async fn concurrent_reset_is_refused() {
    let hid = Resettable::new(Ok("pulsed".into()), Duration::from_millis(300));
    let s = start(hid).await;
    let (a, b) = tokio::join!(post_paste(&s, "/api/hid/reset", ""), async {
        tokio::time::sleep(Duration::from_millis(50)).await;
        post_paste(&s, "/api/hid/reset", "").await
    });
    assert_eq!(a.0, 200);
    assert_eq!(b.0, 409);
    assert_eq!(b.1["code"], "busy");
}

#[tokio::test]
async fn reset_by_the_helper_says_so_and_takes_the_level() {
    let hid = Resettable::helper(Ok("released every key and button".into()), None);
    let s = start(hid.clone()).await;
    let (st, v) = post_paste(&s, "/api/hid/reset", r#"{"level":"replug"}"#).await;
    assert_eq!(st, 200, "{v}");
    assert_eq!(v["by"], "helper");
    assert_eq!(v["level"], "replug");
    assert_eq!(v["message"], "released every key and button");
    assert_eq!(
        *hid.levels.lock().unwrap(),
        vec![crate::hid::ResetLevel::Replug]
    );
    let (st, v) = post_paste(&s, "/api/hid/reset", r#"{"level":"reboot"}"#).await;
    assert_eq!(st, 400, "{v}");
}

#[tokio::test]
async fn reset_with_the_helper_away_or_too_old_is_refused_at_once() {
    use crate::hid::ResetError;
    let s = start(Resettable::helper(
        Ok(String::new()),
        Some(ResetError::HelperNotConnected),
    ))
    .await;
    let (st, v) = post_paste(&s, "/api/hid/reset", "").await;
    assert_eq!(st, 503, "{v}");
    assert_eq!(v["code"], "helper_not_connected");
    assert_eq!(v["by"], "helper");
    assert!(v["error"].as_str().unwrap().contains("not connected"));
    let old = ResetError::HelperUnsupported("The USB helper runs unkvm 0.0.9".into());
    let s = start(Resettable::helper(Ok(String::new()), Some(old))).await;
    let (st, v) = post_paste(&s, "/api/hid/reset", "").await;
    assert_eq!(st, 409, "{v}");
    assert_eq!(v["code"], "helper_unsupported");
    // A refused reset of the helper (camera on its gadget) is a 409 with its reason.
    let s = start(Resettable::helper(
        Err(ResetError::Refused("Re-plug USB is off".into())),
        None,
    ))
    .await;
    let (st, v) = post_paste(&s, "/api/hid/reset", r#"{"level":"replug"}"#).await;
    assert_eq!(st, 409, "{v}");
    assert_eq!(v["code"], "refused");
}

#[tokio::test]
async fn reset_needs_login() {
    let s = start(Arc::new(MockHid::new())).await;
    let r = s
        .app
        .clone()
        .layer(MockConnectInfo(SocketAddr::from(([192, 0, 2, 7], 5555))))
        .oneshot(
            Request::post("/api/hid/reset")
                .header("host", "kvm.test")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(r.status(), 401);
}

#[test]
fn reset_gate_limits_rate_and_concurrency() {
    let t0 = Instant::now();
    let mut g = ResetGate::new(Duration::from_secs(3));
    assert_eq!(g.try_start(t0), Ok(None));
    assert_eq!(g.try_start(t0), Err(GateRefusal::Running));
    g.finish();
    assert_eq!(
        g.try_start(t0 + Duration::from_secs(1)),
        Err(GateRefusal::TooSoon(Duration::from_secs(2)))
    );
    assert_eq!(g.try_start(t0 + Duration::from_secs(3)), Ok(Some(t0)));
    g.undo(Some(t0));
    assert_eq!(
        g.try_start(t0 + Duration::from_secs(3)),
        Ok(Some(t0)),
        "undone start does not count"
    );
}

#[tokio::test]
async fn hid_stats_are_pushed_when_they_change() {
    let hid = Arc::new(MockHid::new());
    let s = start(hid.clone()).await;
    let mut ws = s.connect().await;
    let first = recv_type(&mut ws, "hid_stats").await;
    assert_eq!(first["events_sent"], 0);
    send_msg(&mut ws, &ClientMsg::Wheel(1)).await;
    let next = recv_type(&mut ws, "hid_stats").await;
    assert_eq!(next["events_sent"], 1);
}

// ---- input_stats and the wake action ----

#[tokio::test]
async fn input_stats_count_what_this_socket_sent() {
    let s = start(Arc::new(MockHid::new())).await;
    let mut ws = s.connect().await;
    let z = recv_type(&mut ws, "input_stats").await;
    assert_eq!(
        (
            z["keys"].as_u64(),
            z["moves"].as_u64(),
            z["last_key_age_ms"].is_null()
        ),
        (Some(0), Some(0), true)
    );
    let a = key("KeyA");
    for m in [
        ClientMsg::Abs { x: 1, y: 2 },
        ClientMsg::Abs { x: 3, y: 4 },
        ClientMsg::Button {
            button: MouseButton::Left,
            down: true,
        },
        ClientMsg::Button {
            button: MouseButton::Left,
            down: false,
        },
        ClientMsg::Wheel(1),
        ClientMsg::Key { key: a, down: true },
        ClientMsg::Key {
            key: a,
            down: false,
        },
    ] {
        send_msg(&mut ws, &m).await;
    }
    let v = loop {
        let v = recv_type(&mut ws, "input_stats").await;
        if v["keys"] == 2 {
            break v;
        }
    };
    assert_eq!(v["key_presses"], 1);
    assert_eq!(v["moves"], 2);
    assert_eq!(v["buttons"], 2);
    assert_eq!(v["wheel"], 1);
    assert!(v["last_key_age_ms"].as_u64().unwrap() < 5000);
    assert!(v["last_input_age_ms"].as_u64().unwrap() <= v["last_key_age_ms"].as_u64().unwrap() + 1);
    // A second browser has its own counters.
    let mut other = s.connect().await;
    let o = recv_type(&mut other, "input_stats").await;
    assert_eq!(o["keys"], 0);
}

/// Wraps a [`MockHid`] and answers the way the MCU backend would, in one of three ways.
struct Scripted {
    inner: MockHid,
    mode: Mutex<&'static str>,
}
impl Scripted {
    fn new(mode: &'static str) -> Arc<Self> {
        Arc::new(Self {
            inner: MockHid::new(),
            mode: Mutex::new(mode),
        })
    }
}
impl HidBackend for Scripted {
    fn key(&self, key: Key, down: bool) {
        self.inner.key(key, down)
    }
    fn mouse_button(&self, button: MouseButton, down: bool) {
        self.inner.mouse_button(button, down)
    }
    fn mouse_abs(&self, x: i16, y: i16) {
        self.inner.mouse_abs(x, y)
    }
    fn mouse_rel(&self, dx: i8, dy: i8) {
        self.inner.mouse_rel(dx, dy)
    }
    fn wheel(&self, dy: i8) {
        self.inner.wheel(dy)
    }
    fn clear(&self) {
        self.inner.clear()
    }
    fn state(&self) -> watch::Receiver<HidState> {
        self.inner.state()
    }
    fn stats(&self) -> crate::hid::HidStats {
        let mut s = self.inner.stats();
        match *self.mode.lock().unwrap() {
            "no_ack" => s.ok_replies = 0,
            "error" => {
                s.ok_replies = 0;
                s.error_replies = s.events_sent;
            }
            _ => {}
        }
        s
    }
}

fn direct(hid: Arc<dyn HidBackend>) -> Control {
    Control::new(hid, config::Control { paste_delay_ms: 0 })
}

async fn run_wake(c: &Control, now: Instant) -> (u16, Value) {
    let (st, v) = wake::run(&c.0, now).await;
    (st.as_u16(), v)
}

fn shift() -> Key {
    key("ShiftLeft")
}

#[tokio::test(start_paused = true)]
async fn wake_sends_shift_tap_and_a_nudge_that_returns_absolute() {
    let hid = Scripted::new("ack");
    let c = direct(hid.clone());
    *c.0.last_abs.lock().unwrap() = Some((100, -50));
    let (st, v) = run_wake(&c, Instant::now()).await;
    assert_eq!(st, 200, "{v}");
    assert_eq!(
        (v["ok"].as_bool(), v["code"].as_str()),
        (Some(true), Some("target_online"))
    );
    assert_eq!(v["acknowledged"], true);
    assert_eq!(
        hid.inner.events(),
        vec![
            HidEvent::MouseAbs { x: 101, y: -50 },
            HidEvent::Key {
                key: shift(),
                down: true
            },
            HidEvent::Key {
                key: shift(),
                down: false
            },
            HidEvent::MouseAbs { x: 100, y: -50 },
        ],
        "exactly Shift down/up and the nudge and back, nothing else"
    );
}

#[tokio::test(start_paused = true)]
async fn wake_nudge_at_the_edge_goes_the_other_way_and_relative_is_plus_minus_one() {
    assert_eq!(
        wake::wake_events(true, Some((i16::MAX, 0)))[0],
        HidEvent::MouseAbs {
            x: i16::MAX - 1,
            y: 0
        }
    );
    let abs = |p| {
        let e = wake::wake_events(true, p);
        (e[0], e[3])
    };
    let m = |x, y| HidEvent::MouseAbs { x, y };
    // unknown position: the centre of the screen (signed range), +1 and back, never a corner
    assert_eq!(abs(None), (m(1, 0), m(0, 0)));
    assert_eq!(wake::SCREEN_CENTRE, (0, 0));
    // centre
    assert_eq!(abs(Some((0, 0))), (m(1, 0), m(0, 0)));
    // edges: the nudge moves inward
    assert_eq!(
        abs(Some((i16::MIN, 5))),
        (m(i16::MIN + 1, 5), m(i16::MIN, 5))
    );
    assert_eq!(
        abs(Some((7, i16::MIN))),
        (m(8, i16::MIN + 1), m(7, i16::MIN))
    );
    assert_eq!(
        abs(Some((7, i16::MAX))),
        (m(8, i16::MAX - 1), m(7, i16::MAX))
    );
    // corners: inward on both axes
    assert_eq!(
        abs(Some((i16::MIN, i16::MIN))),
        (m(i16::MIN + 1, i16::MIN + 1), m(i16::MIN, i16::MIN))
    );
    assert_eq!(
        abs(Some((i16::MAX, i16::MAX))),
        (m(i16::MAX - 1, i16::MAX - 1), m(i16::MAX, i16::MAX))
    );
    let hid = Scripted::new("ack");
    let mut st = hid.inner.state().borrow().clone();
    st.mouse_absolute = false;
    hid.inner.set_state(st);
    let c = direct(hid.clone());
    let (code, _) = run_wake(&c, Instant::now()).await;
    assert_eq!(code, 200);
    let ev = hid.inner.events();
    assert_eq!(ev[0], HidEvent::MouseRel { dx: 1, dy: 0 });
    assert_eq!(ev[3], HidEvent::MouseRel { dx: -1, dy: 0 });
    assert_eq!(ev.len(), 4);
    assert!(ev[1..3]
        .iter()
        .all(|e| matches!(e, HidEvent::Key { key, .. } if *key == shift())));
}

#[tokio::test(start_paused = true)]
async fn wake_is_rate_limited_and_a_refusal_sends_nothing() {
    let hid = Scripted::new("ack");
    let c = direct(hid.clone());
    let t0 = Instant::now();
    assert_eq!(run_wake(&c, t0).await.0, 200);
    let (st, v) = run_wake(&c, t0 + Duration::from_millis(1500)).await;
    assert_eq!(st, 429, "{v}");
    assert_eq!(v["code"], "rate_limited");
    assert_eq!(v["retry_after"], 1);
    assert_eq!(hid.inner.events().len(), 4, "the refused one sent nothing");
    assert_eq!(run_wake(&c, t0 + Duration::from_millis(2000)).await.0, 200);
    assert_eq!(hid.inner.events().len(), 8);
}

#[tokio::test(start_paused = true)]
async fn wake_reports_a_target_that_stays_offline() {
    let hid = Scripted::new("ack");
    let mut st = hid.inner.state().borrow().clone();
    st.keyboard_online = false;
    st.mouse_online = false;
    hid.inner.set_state(st);
    let c = direct(hid.clone());
    let (st, v) = run_wake(&c, Instant::now()).await;
    assert_eq!(st, 200, "{v}");
    assert_eq!(
        (v["ok"].as_bool(), v["code"].as_str()),
        (Some(true), Some("target_offline"))
    );
    assert_eq!(v["acknowledged"], true);
    assert_eq!(v["keyboard_online"], false);
    assert!(v["message"].as_str().unwrap().contains("suspended"));
}

#[tokio::test(start_paused = true)]
async fn wake_notices_a_target_that_comes_online() {
    let hid = Scripted::new("ack");
    let mut off = hid.inner.state().borrow().clone();
    off.keyboard_online = false;
    off.mouse_online = false;
    hid.inner.set_state(off.clone());
    let c = direct(hid.clone());
    let h2 = hid.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(800)).await;
        let mut on = off;
        on.keyboard_online = true;
        h2.inner.set_state(on);
    });
    let (_, v) = run_wake(&c, Instant::now()).await;
    assert_eq!(v["code"], "target_online", "{v}");
}

#[tokio::test(start_paused = true)]
async fn wake_reports_no_reply_mcu_error_and_hid_offline() {
    let c = direct(Scripted::new("no_ack"));
    let (st, v) = run_wake(&c, Instant::now()).await;
    assert_eq!(
        (st, v["code"].as_str(), v["ok"].as_bool()),
        (502, Some("no_ack"), Some(false))
    );
    let c = direct(Scripted::new("error"));
    let (st, v) = run_wake(&c, Instant::now()).await;
    assert_eq!((st, v["code"].as_str()), (502, Some("mcu_error")));
    let hid = Scripted::new("ack");
    hid.inner.set_state(HidState::offline());
    let c = direct(hid.clone());
    let (st, v) = run_wake(&c, Instant::now()).await;
    assert_eq!((st, v["code"].as_str()), (503, Some("hid_offline")));
    assert!(
        hid.inner.events().is_empty(),
        "nothing is sent to an offline MCU"
    );
    // It did not count for the rate limit.
    hid.inner.set_state(MockHid::new().state().borrow().clone());
    assert_eq!(run_wake(&c, Instant::now()).await.0, 200);
}

#[tokio::test]
async fn wake_over_http_needs_login_and_works_with_the_mock() {
    let s = start(Arc::new(MockHid::new())).await;
    let (st, v) = post_paste(&s, "/api/hid/wake", "").await;
    assert_eq!(st, 200, "{v}");
    assert_eq!(v["code"], "target_online");
    assert_eq!(v["sent"]["key_presses"], 1);
    let r = s
        .app
        .clone()
        .layer(MockConnectInfo(SocketAddr::from(([192, 0, 2, 7], 5555))))
        .oneshot(
            Request::post("/api/hid/wake")
                .header("host", "kvm.test")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(r.status(), 401);
}

#[tokio::test]
async fn wake_nudge_returns_to_the_position_a_client_sent() {
    let hid = Arc::new(MockHid::new());
    let s = start(hid.clone()).await;
    let mut ws = s.connect().await;
    send_msg(&mut ws, &ClientMsg::Abs { x: 500, y: 600 }).await;
    wait_for("the move", || !hid.events().is_empty()).await;
    let (st, _) = post_paste(&s, "/api/hid/wake", "").await;
    assert_eq!(st, 200);
    let ev = hid.events();
    assert_eq!(ev[1], HidEvent::MouseAbs { x: 501, y: 600 });
    assert_eq!(ev[4], HidEvent::MouseAbs { x: 500, y: 600 });
}

async fn put_pointer(s: &Server, body: &str) -> (u16, Value) {
    use http_body_util::BodyExt;
    let r = s
        .app
        .clone()
        .layer(MockConnectInfo(SocketAddr::from(([192, 0, 2, 7], 5555))))
        .oneshot(
            Request::put("/api/hid/pointer")
                .header("host", "kvm.test")
                .header("cookie", &s.cookie)
                .header("content-type", "application/json")
                .body(Body::from(body.to_owned()))
                .unwrap(),
        )
        .await
        .unwrap();
    let st = r.status().as_u16();
    let b = r.into_body().collect().await.unwrap().to_bytes();
    (st, serde_json::from_slice(&b).unwrap_or(Value::Null))
}

#[tokio::test]
async fn pointer_settings_reach_every_socket_and_map_absolute_moves() {
    let hid = Probe::new(Duration::ZERO);
    let s = start(hid.clone()).await;
    let mut ws = s.connect().await;
    let p = recv_type(&mut ws, "pointer").await;
    assert_eq!(
        (
            p["mode"].as_str(),
            p["switchable"].as_bool(),
            p["absolute"].as_bool()
        ),
        (Some("default"), Some(true), Some(true))
    );
    assert_eq!(p["area"], json!([0.0, 0.0, 100.0, 100.0]));
    // Whole range: positions pass through untouched.
    send_msg(
        &mut ws,
        &ClientMsg::Abs {
            x: -32768,
            y: 32767,
        },
    )
    .await;
    wait_for("move", || hid.events().len() == 1).await;
    assert_eq!(
        hid.events()[0],
        HidEvent::MouseAbs {
            x: -32768,
            y: 32767
        }
    );

    s.ctrl.set_video(VideoState {
        source: "test".into(),
        signal: VideoSignal::Ok,
        width: 1920,
        height: 1080,
        still_s: 0,
        encoder_error: None,
    });
    let (st, v) = put_pointer(&s, r#"{"area": [50, 0, 50, 100]}"#).await;
    assert_eq!(st, 200, "{v}");
    assert_eq!(v["area"], json!([50.0, 0.0, 50.0, 100.0]));
    // No config file in this test: applied, not saved.
    assert_eq!(v["saved"], false);
    let p = recv_type(&mut ws, "pointer").await;
    assert_eq!(p["area"][0], 50.0);
    // The picture's left edge lands just right of the middle of the range, its right edge
    // just left of the end; the centre at three quarters; y untouched.
    for (x, lo, hi) in [(-32768i16, 0, 40), (32767, 32700, 32767), (0, 16380, 16390)] {
        let before = hid.events().len();
        send_msg(&mut ws, &ClientMsg::Abs { x, y: 100 }).await;
        wait_for("move", || hid.events().len() == before + 1).await;
        let HidEvent::MouseAbs { x: mx, y: my } = hid.events()[before] else {
            panic!("not a move")
        };
        assert!((lo..=hi).contains(&mx), "x {x} -> {mx}");
        assert_eq!(my, 100);
    }
    // The wake nudge returns to the last (mapped) position.
    assert!(s.ctrl.0.last_abs.lock().unwrap().unwrap().0 > 16000);
}

#[tokio::test]
async fn pointer_mode_changes_what_pages_drive() {
    let hid = Arc::new(MockHid::new());
    let s = start(hid.clone()).await;
    let mut ws = s.connect().await;
    let mut ws2 = s.connect().await;
    recv_type(&mut ws, "pointer").await;
    recv_type(&mut ws2, "pointer").await;
    let (st, v) = put_pointer(&s, r#"{"mode": "relative"}"#).await;
    assert_eq!(st, 200, "{v}");
    assert_eq!(
        (v["mode"].as_str(), v["absolute"].as_bool()),
        (Some("relative"), Some(false))
    );
    for w in [&mut ws, &mut ws2] {
        let p = recv_type(w, "pointer").await;
        assert_eq!(p["absolute"], false);
        let h = recv_type(w, "hid").await;
        assert_eq!(h["mouse_absolute"], false);
    }
    // A backend that takes only one kind keeps its own.
    let mut fixed = hid.state().borrow().clone();
    fixed.mouse_switchable = false;
    hid.set_state(fixed);
    let h = recv_type(&mut ws, "hid").await;
    assert_eq!(h["mouse_absolute"], true);
    let (_, v) = put_pointer(&s, r#"{"mode": "default"}"#).await;
    assert_eq!(v["mode"], "default");
}

#[tokio::test]
async fn bad_pointer_requests_are_refused() {
    let s = start(Arc::new(MockHid::new())).await;
    for body in [
        r#"{"area": [60, 0, 50, 100]}"#,
        r#"{"area": [0, 0, 0.5, 100]}"#,
        r#"{"area": [0, 0, 100]}"#,
        r#"{"mode": "sideways"}"#,
        r#"{"other": 1}"#,
        "not json",
    ] {
        let (st, _) = put_pointer(&s, body).await;
        assert_eq!(st, 400, "{body}");
    }
    assert_eq!(s.ctrl.pointer(), crate::hid::PointerSettings::default());
}

#[tokio::test]
async fn pointer_settings_are_saved_unless_read_only() {
    let d = tempfile::tempdir().unwrap();
    let path = d.path().join("config.toml");
    std::fs::write(&path, "# mine\n[hid]\nbackend = \"otg\"\n").unwrap();
    let ro = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let ro2 = ro.clone();
    let ctrl = Control::new(
        Arc::new(MockHid::new()),
        config::Control { paste_delay_ms: 0 },
    )
    .with_pointer(
        Default::default(),
        Some(path.clone()),
        Arc::new(move |_: &std::path::Path| ro2.load(std::sync::atomic::Ordering::Relaxed)),
    );
    let call = |body: &'static str| {
        let ctrl = ctrl.clone();
        async move {
            let r =
                pointer::put_pointer(State(ctrl), Ok(Json(serde_json::from_str(body).unwrap())))
                    .await;
            use http_body_util::BodyExt;
            let b = r.into_body().collect().await.unwrap().to_bytes();
            serde_json::from_slice::<Value>(&b).unwrap()
        }
    };
    let v = call(r#"{"mode": "relative", "area": [50, 0, 50, 100]}"#).await;
    assert_eq!(v["saved"], true, "{v}");
    let text = std::fs::read_to_string(&path).unwrap();
    assert!(
        text.contains("# mine") && text.contains("backend = \"otg\""),
        "{text}"
    );
    let c: crate::config::Config = toml::from_str(&text).unwrap();
    assert_eq!(c.hid.pointer, crate::hid::pointer::PointerMode::Relative);
    assert_eq!(c.hid.pointer_area, [50.0, 0.0, 50.0, 100.0]);
    // Read-only: applied in memory, the file is left alone.
    ro.store(true, std::sync::atomic::Ordering::Relaxed);
    let v = call(r#"{"area": [0, 0, 100, 100]}"#).await;
    assert_eq!(
        (v["saved"].as_bool(), v["read_only"].as_bool()),
        (Some(false), Some(true))
    );
    assert!(ctrl.pointer().area.is_full());
    assert_eq!(std::fs::read_to_string(&path).unwrap(), text);
}

#[tokio::test(start_paused = true)]
async fn wake_without_a_position_uses_the_centre_of_the_pointer_area() {
    let hid = Scripted::new("ack");
    let c = direct(hid.clone()).with_pointer(
        crate::hid::PointerSettings {
            mode: Default::default(),
            area: crate::hid::pointer::Area::from_percent([50.0, 0.0, 50.0, 100.0]).unwrap(),
        },
        None,
        Arc::new(|_: &std::path::Path| false),
    );
    let (st, v) = run_wake(&c, Instant::now()).await;
    assert_eq!(st, 200, "{v}");
    let HidEvent::MouseAbs { x, y } = hid.inner.events()[3] else {
        panic!("no return move")
    };
    // Three quarters of the range (the right display's centre), not the middle of the range.
    assert!((16380..=16390).contains(&x) && y == 0, "{x} {y}");
}

async fn put_keep_awake(s: &Server, body: &str) -> (u16, Value) {
    use http_body_util::BodyExt;
    let r = s
        .app
        .clone()
        .layer(MockConnectInfo(SocketAddr::from(([192, 0, 2, 7], 5555))))
        .oneshot(
            Request::put("/api/hid/keep_awake")
                .header("host", "kvm.test")
                .header("cookie", &s.cookie)
                .header("content-type", "application/json")
                .body(Body::from(body.to_owned()))
                .unwrap(),
        )
        .await
        .unwrap();
    let st = r.status().as_u16();
    let b = r.into_body().collect().await.unwrap().to_bytes();
    (st, serde_json::from_slice(&b).unwrap_or(Value::Null))
}

#[tokio::test]
async fn keep_awake_is_set_by_the_api_and_stops_for_a_viewers_input() {
    let hid = Probe::new(Duration::ZERO);
    let s = start(hid.clone()).await;
    s.ctrl.start_keep_awake(true);
    let mut ws = s.connect().await;
    let k = recv_type(&mut ws, "keep_awake").await;
    assert_eq!(
        (
            k["mode"].as_str(),
            k["idle_secs"].as_u64(),
            k["status"]["by"].as_str()
        ),
        (Some("off"), Some(10), Some("local"))
    );
    for body in [
        r#"{"idle_secs": 0}"#,
        r#"{"radius": 99}"#,
        r#"{"mode": "sideways"}"#,
        r#"{"period_ms": 100, "interval_ms": 50}"#,
        r#"{"other": 1}"#,
        "not json",
    ] {
        let (st, _) = put_keep_awake(&s, body).await;
        assert_eq!(st, 400, "{body}");
    }
    assert_eq!(s.ctrl.keep_awake().settings(), Default::default());
    // A position first: the circle goes round it.
    send_msg(&mut ws, &ClientMsg::Abs { x: 100, y: 200 }).await;
    wait_for("the move", || hid.events().len() == 1).await;
    let (st, v) = put_keep_awake(&s, r#"{"mode": "always", "idle_secs": 1}"#).await;
    assert_eq!(st, 200, "{v}");
    assert_eq!(
        (v["mode"].as_str(), v["saved"].as_bool()),
        (Some("always"), Some(false))
    );
    assert_eq!(recv_type(&mut ws, "keep_awake").await["mode"], "always");
    // It starts by itself and tells every viewer.
    let k = recv_type(&mut ws, "keep_awake").await;
    assert_eq!(k["status"]["active"], true);
    wait_for("some circling", || hid.events().len() > 5).await;
    assert!(hid.events()[1..]
        .iter()
        .all(|e| matches!(e, HidEvent::MouseAbs { .. })));
    // The viewer types: the pointer is put back before the key, then it rests.
    let a = key("KeyA");
    send_msg(&mut ws, &ClientMsg::Key { key: a, down: true }).await;
    wait_for("the key", || {
        hid.events().contains(&HidEvent::Key { key: a, down: true })
    })
    .await;
    let ev = hid.events();
    let i = ev
        .iter()
        .position(|e| matches!(e, HidEvent::Key { .. }))
        .unwrap();
    assert_eq!(ev[i - 1], HidEvent::MouseAbs { x: 100, y: 200 });
    assert_eq!(
        recv_type(&mut ws, "keep_awake").await["status"]["active"],
        false
    );
    let n = hid.events().len();
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(hid.events().len(), n, "quiet within idle_secs");
    // hid_stats carries it too.
    assert_eq!(
        s.ctrl.0.hid_stats().keep_awake.unwrap().mode,
        crate::hid::keep_awake::Mode::Always
    );
}

#[tokio::test]
async fn keep_awake_settings_are_saved_in_their_own_table() {
    let d = tempfile::tempdir().unwrap();
    let path = d.path().join("config.toml");
    std::fs::write(&path, "# mine\n[hid]\nbackend = \"otg\"\n").unwrap();
    let ctrl = Control::new(
        Arc::new(MockHid::new()),
        config::Control { paste_delay_ms: 0 },
    )
    .with_pointer(
        Default::default(),
        Some(path.clone()),
        Arc::new(|_: &std::path::Path| false),
    )
    .with_keep_awake(Default::default(), false);
    let body = r#"{"mode": "on_stream", "idle_secs": 30, "radius": 5}"#;
    let r = keep_awake::put_keep_awake(
        State(ctrl.clone()),
        Ok(Json(serde_json::from_str(body).unwrap())),
    )
    .await;
    use http_body_util::BodyExt;
    let b = r.into_body().collect().await.unwrap().to_bytes();
    let v: Value = serde_json::from_slice(&b).unwrap();
    assert_eq!(v["saved"], true, "{v}");
    let text = std::fs::read_to_string(&path).unwrap();
    assert!(
        text.contains("# mine") && text.contains("[hid.keep_awake]"),
        "{text}"
    );
    let c: crate::config::Config = toml::from_str(&text).unwrap();
    assert_eq!(c.hid.backend, crate::hid::HidBackendKind::Otg);
    let k = c.hid.keep_awake;
    assert_eq!(
        (k.mode, k.idle_secs, k.radius, k.period_ms),
        (crate::hid::keep_awake::Mode::OnStream, 30, 5, 2000)
    );
    // A file without [hid] gets only the sub-table.
    let mut doc: toml_edit::DocumentMut = "".parse().unwrap();
    crate::config::set_sub_key(
        &mut doc,
        "hid",
        "keep_awake",
        "mode",
        toml_edit::value("always"),
    );
    assert_eq!(
        doc.to_string().trim(),
        "[hid.keep_awake]\nmode = \"always\""
    );
}
