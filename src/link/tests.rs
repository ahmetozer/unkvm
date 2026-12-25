// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Ahmet OZER

//! Loopback tests of the link (docs/link.md "Tests"): the real engine as the primary, the
//! real helper loop with its dialer, `MockHid` behind the helper's control loop.
#![cfg(feature = "sw-encoder")]

use super::dialer::{self, Chan, DEvent, DialOpts};
use super::helper::{self, Helper};
use super::key::LinkKey;
use super::primary::LinkPrimary;
use super::proto::Offered;
use super::{Functions, LinkConfig, Source};
use crate::control::Control;
use crate::hid::{HidBackend, HidEvent, Key, MockHid, MouseButton, ResetLevel, RoutedHid};
use crate::remote::dial::{self, Kind};
use crate::remote::identity::Identity;
use crate::webrtc::{TunnelConn, TunnelHook, TunnelLimits, WebRtc};
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

struct Primary {
    rtc: WebRtc,
    id: Identity,
    link: Arc<LinkPrimary>,
    addr: SocketAddr,
    _browsers: tokio::sync::mpsc::Receiver<TunnelConn>,
}

fn pipeline() -> crate::video::Pipeline {
    use crate::video::{Pipeline, PipelineConfig, TestPatternSource, Vp8Encoder};
    Pipeline::new(
        Box::new(TestPatternSource::new(64, 64, 30).unwrap()),
        Box::new(Vp8Encoder::new(200, 30, 60).unwrap()),
        PipelineConfig {
            bitrate_kbps: 200,
            gop: 60,
            ..Default::default()
        },
    )
}

fn helper_plan(cfg: &LinkConfig) -> super::Plan {
    Functions {
        keyboard: Source::Helper,
        pointer: Source::Helper,
        ..Default::default()
    }
    .resolve(
        &crate::hid::HidConfig::default(),
        cfg,
        &crate::mic::MicConfig::default(),
    )
}

async fn primary(browsers: bool) -> Primary {
    primary_on(browsers, WebRtc::start_for_tests(pipeline())).await
}

async fn primary_on(browsers: bool, rtc: WebRtc) -> Primary {
    primary_cfg(
        browsers,
        rtc,
        LinkConfig {
            accept: true,
            ..Default::default()
        },
    )
    .await
}

async fn primary_cfg(browsers: bool, rtc: WebRtc, cfg: LinkConfig) -> Primary {
    str0m::crypto::from_feature_flags().install_process_default();
    let id = Identity::derive(&rcgen::KeyPair::generate().unwrap().serialize_der()).unwrap();
    let (link, rx) = LinkPrimary::new(&cfg, &helper_plan(&cfg));
    tokio::spawn(link.clone().run(rx));
    let (btx, brx) = tokio::sync::mpsc::channel(4);
    let gate =
        dial::Gate::new(&id.gate_key, Box::new(dial::SystemClock)).with_link(&id.link_secret(0));
    assert!(rtc.enable_tunnels(TunnelHook {
        gate,
        dtls: id.dtls.clone(),
        accept: browsers.then_some(btx),
        helpers: Some(link.accept().queue),
        limits: TunnelLimits {
            handshake_timeout: Duration::from_secs(3),
            ..Default::default()
        },
    }));
    tokio::time::sleep(Duration::from_millis(100)).await;
    let addr = SocketAddr::new("127.0.0.1".parse().unwrap(), rtc.udp_port());
    Primary {
        rtc,
        id,
        link,
        addr,
        _browsers: brx,
    }
}

fn helper_for(p: &Primary, key: LinkKey) -> (Helper, Arc<MockHid>) {
    let mock = Arc::new(MockHid::resettable());
    let ctrl = Control::new(mock.clone(), crate::config::Control { paste_delay_ms: 0 });
    let h = Helper {
        primary: p.addr.to_string(),
        key,
        ctrl,
        offered: Offered {
            keyboard: Some(serde_json::json!({ "boot": true })),
            pointer: Some(serde_json::json!({ "absolute": true, "relative": true })),
            microphone: None,
            camera: None,
        },
        udc_root: "/nonexistent-udc".into(),
        udc: String::new(),
        releases: Arc::new(AtomicU64::new(0)),
        stall: Arc::new(AtomicBool::new(false)),
        read_bps: Default::default(),
        mic: None,
        camera: None,
        hid_reset: true,
        keep_awake: true,
        media: None,
        digitizer: true,
        config_path: None,
    };
    h.ctrl.start_keep_awake(false);
    (h, mock)
}

async fn wait_online(l: &LinkPrimary, want: bool, within: Duration) -> Option<Duration> {
    let t = Instant::now();
    let mut rx = l.hid().state();
    while rx.borrow_and_update().online != want {
        let left = within.checked_sub(t.elapsed())?;
        let _ = tokio::time::timeout(left, rx.changed()).await;
    }
    Some(t.elapsed())
}

async fn wait_for(within: Duration, mut f: impl FnMut() -> bool) -> Option<Duration> {
    let t = Instant::now();
    while !f() {
        if t.elapsed() > within {
            return None;
        }
        tokio::time::sleep(Duration::from_millis(2)).await;
    }
    Some(t.elapsed())
}

fn key(n: &str) -> Key {
    Key::from_web_name(n).unwrap()
}

/// A tiny deterministic generator for the script.
struct Lcg(u64);
impl Lcg {
    fn next(&mut self) -> u32 {
        self.0 = self
            .0
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        (self.0 >> 33) as u32
    }
    fn range(&mut self, lo: i32, hi: i32) -> i32 {
        lo + (self.next() % (hi - lo + 1) as u32) as i32
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn ten_thousand_events_arrive_in_order() {
    // The helper's watchdog releases everything when its control loop hears nothing for
    // `watchdog_ms`; a runner that stalls the process for a second (CI) would fire it and add
    // key-ups. That is the watchdog working (tested on its own), not reordering: give it 60 s.
    let p = primary_cfg(
        false,
        WebRtc::start_for_tests(pipeline()),
        LinkConfig {
            accept: true,
            watchdog_ms: 60_000,
            ..Default::default()
        },
    )
    .await;
    let (h, mock) = helper_for(&p, LinkKey::of(&p.id, 0));
    let releases = h.releases.clone();
    let task = tokio::spawn(helper::run(h));
    let up = wait_online(&p.link, true, Duration::from_secs(10))
        .await
        .expect("helper connects");
    println!("link up after {} ms", up.as_millis());
    let lh: Arc<dyn HidBackend> = p.link.hid();
    let routed = RoutedHid::new(Some(lh.clone()), Some(lh));

    let keys: Vec<Key> = [
        "KeyA",
        "KeyB",
        "KeyC",
        "ShiftLeft",
        "Digit1",
        "Space",
        "Enter",
    ]
    .iter()
    .map(|k| key(k))
    .collect();
    let buttons = [MouseButton::Left, MouseButton::Right, MouseButton::Middle];
    let mut rng = Lcg(42);
    let mut sent_kb: Vec<HidEvent> = Vec::new();
    let mut held_k: Vec<Key> = Vec::new();
    let mut held_b: Vec<MouseButton> = Vec::new();
    let (mut rel, mut wheel) = ((0i64, 0i64), 0i64);
    let mut last_abs = None;
    let mut n = 0;
    while n < 10_000 {
        match rng.next() % 10 {
            0..=3 => {
                let (x, y) = (
                    rng.range(-32768, 32767) as i16,
                    rng.range(-32768, 32767) as i16,
                );
                routed.mouse_abs(x, y);
                last_abs = Some((x, y));
            }
            4 | 5 => {
                let (dx, dy) = (rng.range(-100, 100) as i8, rng.range(-100, 100) as i8);
                routed.mouse_rel(dx, dy);
                rel = (rel.0 + i64::from(dx), rel.1 + i64::from(dy));
            }
            6 => {
                let d = rng.range(-5, 5) as i8;
                routed.wheel(d);
                wheel += i64::from(d);
            }
            7 | 8 => {
                let k = keys[rng.next() as usize % keys.len()];
                let down = !held_k.contains(&k);
                if down {
                    held_k.push(k);
                } else {
                    held_k.retain(|x| *x != k);
                }
                routed.key(k, down);
                sent_kb.push(HidEvent::Key { key: k, down });
            }
            _ => {
                let b = buttons[rng.next() as usize % buttons.len()];
                let down = !held_b.contains(&b);
                if down {
                    held_b.push(b);
                } else {
                    held_b.retain(|x| *x != b);
                }
                routed.mouse_button(b, down);
                sent_kb.push(HidEvent::MouseButton { button: b, down });
            }
        }
        n += 1;
        if n % 100 == 0 {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    }
    for k in held_k.drain(..) {
        routed.key(k, false);
        sent_kb.push(HidEvent::Key {
            key: k,
            down: false,
        });
    }
    for b in held_b.drain(..) {
        routed.mouse_button(b, false);
        sent_kb.push(HidEvent::MouseButton {
            button: b,
            down: false,
        });
    }
    let started = Instant::now();
    let want = sent_kb.len();
    let kb_of = |ev: &[HidEvent]| -> Vec<HidEvent> {
        ev.iter()
            .filter(|e| matches!(e, HidEvent::Key { .. } | HidEvent::MouseButton { .. }))
            .copied()
            .collect()
    };
    let done = wait_for(Duration::from_secs(30), || {
        let ev = mock.events();
        kb_of(&ev).len() >= want
            && ev.iter().rev().find_map(|e| match e {
                HidEvent::MouseAbs { x, y } => Some((*x, *y)),
                _ => None,
            }) == last_abs
    })
    .await;
    let ev = mock.events();
    assert!(
        done.is_some(),
        "only {} of {want} keys and buttons arrived",
        kb_of(&ev).len()
    );
    println!(
        "{n} scripted events ({want} keys and buttons) delivered {} ms after the last was \
         queued; the helper's backend saw {} calls; the primary sent {} messages, merged {}",
        started.elapsed().as_millis(),
        ev.len(),
        p.link.report()["events_sent"],
        p.link.report()["events_merged"],
    );
    assert_eq!(
        ev.first(),
        Some(&HidEvent::Clear),
        "a new link starts released"
    );
    assert_eq!(
        releases.load(Ordering::Relaxed),
        0,
        "the helper's watchdog fired"
    );
    assert_eq!(kb_of(&ev), sent_kb, "keys and buttons exact and in order");
    let (mut rx, mut ry, mut w) = (0i64, 0i64, 0i64);
    for e in &ev {
        match e {
            HidEvent::MouseRel { dx, dy } => {
                rx += i64::from(*dx);
                ry += i64::from(*dy);
            }
            HidEvent::Wheel { dy } => w += i64::from(*dy),
            _ => {}
        }
    }
    assert_eq!((rx, ry), rel, "relative moves sum to the same distance");
    assert_eq!(w, wheel, "wheel steps sum up");
    // Nothing is held at the end.
    let mut held = std::collections::HashSet::new();
    for e in kb_of(&ev) {
        match e {
            HidEvent::Key { key, down: true } => {
                held.insert(format!("{key:?}"));
            }
            HidEvent::Key { key, down: false } => {
                held.remove(&format!("{key:?}"));
            }
            HidEvent::MouseButton { button, down: true } => {
                held.insert(format!("{button:?}"));
            }
            HidEvent::MouseButton {
                button,
                down: false,
            } => {
                held.remove(&format!("{button:?}"));
            }
            _ => {}
        }
    }
    assert!(held.is_empty(), "still held: {held:?}");
    assert_eq!(p.link.report()["events_dropped"], 0);
    let r = p.link.report();
    assert_eq!(r["connected"], true);
    assert!(r["rtt_ms_p50"].is_number() || r["rtt_ms_p50"].is_null());
    task.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_killed_link_releases_on_the_helper_and_resumes_with_release_all() {
    let p = primary(false).await;
    let (h, mock) = helper_for(&p, LinkKey::of(&p.id, 0));
    let stall = h.stall.clone();
    let releases = h.releases.clone();
    let task = tokio::spawn(helper::run(h));
    wait_online(&p.link, true, Duration::from_secs(10))
        .await
        .expect("helper connects");
    // Let a few pings measure the round trip.
    tokio::time::sleep(Duration::from_millis(1200)).await;
    let a = key("KeyA");
    p.link.hid().key(a, true);
    wait_for(Duration::from_secs(3), || {
        mock.events()
            .contains(&HidEvent::Key { key: a, down: true })
    })
    .await
    .expect("key down arrives");
    let rtt = p.link.report();
    println!(
        "rtt p50 {} ms, p99 {} ms",
        rtt["rtt_ms_p50"], rtt["rtt_ms_p99"]
    );
    assert!(rtt["rtt_ms_p50"].as_f64().is_some());

    // The link stops: the helper reads nothing more.
    let t0 = Instant::now();
    stall.store(true, Ordering::Release);
    let up = HidEvent::Key {
        key: a,
        down: false,
    };
    let released = wait_for(Duration::from_secs(3), || mock.events().contains(&up))
        .await
        .expect("the helper's watchdog releases the key");
    let rel_ms = released.as_millis();
    let at_release = mock.events().len();
    let off = wait_online(&p.link, false, Duration::from_secs(5))
        .await
        .expect("the primary sees the helper go");
    println!(
        "stall: helper released after {rel_ms} ms (watchdog 1000 ms, last ping 0-250 ms before \
         the stall); primary offline after {} ms",
        (off + released).as_millis()
    );
    assert!((700..=1300).contains(&rel_ms), "release after {rel_ms} ms");
    assert!(
        t0.elapsed() <= Duration::from_millis(3500),
        "offline after {} ms",
        t0.elapsed().as_millis()
    );
    assert_eq!(releases.load(Ordering::Relaxed), 1);
    // While it is down, input is dropped (and counted), not queued for later.
    p.link.hid().key(key("KeyX"), true);

    // Resume: the helper dials again; the new link starts with release-all, then input.
    tokio::time::sleep_until(tokio::time::Instant::from_std(t0 + Duration::from_secs(4))).await;
    stall.store(false, Ordering::Release);
    let back = wait_online(&p.link, true, Duration::from_secs(20))
        .await
        .expect("the helper reconnects");
    println!("reconnected {} ms after the stall ended", back.as_millis());
    let b = key("KeyB");
    p.link.hid().key(b, true);
    p.link.hid().key(b, false);
    wait_for(Duration::from_secs(3), || {
        mock.events().contains(&HidEvent::Key {
            key: b,
            down: false,
        })
    })
    .await
    .expect("input after the reconnect");
    let after: Vec<HidEvent> = mock.events()[at_release..].to_vec();
    let first_input = after
        .iter()
        .position(|e| *e != HidEvent::Clear)
        .expect("input");
    assert!(first_input >= 1, "release-all before input: {after:?}");
    assert_eq!(
        &after[first_input..],
        &[
            HidEvent::Key { key: b, down: true },
            HidEvent::Key {
                key: b,
                down: false
            }
        ],
        "nothing from the time the link was down: {after:?}"
    );
    assert_eq!(p.link.report()["reconnects"], 1);
    task.abort();
}

fn raw_helper_dial(p: &Primary, key: [u8; 32], fp: [u8; 32]) -> dialer::Dialer {
    dialer::dial(DialOpts {
        server: p.addr,
        server_fp: fp,
        key,
        kind: Kind::Helper,
        creds: DialOpts::fresh_creds(),
        cert: DialOpts::new_cert().unwrap(),
        t: 0,
        channels: helper::CHANNELS.to_vec(),
        bind: "127.0.0.1:0".parse().unwrap(),
        stall: Default::default(),
        read_bps: Default::default(),
    })
    .unwrap()
}

async fn opens(d: &mut dialer::Dialer, within: Duration) -> bool {
    let end = tokio::time::Instant::now() + within;
    let mut n = 0;
    while n < 2 {
        match tokio::time::timeout_at(end, d.rx.recv()).await {
            Ok(Some(DEvent::Open(_))) => n += 1,
            Ok(Some(DEvent::Data(..))) => {}
            _ => return false,
        }
    }
    true
}

/// The primary gets a new address while it runs (a USB Ethernet adapter plugged in): a helper
/// dialing that address is answered from it without a restart, and once the address is gone
/// again its socket is closed and the dial gets no answer.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_helper_reaches_an_address_that_appeared_at_runtime() {
    let one: std::net::IpAddr = "127.0.0.1".parse().unwrap();
    let two: std::net::IpAddr = "127.0.0.2".parse().unwrap();
    let ifs = Arc::new(std::sync::Mutex::new(vec![one]));
    let list = ifs.clone();
    let rtc = WebRtc::start_for_tests_on(move || list.lock().unwrap().clone(), pipeline());
    let mut p = primary_on(false, rtc).await;
    let port = p.rtc.udp_port();
    let bound = |p: &Primary| {
        let rtc = p.rtc.clone();
        async move { rtc.snapshot().await.unwrap().udp_addresses }
    };
    assert_eq!(bound(&p).await, vec![SocketAddr::new(one, port)]);
    // Not served yet: nothing listens on the new address.
    p.addr = SocketAddr::new(two, port);
    let mut d = raw_helper_dial(&p, p.id.link_secret(0), p.id.fingerprint);
    assert!(!opens(&mut d, Duration::from_secs(1)).await);
    drop(d);
    // The address appears: bound at the next scan, and a helper dialing it gets in.
    ifs.lock().unwrap().push(two);
    let t = Instant::now();
    while bound(&p).await.len() < 2 {
        assert!(
            t.elapsed() < Duration::from_secs(3),
            "{:?}",
            bound(&p).await
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(
        bound(&p).await,
        vec![SocketAddr::new(one, port), SocketAddr::new(two, port)]
    );
    // (Opened: the tunnel answered from the dialed address, its one candidate.)
    let mut d = raw_helper_dial(&p, p.id.link_secret(0), p.id.fingerprint);
    assert!(opens(&mut d, Duration::from_secs(5)).await);
    drop(d);
    // The first address goes away: its socket closes, the new one stays.
    *ifs.lock().unwrap() = vec![two];
    let t = Instant::now();
    while bound(&p).await != vec![SocketAddr::new(two, port)] {
        assert!(
            t.elapsed() < Duration::from_secs(3),
            "{:?}",
            bound(&p).await
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    p.addr = SocketAddr::new(one, port);
    let mut d = raw_helper_dial(&p, p.id.link_secret(0), p.id.fingerprint);
    assert!(!opens(&mut d, Duration::from_secs(1)).await);
    assert_eq!(d.received.load(Ordering::Relaxed), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_wrong_key_gets_no_reply_and_a_wrong_pin_never_opens() {
    let p = primary(false).await;
    let mut wrong = p.id.link_secret(0);
    wrong[0] ^= 1;
    let mut d = raw_helper_dial(&p, wrong, p.id.fingerprint);
    assert!(!opens(&mut d, Duration::from_secs(2)).await);
    assert_eq!(
        d.received.load(Ordering::Relaxed),
        0,
        "the port stays silent"
    );
    // Another generation's key is a wrong key too.
    let mut d = raw_helper_dial(&p, p.id.link_secret(1), p.id.fingerprint);
    assert!(!opens(&mut d, Duration::from_secs(2)).await);
    assert_eq!(d.received.load(Ordering::Relaxed), 0);
    // The browser gate key cannot dial as a helper.
    let mut d = raw_helper_dial(&p, p.id.gate_key, p.id.fingerprint);
    assert!(!opens(&mut d, Duration::from_secs(2)).await);
    assert_eq!(d.received.load(Ordering::Relaxed), 0);
    // The right key but another pinned certificate: DTLS fails, nothing opens.
    let mut fp = p.id.fingerprint;
    fp[3] ^= 0x10;
    let mut d = raw_helper_dial(&p, p.id.link_secret(0), fp);
    assert!(!opens(&mut d, Duration::from_secs(3)).await);
    assert!(!p.link.report()["connected"].as_bool().unwrap());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn one_helper_slot_beside_the_browser_slots() {
    let p = primary(true).await;
    let browser = |p: &Primary| {
        dialer::dial(DialOpts {
            server: p.addr,
            server_fp: p.id.fingerprint,
            key: p.id.gate_key,
            kind: Kind::Browser,
            creds: DialOpts::fresh_creds(),
            cert: DialOpts::new_cert().unwrap(),
            t: std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_secs() as u32,
            channels: vec![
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
            ],
            bind: "127.0.0.1:0".parse().unwrap(),
            stall: Default::default(),
            read_bps: Default::default(),
        })
        .unwrap()
    };
    let mut b1 = browser(&p);
    let mut b2 = browser(&p);
    assert!(opens(&mut b1, Duration::from_secs(5)).await);
    assert!(opens(&mut b2, Duration::from_secs(5)).await);
    let mut h1 = raw_helper_dial(&p, p.id.link_secret(0), p.id.fingerprint);
    assert!(
        opens(&mut h1, Duration::from_secs(5)).await,
        "a helper fits beside two browsers"
    );
    let mut h2 = raw_helper_dial(&p, p.id.link_secret(0), p.id.fingerprint);
    assert!(
        opens(&mut h2, Duration::from_secs(5)).await,
        "a newer helper is admitted"
    );
    // The older helper is closed; the browsers stay.
    let closed = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            match h1.rx.recv().await {
                Some(DEvent::Closed(_)) | None => break,
                _ => {}
            }
        }
    })
    .await;
    assert!(closed.is_ok(), "the older helper link was closed");
    let snap = p.rtc.snapshot().await.unwrap();
    let kinds: Vec<Kind> = snap.tunnels.iter().map(|t| t.kind).collect();
    assert_eq!(
        kinds.iter().filter(|k| **k == Kind::Browser).count(),
        2,
        "{kinds:?}"
    );
    assert_eq!(
        kinds.iter().filter(|k| **k == Kind::Helper).count(),
        1,
        "{kinds:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_primary_hello_says_what_it_uses() {
    let p = primary(false).await;
    let mut d = raw_helper_dial(&p, p.id.link_secret(0), p.id.fingerprint);
    let mut got_hello = None;
    let mut first_control = None;
    let end = tokio::time::Instant::now() + Duration::from_secs(5);
    while got_hello.is_none() || first_control.is_none() {
        match tokio::time::timeout_at(end, d.rx.recv()).await {
            Ok(Some(DEvent::Data(1, m))) => got_hello = Some(String::from_utf8(m).unwrap()),
            Ok(Some(DEvent::Data(2, m))) if first_control.is_none() => first_control = Some(m),
            Ok(Some(_)) => {}
            _ => panic!("hello {got_hello:?}, control {first_control:?}"),
        }
    }
    assert_eq!(
        got_hello.unwrap(),
        r#"{"type":"hello","link":1,"use":["keyboard","pointer","microphone","camera"],"watchdog_ms":1000}"#
    );
    assert_eq!(
        first_control.unwrap(),
        vec![crate::control::codec::T_RELEASE_ALL],
        "the first control message is release-all"
    );
    // The dial counts its traffic for the log line when the link ends.
    let t = d.traffic.summary();
    assert!(d.traffic.rx_pkts.load(Ordering::Relaxed) > 0, "{t}");
    assert!(d.traffic.tx_pkts.load(Ordering::Relaxed) > 0, "{t}");
    assert!(!t.contains("channel data last never"), "{t}");
    assert!(d.traffic.send_errors().is_empty(), "{t}");
    // A helper with another link major version is refused with the reason.
    let bad = r#"{"type":"hello","link":2,"version":"9.9.9","functions":{}}"#;
    assert!(d.write(1, false, bad.as_bytes().to_vec()));
    let closed = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let Some(DEvent::Closed(_)) | None = d.rx.recv().await {
                break;
            }
        }
    })
    .await;
    assert!(closed.is_ok());
    let r = p.link.report();
    assert!(
        r["error"].as_str().unwrap().contains("link version 2"),
        "{r}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn remote_access_off_keeps_the_helper_and_on_again_admits_browsers() {
    use crate::auth::{password, Auth};
    str0m::crypto::from_feature_flags().install_process_default();
    let rtc = WebRtc::start_for_tests(pipeline());
    let id = Identity::derive(&rcgen::KeyPair::generate().unwrap().serialize_der()).unwrap();
    let cfg = LinkConfig {
        accept: true,
        ..Default::default()
    };
    let (link, rx) = LinkPrimary::new(&cfg, &helper_plan(&cfg));
    tokio::spawn(link.clone().run(rx));
    let remote = crate::remote::Remote::for_tests(
        id.clone(),
        rtc.clone(),
        Default::default(),
        TunnelLimits::default(),
        None,
    );
    remote.set_link(link.accept());
    let cheap = argon2::Params::new(256, 1, 1, None).unwrap();
    let auth = Auth::with_params(
        &crate::config::Auth {
            password_hash: password::hash("x y z w v", &cheap).unwrap(),
            ..Default::default()
        },
        None,
        cheap,
    );
    let ctrl = Control::new(
        Arc::new(MockHid::new()),
        crate::config::Control { paste_delay_ms: 0 },
    );
    let state = crate::web::AppState::default();
    let app = crate::web::app_with(auth.clone(), ctrl.clone(), &state);
    remote
        .start(app, auth, ctrl, crate::web::mjpeg::Source::of(&state), None)
        .await;
    assert!(remote.is_on());
    remote.set_enabled(false, None).await.unwrap();
    assert!(!remote.is_on());
    tokio::time::sleep(Duration::from_millis(100)).await;
    let p = Primary {
        rtc: rtc.clone(),
        id: id.clone(),
        link: link.clone(),
        addr: SocketAddr::new("127.0.0.1".parse().unwrap(), rtc.udp_port()),
        _browsers: tokio::sync::mpsc::channel(1).1,
    };
    let (h, _mock) = helper_for(&p, LinkKey::of(&id, 0));
    let task = tokio::spawn(helper::run(h));
    wait_online(&link, true, Duration::from_secs(10))
        .await
        .expect("a helper connects while remote access is off");
    // A browser is dropped silently while remote access is off.
    let browser = || {
        dialer::dial(DialOpts {
            server: p.addr,
            server_fp: id.fingerprint,
            key: id.gate_key,
            kind: Kind::Browser,
            creds: DialOpts::fresh_creds(),
            cert: DialOpts::new_cert().unwrap(),
            t: std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_secs() as u32,
            channels: helper::CHANNELS.to_vec(),
            bind: "127.0.0.1:0".parse().unwrap(),
            stall: Default::default(),
            read_bps: Default::default(),
        })
        .unwrap()
    };
    let mut b = browser();
    assert!(!opens(&mut b, Duration::from_secs(2)).await);
    assert_eq!(b.received.load(Ordering::Relaxed), 0);
    // On again: browsers are admitted, the helper link was never interrupted.
    remote.set_enabled(true, None).await.unwrap();
    let mut b = browser();
    assert!(opens(&mut b, Duration::from_secs(5)).await);
    assert_eq!(link.report()["reconnects"], 0);
    assert_eq!(link.report()["connected"], true);
    // Off again: the browser tunnel goes, the helper stays.
    remote.set_enabled(false, None).await.unwrap();
    tokio::time::sleep(Duration::from_millis(500)).await;
    let kinds: Vec<Kind> = rtc
        .snapshot()
        .await
        .unwrap()
        .tunnels
        .iter()
        .map(|t| t.kind)
        .collect();
    assert_eq!(kinds, vec![Kind::Helper]);
    assert_eq!(link.report()["reconnects"], 0);
    task.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn microphone_packets_reach_the_helpers_player() {
    let p = primary(false).await;
    let mic = crate::mic::Mic::new(
        crate::mic::Route::Helper(p.link.clone()),
        Source::Helper,
        "test",
    );
    // No helper yet: not ready, packets dropped.
    assert!(!mic.status().ready);
    let (mut h, _mock) = helper_for(&p, LinkKey::of(&p.id, 0));
    // The null card on simulated time: the host reads as the packets come, so a thread run
    // late under load is no xrun or underrun (`mic::sim`).
    let (player, clock) = crate::mic::sim::player();
    let player = Arc::new(player);
    let _host = {
        let player = player.clone();
        crate::mic::sim::Host::start(clock, move || player.status().packets)
    };
    h.mic = Some(player.clone());
    h.offered.microphone = Some(serde_json::json!({ "rate": 48000, "channels": 1 }));
    let task = tokio::spawn(helper::run(h));
    wait_online(&p.link, true, Duration::from_secs(10))
        .await
        .expect("helper connects");
    let st = mic.status();
    assert!(st.ready, "{st:?}");
    mic.set("page", true);
    let mut enc = crate::audio::opus::Encoder::new(1, 32, 5).unwrap();
    let mut buf = vec![0u8; 1500];
    let t0 = Instant::now();
    for i in 0..100u32 {
        let pcm: Vec<i16> = (0..960u32)
            .map(|k| {
                let t = f64::from(i * 960 + k) / 48_000.0;
                (3277.0 * (2.0 * std::f64::consts::PI * 440.0 * t).sin()) as i16
            })
            .collect();
        let n = enc.encode(&pcm, &mut buf).unwrap();
        if let Some(d) = Duration::from_millis(u64::from(i) * 20).checked_sub(t0.elapsed()) {
            tokio::time::sleep(d).await;
        }
        mic.packet(
            "page",
            crate::mic::player::MicPacket {
                seq: i as u16,
                ts: i * 960,
                data: buf[..n].to_vec(),
            },
        );
    }
    tokio::time::sleep(crate::mic::player::IDLE + Duration::from_millis(500)).await;
    let s = player.status();
    println!("{s:?}");
    assert_eq!(mic.status().dropped, 0);
    assert_eq!(s.packets, 100);
    assert_eq!((s.late, s.concealed, s.underruns, s.xruns), (0, 0, 0, 0));
    let p50 = s.latency_ms_p50.unwrap();
    assert!((35.0..=65.0).contains(&p50), "median latency {p50} ms");
    let peak = s.peak_dbfs.unwrap();
    assert!((-23.0..=-17.0).contains(&peak), "peak {peak} dBFS");
    task.abort();
}

/// A helper that plays the microphone (into nothing, in real time).
fn helper_with_mic(p: &Primary) -> (Helper, Arc<MockHid>, Arc<crate::mic::player::Player>) {
    let (mut h, mock) = helper_for(p, LinkKey::of(&p.id, 0));
    let player = Arc::new(
        crate::mic::MicConfig {
            device: "null".into(),
            ..Default::default()
        }
        .player()
        .unwrap(),
    );
    h.mic = Some(player.clone());
    h.offered.microphone = Some(serde_json::json!({ "rate": 48000, "channels": 1 }));
    (h, mock, player)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_helper_without_a_microphone_gets_no_microphone_packets() {
    let p = primary(false).await;
    let mic = crate::mic::Mic::new(
        crate::mic::Route::Helper(p.link.clone()),
        Source::Helper,
        "test",
    );
    // The helper has a player but does not offer the microphone (no UAC2 function).
    let (mut h, _mock, player) = helper_with_mic(&p);
    h.offered.microphone = None;
    let task = tokio::spawn(helper::run(h));
    wait_online(&p.link, true, Duration::from_secs(10))
        .await
        .expect("helper connects");
    let st = mic.status();
    assert!(!st.ready);
    assert_eq!(
        st.reason.as_deref(),
        Some(super::primary::MIC_NOT_OFFERED),
        "{st:?}"
    );
    mic.set("page", true);
    for i in 0..20u16 {
        mic.packet(
            "page",
            crate::mic::player::MicPacket {
                seq: i,
                ts: u32::from(i) * 960,
                data: vec![0xF8, 0xFF, 0xFE],
            },
        );
    }
    tokio::time::sleep(Duration::from_millis(300)).await;
    let st = mic.status();
    assert_eq!(
        (st.packets, st.dropped, st.drops.no_destination),
        (20, 20, 20)
    );
    assert_eq!(player.status().packets, 0, "nothing on channel 3");
    task.abort();
}

/// After a stall with the microphone sending, keyboard input is not held back by audio: it is
/// handed to SCTP at once, the audio waiting ahead of it stays within the media window, the
/// oldest audio is dropped (and counted), and the key arrives as soon as the link drains.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn microphone_audio_never_holds_up_input_after_a_stall() {
    use crate::webrtc::tunnel::{MEDIA_HELD, MEDIA_WINDOW};
    let p = primary(false).await;
    let mic = crate::mic::Mic::new(
        crate::mic::Route::Helper(p.link.clone()),
        Source::Helper,
        "test",
    );
    let (h, mock, _player) = helper_with_mic(&p);
    let stall = h.stall.clone();
    let task = tokio::spawn(helper::run(h));
    wait_online(&p.link, true, Duration::from_secs(10))
        .await
        .expect("helper connects");
    assert!(mic.status().ready);
    mic.set("page", true);
    // 400-byte packets every 5 ms: 80 kB/s, far above what the window lets through a stall.
    const PKT: usize = 400;
    let stop = Arc::new(AtomicBool::new(false));
    let sender = {
        let (mic, stop) = (mic.clone(), stop.clone());
        std::thread::spawn(move || {
            let mut i = 0u32;
            while !stop.load(Ordering::Acquire) {
                mic.packet(
                    "page",
                    crate::mic::player::MicPacket {
                        seq: i as u16,
                        ts: i * 240,
                        data: vec![0x55; PKT],
                    },
                );
                i += 1;
                std::thread::sleep(Duration::from_millis(5));
            }
        })
    };
    tokio::time::sleep(Duration::from_millis(300)).await;
    stall.store(true, Ordering::Release);
    tokio::time::sleep(Duration::from_millis(600)).await;
    let sent = p.link.report()["events_sent"].as_u64().unwrap();
    let a = key("KeyA");
    p.link.hid().key(a, true);
    wait_for(Duration::from_millis(200), || {
        p.link.report()["events_sent"].as_u64().unwrap() > sent
    })
    .await
    .expect("the key goes into SCTP during the stall, not behind audio");
    tokio::time::sleep(Duration::from_millis(400)).await;
    let st = mic.status();
    let backlog = st.link_backlog_bytes.expect("a link");
    println!(
        "during the stall: mic backlog {backlog} bytes, {} dropped on the link",
        st.drops.link_backlog
    );
    assert!(
        backlog <= MEDIA_WINDOW + MEDIA_HELD + PKT + 64,
        "mic backlog {backlog} bytes"
    );
    assert!(st.drops.link_backlog > 0, "{st:?}");
    assert_eq!(st.drops.no_destination, 0, "{st:?}");
    let t = Instant::now();
    stall.store(false, Ordering::Release);
    let down = HidEvent::Key { key: a, down: true };
    wait_for(Duration::from_secs(2), || mock.events().contains(&down))
        .await
        .expect("the key arrives once the link drains");
    println!(
        "key arrived {} ms after the stall ended",
        t.elapsed().as_millis()
    );
    assert!(t.elapsed() < Duration::from_millis(1000));
    stop.store(true, Ordering::Release);
    sender.join().unwrap();
    assert_eq!(p.link.report()["reconnects"], 0, "the link stayed up");
    task.abort();
}

/// A helper with a camera: an emulated host that streams `w`x`h` at 30 fps.
fn helper_with_camera(
    p: &Primary,
    w: u16,
    h: u16,
) -> (Helper, Arc<MockHid>, Arc<crate::camera::uvc::Sink>) {
    let (mut hp, mock) = helper_for(p, LinkKey::of(&p.id, 0));
    let sink = crate::camera::CameraConfig {
        device: "null".into(),
        sizes: vec![format!("{w}x{h}")],
        fps: vec![30],
        ..Default::default()
    }
    .null_sink()
    .unwrap();
    hp.camera = Some(sink.clone());
    hp.offered.camera = Some(serde_json::json!({ "format": "mjpeg" }));
    (hp, mock, sink)
}

/// A JPEG of noise (camera-like size), at most `max` bytes.
fn noise_jpeg(w: u16, h: u16, seed: u64, max: usize) -> Vec<u8> {
    let mut r = Lcg(seed);
    let px: Vec<u8> = (0..usize::from(w) * usize::from(h) * 3)
        .map(|_| (r.next() >> 8) as u8)
        .collect();
    for q in [70, 50, 30, 15, 5] {
        let j = crate::camera::uvc::compress_rgb(&px, usize::from(w), usize::from(h), q).unwrap();
        if j.len() <= max {
            return j;
        }
    }
    panic!("no quality fits {max} bytes");
}

async fn camera_streaming(cam: &crate::camera::Camera, w: u16, h: u16) {
    let mut host = cam.host();
    wait_for(Duration::from_secs(5), || {
        let s = host.borrow_and_update().clone();
        s.streaming && s.width == Some(w) && s.height == Some(h)
    })
    .await
    .expect("the helper says its host streams");
}

/// Browser frames go primary -> link channel 4 -> the helper's UVC sink: every frame arrives,
/// in order, and is handed to the host with a small delay; the helper reports its figures.
///
/// The sink samples the newest frame on its own 30 fps clock (a newer frame replaces one the
/// host has not taken yet, by design), so a free-running 30 fps sender loses a frame whenever
/// two arrive within one tick: scheduling jitter decides how many, and a loaded machine lost
/// up to 9 of 60. Each frame is therefore sent once the sink has handed the previous one to
/// the host: the frames still flow at the host's rate, and a frame lost, held or replaced on
/// the way fails the test instead of being absorbed by a margin.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn camera_frames_reach_the_helpers_sink() {
    let p = primary(false).await;
    let cam = crate::camera::Camera::new(
        crate::camera::Route::Helper(p.link.clone()),
        Source::Helper,
        "test",
        vec![],
    );
    let id = cam.take("page");
    // No helper yet: nowhere to send.
    let j = noise_jpeg(320, 240, 1, 40_000);
    let f = |seq: u32, j: &[u8]| {
        crate::camera::Frame::new(seq, 320, 240, crate::camera::uvc::wall_ms(), j).data
    };
    assert_eq!(
        cam.frame(id, f(1, &j)),
        Err(crate::camera::CameraDrop::NoDestination)
    );
    let (h, _mock, sink) = helper_with_camera(&p, 320, 240);
    let task = tokio::spawn(helper::run(h));
    wait_online(&p.link, true, Duration::from_secs(10))
        .await
        .expect("helper connects");
    camera_streaming(&cam, 320, 240).await;
    assert!(cam.status().ready);
    let frames: Vec<Vec<u8>> = (0..4)
        .map(|i| noise_jpeg(320, 240, 10 + i, 40_000))
        .collect();
    let t0 = Instant::now();
    for i in 0..60u32 {
        cam.frame(id, f(i + 2, &frames[i as usize % 4])).unwrap();
        let n = u64::from(i) + 1;
        wait_for(Duration::from_secs(2), || sink.status().frames_sent >= n)
            .await
            .unwrap_or_else(|| panic!("frame {n} reaches the host: {:?}", sink.status()));
    }
    let s = sink.status();
    let st = cam.status();
    println!(
        "60 frames in {} ms\nsink {s:?}\nrouter drops {:?}",
        t0.elapsed().as_millis(),
        st.drops
    );
    assert_eq!(s.frames_sent, 60, "{s:?}");
    assert_eq!(s.wrong_size, 0, "{s:?}");
    assert_eq!(st.drops.link_backlog, 0, "{st:?}");
    let lat = s.latency_ms_p50.unwrap();
    assert!(lat < 80.0, "median latency {lat} ms");
    // The primary shows the helper's figures after its next health message.
    let every = crate::link::helper::HEALTH_EVERY;
    wait_for(every * 2, || {
        cam.status()
            .host
            .is_some_and(|h| h.streaming && h.frames_sent == 60)
    })
    .await
    .unwrap_or_else(|| panic!("helper camera figures: {:?}", cam.status().host));
    task.abort();
}

/// After a stall with camera frames flowing, a key is handed to SCTP at once (not behind
/// pictures), the camera backlog stays within the window and two frames, older frames are
/// replaced (latest frame wins), and once the link drains the key and then the newest frame
/// arrive.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn camera_frames_never_hold_up_input_after_a_stall() {
    use crate::webrtc::tunnel::CAMERA_WINDOW;
    let p = primary(false).await;
    let cam = crate::camera::Camera::new(
        crate::camera::Route::Helper(p.link.clone()),
        Source::Helper,
        "test",
        vec![],
    );
    let (h, mock, sink) = helper_with_camera(&p, 640, 480);
    let stall = h.stall.clone();
    let task = tokio::spawn(helper::run(h));
    wait_online(&p.link, true, Duration::from_secs(10))
        .await
        .expect("helper connects");
    camera_streaming(&cam, 640, 480).await;
    let id = cam.take("page");
    let big: Vec<Vec<u8>> = (0..3)
        .map(|i| noise_jpeg(640, 480, 100 + i, 120_000))
        .collect();
    let max = big.iter().map(Vec::len).max().unwrap();
    let stop = Arc::new(AtomicBool::new(false));
    let last_seq = Arc::new(std::sync::atomic::AtomicU32::new(0));
    let sender = {
        let (cam, stop, last_seq, big) = (cam.clone(), stop.clone(), last_seq.clone(), big.clone());
        std::thread::spawn(move || {
            let mut i = 0u32;
            while !stop.load(Ordering::Acquire) {
                i += 1;
                let d = crate::camera::Frame::new(
                    i,
                    640,
                    480,
                    crate::camera::uvc::wall_ms(),
                    &big[i as usize % 3],
                )
                .data;
                if cam.frame(id, d).is_ok() {
                    last_seq.store(i, Ordering::Release);
                }
                std::thread::sleep(Duration::from_millis(33));
            }
        })
    };
    tokio::time::sleep(Duration::from_millis(500)).await;
    stall.store(true, Ordering::Release);
    tokio::time::sleep(Duration::from_millis(600)).await;
    let sent = p.link.report()["events_sent"].as_u64().unwrap();
    let a = key("KeyA");
    p.link.hid().key(a, true);
    wait_for(Duration::from_millis(200), || {
        p.link.report()["events_sent"].as_u64().unwrap() > sent
    })
    .await
    .expect("the key goes into SCTP during the stall, not behind pictures");
    tokio::time::sleep(Duration::from_millis(400)).await;
    let st = cam.status();
    let backlog = st.link_backlog_bytes.expect("a link");
    println!(
        "during the stall: camera backlog {backlog} bytes (frames up to {max}), {} replaced",
        st.drops.link_backlog
    );
    assert!(
        backlog <= CAMERA_WINDOW + 2 * (max + 24) + crate::remote::chunk::MAX_MESSAGE,
        "camera backlog {backlog} bytes"
    );
    assert!(st.drops.link_backlog > 0, "{st:?}");
    stop.store(true, Ordering::Release);
    sender.join().unwrap();
    assert!(last_seq.load(Ordering::Acquire) > 0);
    let t = Instant::now();
    stall.store(false, Ordering::Release);
    let down = HidEvent::Key { key: a, down: true };
    wait_for(Duration::from_secs(2), || mock.events().contains(&down))
        .await
        .expect("the key arrives once the link drains");
    let key_ms = t.elapsed().as_millis();
    let before = sink.status().frames_sent;
    wait_for(Duration::from_secs(3), || {
        sink.status().frames_sent > before
    })
    .await
    .expect("the newest frame arrives after the stall");
    println!(
        "key arrived {key_ms} ms after the stall ended, the newest frame {} ms",
        t.elapsed().as_millis()
    );
    assert!(key_ms < 1000);
    assert_eq!(p.link.report()["reconnects"], 0, "the link stayed up");
    task.abort();
}

/// On a slow link (the helper reads 1 Mbit/s) with a page sending large camera frames as fast as
/// its acks let it, keyboard input never waits long behind pictures: the camera keeps to its
/// link budget (`camera.link_kbps`, the acks are held back) and to its small window in SCTP, so
/// each key reaches the helper within 200 ms, while frames still flow.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn keys_are_not_held_up_by_camera_frames_on_a_slow_link() {
    let p = primary(false).await;
    let cam = crate::camera::Camera::new(
        crate::camera::Route::Helper(p.link.clone()),
        Source::Helper,
        "test",
        vec![],
    );
    cam.set_link_kbps(500);
    let (h, mock, sink) = helper_with_camera(&p, 640, 480);
    h.read_bps.store(125_000, Ordering::Relaxed);
    let task = tokio::spawn(helper::run(h));
    wait_online(&p.link, true, Duration::from_secs(10))
        .await
        .expect("helper connects");
    camera_streaming(&cam, 640, 480).await;
    let id = cam.take("page");
    let big: Vec<Vec<u8>> = (0..3)
        .map(|i| noise_jpeg(640, 480, 200 + i, 60_000))
        .collect();
    let stop = Arc::new(AtomicBool::new(false));
    // A page with the browser's window: two frames unacked, the ack after `ack_wait`.
    let page = {
        let (cam, stop, big) = (cam.clone(), stop.clone(), big.clone());
        tokio::spawn(async move {
            let mut acks: std::collections::VecDeque<tokio::time::Instant> = Default::default();
            let mut i = 0u32;
            while !stop.load(Ordering::Acquire) {
                while acks.len() >= 2 {
                    let at = acks.pop_front().unwrap();
                    tokio::time::sleep_until(at).await;
                }
                i += 1;
                let d = crate::camera::Frame::new(
                    i,
                    640,
                    480,
                    crate::camera::uvc::wall_ms(),
                    &big[i as usize % 3],
                )
                .data;
                let _ = cam.frame(id, d);
                acks.push_back(tokio::time::Instant::now() + cam.ack_wait());
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
    };
    tokio::time::sleep(Duration::from_millis(1500)).await;
    let a = key("KeyA");
    let mut lat = Vec::new();
    for n in 0..20 {
        let before = mock.events().len();
        let t = Instant::now();
        p.link.hid().key(a, n % 2 == 0);
        wait_for(Duration::from_secs(3), || mock.events().len() > before)
            .await
            .expect("the key arrives");
        lat.push(t.elapsed());
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    stop.store(true, Ordering::Release);
    let _ = page.await;
    lat.sort();
    let st = cam.status();
    let s = sink.status();
    println!(
        "key latency median {} ms, max {} ms; frames to the helper {}, link budget drops {}, \
         replaced on the link {}",
        lat[lat.len() / 2].as_millis(),
        lat[lat.len() - 1].as_millis(),
        s.frames_sent,
        st.drops.link_budget,
        st.drops.link_backlog
    );
    assert!(
        lat[lat.len() - 1] < Duration::from_millis(200),
        "key latency {lat:?}"
    );
    assert!(s.frames_sent >= 4, "frames still flow: {s:?}");
    assert_eq!(
        st.drops.link_budget, 0,
        "the page keeps to its acks: {st:?}"
    );
    assert_eq!(p.link.report()["reconnects"], 0, "the link stayed up");
    task.abort();
}

/// The link to the helper drops while the camera streams and comes back: meanwhile the page is
/// told the target does not stream (frames are not sent) and the helper's host gets the
/// "no camera" picture; once the helper is back the camera is ready and streaming again
/// without anything done on the page, and new frames reach the sink.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_camera_comes_back_after_the_link_drops() {
    let p = primary(false).await;
    let cam = crate::camera::Camera::new(
        crate::camera::Route::Helper(p.link.clone()),
        Source::Helper,
        "test",
        vec![],
    );
    let (h, _mock, sink) = helper_with_camera(&p, 320, 240);
    let stall = h.stall.clone();
    let task = tokio::spawn(helper::run(h));
    wait_online(&p.link, true, Duration::from_secs(10))
        .await
        .expect("helper connects");
    camera_streaming(&cam, 320, 240).await;
    let id = cam.take("page");
    let j = noise_jpeg(320, 240, 7, 20_000);
    let send = |seq: u32| {
        cam.frame(
            id,
            crate::camera::Frame::new(seq, 320, 240, crate::camera::uvc::wall_ms(), &j).data,
        )
    };
    let mut seq = 0u32;
    for _ in 0..10 {
        seq += 1;
        send(seq).unwrap();
        tokio::time::sleep(Duration::from_millis(33)).await;
    }
    wait_for(Duration::from_secs(2), || sink.status().frames_sent >= 5)
        .await
        .expect("frames before the drop");
    stall.store(true, Ordering::Release);
    let mut host = cam.host();
    wait_for(Duration::from_secs(6), || {
        !host.borrow_and_update().streaming
    })
    .await
    .expect("the page is told the target does not stream while the link is down");
    assert!(
        cam.ready().is_err(),
        "no destination while the helper is gone"
    );
    seq += 1;
    assert!(send(seq).is_err());
    let ph = sink.status().placeholder;
    wait_for(Duration::from_secs(3), || sink.status().placeholder > ph)
        .await
        .expect("the helper's host gets the \"no camera\" picture meanwhile");
    let st = sink.status();
    assert!(
        st.streaming,
        "the target keeps its stream (no re-enumeration): {st:?}"
    );
    stall.store(false, Ordering::Release);
    wait_online(&p.link, true, Duration::from_secs(20))
        .await
        .expect("the helper reconnects");
    camera_streaming(&cam, 320, 240).await;
    assert!(cam.ready().is_ok());
    let before = sink.status().frames_sent;
    for _ in 0..10 {
        seq += 1;
        let _ = send(seq);
        tokio::time::sleep(Duration::from_millis(33)).await;
    }
    wait_for(Duration::from_secs(3), || {
        sink.status().frames_sent >= before + 5
    })
    .await
    .expect("new frames reach the sink after the reconnect");
    assert_eq!(sink.status().streams, 1, "one stream all along");
    task.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn reset_on_the_primary_is_done_by_the_helpers_backend() {
    let p = primary(false).await;
    // No helper yet: refused at once, with the reason.
    let routed = RoutedHid::new(Some(p.link.hid()), Some(p.link.hid()));
    let e = routed.reset(ResetLevel::Reset).err().unwrap();
    assert_eq!(e.code(), "helper_not_connected");
    let st = routed.stats();
    assert_eq!(st.reset_by.as_deref(), Some("helper"));
    assert!(st.reset_levels.is_empty() && !st.can_reset);

    let (h, mock) = helper_for(&p, LinkKey::of(&p.id, 0));
    let stall = h.stall.clone();
    let task = tokio::spawn(helper::run(h));
    wait_online(&p.link, true, Duration::from_secs(10))
        .await
        .expect("helper connects");
    // The helper's own levels reach the primary with its hid_stats.
    wait_for(Duration::from_secs(5), || {
        routed.stats().reset_levels == vec![ResetLevel::Reset]
    })
    .await
    .expect("the helper's reset levels arrive");

    let t = Instant::now();
    let r = tokio::time::timeout(
        Duration::from_secs(5),
        routed.reset(ResetLevel::Reset).unwrap(),
    )
    .await
    .expect("answered")
    .unwrap();
    println!("reset answered in {} ms", t.elapsed().as_millis());
    assert_eq!(r, Ok("released every key and button (mock)".to_string()));
    assert_eq!(mock.resets(), vec![ResetLevel::Reset]);
    assert_eq!(mock.events().last(), Some(&HidEvent::Clear));

    // A refusal on the helper comes back with its code and text.
    let r = routed.reset(ResetLevel::Replug).unwrap().await.unwrap();
    let e = r.unwrap_err();
    assert_eq!(e.code(), "refused");
    assert!(e.to_string().contains("no USB gadget"), "{e}");
    assert_eq!(mock.resets(), vec![ResetLevel::Reset, ResetLevel::Replug]);

    // The helper goes away: refused at once again.
    stall.store(true, Ordering::Relaxed);
    wait_online(&p.link, false, Duration::from_secs(6))
        .await
        .expect("primary notices the stall");
    assert_eq!(
        routed.reset(ResetLevel::Reset).err().unwrap().code(),
        "helper_not_connected"
    );
    task.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_older_helper_gets_a_clear_refusal_not_a_wait() {
    let p = primary(false).await;
    let (mut h, mock) = helper_for(&p, LinkKey::of(&p.id, 0));
    // As an older helper: no "features" in its hello, and `hid_reset` ignored.
    h.hid_reset = false;
    let task = tokio::spawn(helper::run(h));
    wait_online(&p.link, true, Duration::from_secs(10))
        .await
        .expect("helper connects");
    let e = p.link.hid().reset(ResetLevel::Reset).err().unwrap();
    assert_eq!(e.code(), "helper_unsupported");
    assert!(e.to_string().contains("update unkvm on the helper"), "{e}");
    let st = p.link.hid().stats();
    assert!(st.reset_levels.is_empty());
    assert!(st
        .reset_note
        .unwrap()
        .contains("does not support Reset HID"));
    assert!(mock.resets().is_empty());
    task.abort();
}

fn rel_sum(ev: &[HidEvent]) -> (i32, i32) {
    ev.iter().fold((0, 0), |a, e| match e {
        HidEvent::MouseRel { dx, dy } => (a.0 + i32::from(*dx), a.1 + i32::from(*dy)),
        _ => a,
    })
}

fn moves(ev: &[HidEvent]) -> usize {
    ev.iter()
        .filter(|e| matches!(e, HidEvent::MouseRel { .. } | HidEvent::MouseAbs { .. }))
        .count()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn keep_awake_runs_on_the_helper_through_link_drops() {
    use crate::hid::keep_awake::{KeepAwake, Mode, Settings};
    let p = primary(false).await;
    let always = Settings {
        mode: Mode::Always,
        idle_secs: 1,
        ..Default::default()
    };
    // The primary only forwards: its pointer is the helper's.
    let ka = KeepAwake::new(None, always);
    p.link.attach_keep_awake(ka.clone());
    assert!(!ka.status_now().supported);
    let (h, mock) = helper_for(&p, LinkKey::of(&p.id, 0));
    let hk = h.ctrl.keep_awake();
    let stall = h.stall.clone();
    let task = tokio::spawn(helper::run(h));
    wait_online(&p.link, true, Duration::from_secs(10))
        .await
        .expect("helper connects");
    wait_for(Duration::from_secs(5), || {
        let s = ka.status_now();
        s.supported && s.active
    })
    .await
    .expect("the helper circles and says so");
    assert!(moves(&mock.events()) > 0);

    // The link stops: `always` goes on on the helper.
    stall.store(true, Ordering::Release);
    wait_online(&p.link, false, Duration::from_secs(5))
        .await
        .expect("the primary sees the helper go");
    assert!(!ka.status_now().supported);
    assert!(ka.status_now().note.unwrap().contains("not connected"));
    tokio::time::sleep(Duration::from_secs(3)).await; // the helper's session ends too
    let n = moves(&mock.events());
    tokio::time::sleep(Duration::from_millis(1000)).await;
    assert!(hk.status_now().active, "always circles with the link down");
    assert!(moves(&mock.events()) > n);

    // Back: configured again, still circling.
    stall.store(false, Ordering::Release);
    wait_online(&p.link, true, Duration::from_secs(20))
        .await
        .expect("the helper reconnects");
    wait_for(Duration::from_secs(5), || ka.status_now().active)
        .await
        .expect("active again on the primary's status");

    // While streaming: a dropped link stops it (nobody tells the helper about viewers), the
    // new link brings it back.
    ka.set_streaming(true);
    ka.set_settings(Settings {
        mode: Mode::OnStream,
        ..always
    });
    wait_for(Duration::from_secs(5), || {
        hk.settings().mode == Mode::OnStream && hk.status_now().active
    })
    .await
    .expect("on_stream circles while streaming");
    stall.store(true, Ordering::Release);
    wait_for(Duration::from_secs(6), || !hk.status_now().active)
        .await
        .expect("the helper stops when its link ends");
    assert_eq!(rel_sum(&mock.events()), (0, 0), "no drift");
    stall.store(false, Ordering::Release);
    wait_online(&p.link, true, Duration::from_secs(20))
        .await
        .expect("the helper reconnects");
    wait_for(Duration::from_secs(5), || hk.status_now().active)
        .await
        .expect("on_stream again after the reconnect");

    // Input from a viewer stops it at once, without drift; no viewer: quiet.
    p.link.hid().key(key("ShiftLeft"), true);
    p.link.hid().key(key("ShiftLeft"), false);
    wait_for(Duration::from_secs(3), || !hk.status_now().active)
        .await
        .expect("input stops it");
    assert_eq!(rel_sum(&mock.events()), (0, 0), "no drift");
    ka.set_streaming(false);
    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert!(!hk.status_now().active && !ka.status_now().active);
    task.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_older_helper_is_reported_unsupported_for_keep_awake() {
    use crate::hid::keep_awake::{KeepAwake, Mode, Settings};
    let p = primary(false).await;
    let ka = KeepAwake::new(
        None,
        Settings {
            mode: Mode::Always,
            idle_secs: 1,
            ..Default::default()
        },
    );
    p.link.attach_keep_awake(ka.clone());
    let (mut h, mock) = helper_for(&p, LinkKey::of(&p.id, 0));
    // As an older helper: no "keep_awake" feature, the message ignored.
    h.keep_awake = false;
    let task = tokio::spawn(helper::run(h));
    wait_online(&p.link, true, Duration::from_secs(10))
        .await
        .expect("helper connects");
    wait_for(Duration::from_secs(3), || {
        ka.status_now()
            .note
            .is_some_and(|n| n.contains("does not support keep-awake"))
    })
    .await
    .expect("unsupported, with the reason");
    let s = ka.status_now();
    assert!(!s.supported && !s.active);
    assert!(s.note.unwrap().contains("update unkvm on the helper"));
    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert_eq!(moves(&mock.events()), 0);
    task.abort();
}

/// The helper circles (always, 1 s idle), seen on the primary's status.
async fn circling(ka: &crate::hid::keep_awake::KeepAwake, hk: &crate::hid::keep_awake::KeepAwake) {
    wait_for(Duration::from_secs(5), || {
        hk.status_now().active && ka.status_now().active
    })
    .await
    .expect("the helper circles");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn keep_awake_off_stops_the_helper_at_once_and_every_input_kind_pauses_it() {
    use crate::hid::keep_awake::{KeepAwake, Mode, Settings};
    let p = primary(false).await;
    let always = Settings {
        mode: Mode::Always,
        idle_secs: 1,
        ..Default::default()
    };
    let ka = KeepAwake::new(None, always);
    p.link.attach_keep_awake(ka.clone());
    let (h, mock) = helper_for(&p, LinkKey::of(&p.id, 0));
    let hk = h.ctrl.keep_awake();
    let task = tokio::spawn(helper::run(h));
    wait_online(&p.link, true, Duration::from_secs(10))
        .await
        .expect("helper connects");
    let lh: Arc<dyn HidBackend> = p.link.hid();

    // Every kind of input from a viewer (touch taps are an absolute move and a button, drags
    // moves, two-finger scroll the wheel, the touchpad relative moves) stops it at once.
    type Input = (&'static str, Box<dyn Fn()>);
    let inputs: Vec<Input> = vec![
        (
            "absolute move",
            Box::new({
                let lh = lh.clone();
                move || lh.mouse_abs(1200, -800)
            }),
        ),
        (
            "tap",
            Box::new({
                let lh = lh.clone();
                move || {
                    lh.mouse_button(MouseButton::Left, true);
                    lh.mouse_button(MouseButton::Left, false)
                }
            }),
        ),
        (
            "wheel",
            Box::new({
                let lh = lh.clone();
                move || lh.wheel(-1)
            }),
        ),
        (
            "relative move",
            Box::new({
                let lh = lh.clone();
                move || lh.mouse_rel(3, 0)
            }),
        ),
        (
            "key",
            Box::new({
                let lh = lh.clone();
                move || {
                    lh.key(key("ShiftLeft"), true);
                    lh.key(key("ShiftLeft"), false)
                }
            }),
        ),
    ];
    for (what, send) in &inputs {
        circling(&ka, &hk).await;
        send();
        wait_for(Duration::from_millis(500), || !hk.status_now().active)
            .await
            .unwrap_or_else(|| panic!("{what} pauses it"));
        wait_for(Duration::from_secs(1), || !ka.status_now().active)
            .await
            .unwrap_or_else(|| panic!("{what}: the primary shows it paused"));
        // Paused, not just restarted: quiet for most of idle_secs.
        let n = moves(&mock.events());
        tokio::time::sleep(Duration::from_millis(600)).await;
        assert_eq!(moves(&mock.events()), n, "{what}: quiet while idle");
    }

    // always -> off: the helper stops within one move interval, the pointer back where it was.
    for from in [Mode::Always, Mode::OnStream] {
        ka.set_streaming(true);
        ka.set_settings(Settings {
            mode: from,
            ..always
        });
        circling(&ka, &hk).await;
        let t = Instant::now();
        ka.set_settings(Settings {
            mode: Mode::Off,
            ..always
        });
        wait_for(Duration::from_millis(500), || !hk.status_now().active)
            .await
            .unwrap_or_else(|| panic!("{from:?} -> off stops the helper"));
        let stopped = t.elapsed();
        let n = mock.events().len();
        tokio::time::sleep(Duration::from_millis(400)).await;
        assert_eq!(
            mock.events().len(),
            n,
            "{from:?} -> off: no move after it stopped"
        );
        println!(
            "{from:?} -> off: stopped on the helper after {} ms",
            stopped.as_millis()
        );
        wait_for(Duration::from_secs(1), || {
            let s = ka.status_now();
            s.mode == Mode::Off && !s.active
        })
        .await
        .expect("the primary reports off and not active");
        assert_eq!(hk.settings().mode, Mode::Off);
        // Relative circles (and their undo) leave no offset; an absolute one ends at its start.
        let ev = mock.events();
        if let Some(HidEvent::MouseAbs { .. }) = ev
            .iter()
            .rev()
            .find(|e| matches!(e, HidEvent::MouseAbs { .. } | HidEvent::MouseRel { .. }))
        {
            assert_eq!(
                ev.iter()
                    .rev()
                    .find(|e| matches!(e, HidEvent::MouseAbs { .. })),
                Some(&HidEvent::MouseAbs { x: 1200, y: -800 })
            );
        }
    }
    task.abort();
}

// ---- virtual media over the link (docs/virtual-media.md "Over the link") ----

mod media {
    use super::*;
    use crate::media::{tests as mt, Lun, Media};
    use axum::body::{Body, Bytes};
    use axum::http::{Request, StatusCode};
    use std::path::{Path, PathBuf};
    use tower::ServiceExt;

    /// A drive on a fake configfs and its image directory.
    pub(super) struct Drive {
        _t: tempfile::TempDir,
        pub dir: PathBuf,
        pub lun: Lun,
        pub media: Media,
    }

    pub(super) fn drive() -> Drive {
        let t = tempfile::tempdir().unwrap();
        let dir = t.path().join("iso");
        std::fs::create_dir(&dir).unwrap();
        let dir = dir.canonicalize().unwrap();
        let lun = Lun::with_writer(
            mt::fake_lun(t.path(), true),
            mt::kernel_writer(Arc::new(AtomicBool::new(false))),
        );
        let media = Media::ready_with(
            dir.clone(),
            lun.clone(),
            0,
            Arc::new(|_: &Path| false),
            Arc::new(|_: &Path| Ok((1 << 40, 1 << 41))),
            crate::media::PART_TTL,
        );
        Drive {
            _t: t,
            dir,
            lun,
            media,
        }
    }

    pub(super) struct Res {
        pub status: StatusCode,
        pub headers: axum::http::HeaderMap,
        pub json: serde_json::Value,
    }

    pub(super) async fn send(app: &axum::Router, req: Request<Body>) -> Res {
        let r = app.clone().oneshot(req).await.unwrap();
        let (parts, body) = r.into_parts();
        let b = axum::body::to_bytes(body, 1 << 24).await.unwrap();
        Res {
            status: parts.status,
            headers: parts.headers,
            json: serde_json::from_slice(&b).unwrap_or(serde_json::Value::Null),
        }
    }

    /// What `auth::protect` gives every request of a logged-in browser.
    pub(super) fn with_session(r: axum::Router) -> axum::Router {
        r.layer(axum::Extension(crate::auth::Session::standalone()))
    }

    pub(super) fn get(uri: &str) -> Request<Body> {
        Request::get(uri).body(Body::empty()).unwrap()
    }

    pub(super) fn post(uri: &str, v: serde_json::Value) -> Request<Body> {
        Request::post(uri)
            .header("content-type", "application/json")
            .body(Body::from(v.to_string()))
            .unwrap()
    }

    pub(super) fn put(name: &str, data: Vec<u8>) -> Request<Body> {
        Request::put(format!("/api/media/images/{name}"))
            .header("content-length", data.len())
            .header("upload-fingerprint", "fp-1")
            .body(Body::from(data))
            .unwrap()
    }

    pub(super) fn bytes(n: usize, seed: u64) -> Vec<u8> {
        let mut g = Lcg(seed);
        (0..n).map(|_| g.next() as u8).collect()
    }

    /// The fields of a status that differ between two drives on their own.
    fn comparable(mut v: serde_json::Value) -> serde_json::Value {
        for list in ["images", "partial"] {
            if let Some(a) = v[list].as_array_mut() {
                for e in a {
                    e.as_object_mut().unwrap().remove("mtime");
                }
            }
        }
        v
    }

    pub(super) fn helper_with_media(p: &Primary, media: Option<Media>) -> (Helper, Arc<MockHid>) {
        let (mut h, mock) = helper_for(p, LinkKey::of(&p.id, 0));
        h.media = media;
        (h, mock)
    }

    async fn helper_up(
        p: &Primary,
        media: Option<Media>,
    ) -> (Arc<MockHid>, Arc<AtomicBool>, tokio::task::JoinHandle<()>) {
        let (h, mock) = helper_with_media(p, media);
        let stall = h.stall.clone();
        let task = tokio::spawn(helper::run(h));
        wait_online(&p.link, true, Duration::from_secs(10))
            .await
            .expect("helper connects");
        (mock, stall, task)
    }

    /// The same requests on a local drive and through the link to the helper's: the same
    /// status codes, headers that matter and bodies; the helper's drive does what they say.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn requests_through_the_link_answer_as_local_ones() {
        let p = primary(false).await;
        let remote = drive();
        let (_mock, _stall, task) = helper_up(&p, Some(remote.media.clone())).await;
        let fwd = with_session(super::super::media::routes(p.link.media()));
        let near = drive();
        let local = with_session(crate::media::routes(Some(near.media.clone())));
        let img = bytes(300_000, 1);
        let steps: Vec<Box<dyn Fn() -> Request<Body>>> = vec![
            Box::new(|| get("/api/media")),
            Box::new(|| {
                Request::head("/api/media/images/a.iso")
                    .body(Body::empty())
                    .unwrap()
            }),
            Box::new(|| put("a.iso", img.clone())),
            Box::new(|| put("a.iso", img.clone())),
            Box::new(|| {
                Request::head("/api/media/images/a.iso")
                    .body(Body::empty())
                    .unwrap()
            }),
            Box::new(|| put("../x.iso", vec![1, 2, 3])),
            Box::new(|| {
                post(
                    "/api/media/insert",
                    serde_json::json!({ "name": "a.iso", "mode": "cd" }),
                )
            }),
            Box::new(|| get("/api/media")),
            Box::new(|| {
                Request::delete("/api/media/images/a.iso")
                    .body(Body::empty())
                    .unwrap()
            }),
            Box::new(|| {
                post(
                    "/api/media/insert",
                    serde_json::json!({ "name": "nope.iso" }),
                )
            }),
            Box::new(|| post("/api/media/eject", serde_json::json!({}))),
            Box::new(|| {
                Request::delete("/api/media/images/a.iso")
                    .body(Body::empty())
                    .unwrap()
            }),
            Box::new(|| get("/api/media")),
        ];
        let mut statuses = vec![];
        for (n, step) in steps.iter().enumerate() {
            let a = send(&local, step()).await;
            let b = send(&fwd, step()).await;
            assert_eq!(a.status, b.status, "step {n}: {:?} / {:?}", a.json, b.json);
            assert_eq!(
                comparable(a.json.clone()),
                comparable(b.json.clone()),
                "step {n}"
            );
            for h in [
                "content-type",
                "upload-offset",
                "upload-complete",
                "upload-total",
                "upload-fingerprint",
            ] {
                assert_eq!(a.headers.get(h), b.headers.get(h), "step {n}: {h}");
            }
            statuses.push(b.status.as_u16());
            // The helper's drive did what the answer says.
            if n == 6 {
                assert_eq!(remote.lun.file().unwrap(), remote.dir.join("a.iso"));
            }
            if n == 10 {
                assert_eq!(remote.lun.file(), None);
            }
        }
        assert_eq!(
            statuses,
            [200, 404, 201, 409, 200, 404, 200, 200, 409, 404, 200, 204, 200]
        );
        assert!(!remote.dir.join("a.iso").exists());
        task.abort();
    }

    /// No helper, an older helper and a helper without `[media] isodir`: unavailable with a
    /// clear reason, never a wait.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn without_a_helper_that_serves_it_media_is_off_with_the_reason() {
        let p = primary(false).await;
        let fwd = with_session(super::super::media::routes(p.link.media()));
        let t = Instant::now();
        let s = send(&fwd, get("/api/media")).await;
        assert_eq!(s.status, StatusCode::OK);
        assert_eq!(s.json["available"], false);
        assert_eq!(s.json["code"], "helper_offline");
        assert!(s.json["reason"].as_str().unwrap().contains("not connected"));
        let e = send(&fwd, post("/api/media/eject", serde_json::json!({}))).await;
        assert_eq!(e.status, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(e.json["code"], "helper_offline");
        let u = send(&fwd, put("a.iso", vec![0; 10])).await;
        assert_eq!(u.status, StatusCode::SERVICE_UNAVAILABLE);
        assert!(t.elapsed() < Duration::from_millis(500));

        // An older helper (no `media` feature).
        let (_m, _s, task) = helper_up(&p, None).await;
        let s = send(&fwd, get("/api/media")).await;
        assert_eq!(s.json["code"], "helper_unsupported");
        assert!(
            s.json["reason"]
                .as_str()
                .unwrap()
                .contains("update unkvm on the helper"),
            "{}",
            s.json
        );
        task.abort();
        wait_online(&p.link, false, Duration::from_secs(6))
            .await
            .expect("gone");

        // A helper without [media] isodir: its own answer.
        let off = Media::off(
            "not_configured",
            "virtual media is off on the USB helper: set [media] isodir",
        );
        let (_m, _s, task) = helper_up(&p, Some(off)).await;
        let s = send(&fwd, get("/api/media")).await;
        assert_eq!(s.json["available"], false);
        assert_eq!(s.json["code"], "not_configured");
        assert!(s.json["reason"].as_str().unwrap().contains("USB helper"));
        task.abort();
    }

    /// The link drops in the middle of an upload: the browser gets 503 `helper_offline`, the
    /// helper keeps what arrived in the `.part`, and once the helper is back the upload
    /// continues from `HEAD`'s offset through the primary to the whole image.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn an_upload_cut_by_the_link_resumes_through_the_primary() {
        let p = primary(false).await;
        let d = drive();
        let (_mock, stall, task) = helper_up(&p, Some(d.media.clone())).await;
        let fwd = with_session(super::super::media::routes(p.link.media()));
        let total = 3 << 20;
        let img = bytes(total, 7);
        let (tx, body) = mt::chan_body();
        let req = Request::put("/api/media/images/big.iso")
            .header("content-length", total)
            .header("upload-fingerprint", "fp-big")
            .body(body)
            .unwrap();
        let app = fwd.clone();
        let put = tokio::spawn(async move { send(&app, req).await });
        // A first part arrives on the helper.
        for c in img[..1 << 20].chunks(64 * 1024) {
            tx.send(Ok(Bytes::copy_from_slice(c))).await.unwrap();
        }
        let part = d.dir.join("big.iso.part");
        wait_for(Duration::from_secs(10), || {
            std::fs::metadata(&part).is_ok_and(|m| m.len() >= 512 * 1024)
        })
        .await
        .expect("the first part reaches the helper's disk");
        // The link stops.
        stall.store(true, Ordering::Release);
        let r = tokio::time::timeout(Duration::from_secs(8), put)
            .await
            .expect("the browser gets an answer")
            .unwrap();
        assert_eq!(r.status, StatusCode::SERVICE_UNAVAILABLE, "{}", r.json);
        assert_eq!(r.json["code"], "helper_offline");
        drop(tx);
        // Meanwhile: unavailable, with the reason.
        let s = send(&fwd, get("/api/media")).await;
        assert_eq!(s.json["code"], "helper_offline");
        stall.store(false, Ordering::Release);
        wait_online(&p.link, true, Duration::from_secs(20))
            .await
            .expect("the helper reconnects");
        // The client's resume: HEAD, then the rest from there.
        let h = send(
            &fwd,
            Request::head("/api/media/images/big.iso")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(h.status, StatusCode::OK);
        assert_eq!(h.headers["upload-total"], total.to_string().as_str());
        assert_eq!(h.headers["upload-fingerprint"], "fp-big");
        let at: usize = h.headers["upload-offset"]
            .to_str()
            .unwrap()
            .parse()
            .unwrap();
        assert!((512 * 1024..=1 << 20).contains(&at), "offset {at}");
        // Another file under that name is refused as in local mode.
        let wrong = send(
            &fwd,
            Request::put("/api/media/images/big.iso")
                .header("content-range", format!("bytes {at}-{}/{total}", total - 1))
                .header("upload-fingerprint", "fp-other")
                .body(Body::from(img[at..].to_vec()))
                .unwrap(),
        )
        .await;
        assert_eq!(wrong.status, StatusCode::CONFLICT);
        assert_eq!(wrong.json["code"], "mismatch");
        let rest = send(
            &fwd,
            Request::put("/api/media/images/big.iso")
                .header("content-range", format!("bytes {at}-{}/{total}", total - 1))
                .header("upload-fingerprint", "fp-big")
                .body(Body::from(img[at..].to_vec()))
                .unwrap(),
        )
        .await;
        assert_eq!(rest.status, StatusCode::CREATED, "{}", rest.json);
        assert_eq!(std::fs::read(d.dir.join("big.iso")).unwrap(), img);
        assert!(!part.exists());
        task.abort();
    }

    /// Keys still go through within a bounded time while an upload fills the link (a slow
    /// link: the helper reads 1 MB/s), and the upload still moves.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn keys_are_not_held_up_by_an_upload() {
        let p = primary(false).await;
        let d = drive();
        let (h, mock) = helper_with_media(&p, Some(d.media.clone()));
        h.read_bps.store(1_000_000, Ordering::Relaxed);
        let task = tokio::spawn(helper::run(h));
        wait_online(&p.link, true, Duration::from_secs(10))
            .await
            .expect("helper connects");
        let fwd = with_session(super::super::media::routes(p.link.media()));
        let total = 6 << 20;
        let img = bytes(total, 3);
        let req = put("slow.iso", img.clone());
        let app = fwd.clone();
        let t0 = Instant::now();
        let up = tokio::spawn(async move { send(&app, req).await });
        tokio::time::sleep(Duration::from_millis(500)).await;
        let a = key("KeyA");
        let mut lat = Vec::new();
        for n in 0..20 {
            let before = mock.events().len();
            let t = Instant::now();
            p.link.hid().key(a, n % 2 == 0);
            wait_for(Duration::from_secs(3), || mock.events().len() > before)
                .await
                .expect("the key arrives");
            lat.push(t.elapsed());
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        let during = std::fs::metadata(d.dir.join("slow.iso.part")).map_or(0, |m| m.len());
        let r = tokio::time::timeout(Duration::from_secs(30), up)
            .await
            .expect("the upload ends")
            .unwrap();
        lat.sort();
        println!(
            "key latency median {} ms, max {} ms during the upload; {total} B in {} ms",
            lat[lat.len() / 2].as_millis(),
            lat[lat.len() - 1].as_millis(),
            t0.elapsed().as_millis()
        );
        assert_eq!(r.status, StatusCode::CREATED, "{}", r.json);
        assert!(
            during > 0 && (during as usize) < total,
            "the keys went during the upload: {during}"
        );
        // A key waits behind at most BULK_WINDOW of the upload: 33 ms at 1 MB/s.
        assert!(
            lat[lat.len() - 1] < Duration::from_millis(150),
            "key latency {lat:?}"
        );
        assert_eq!(std::fs::read(d.dir.join("slow.iso")).unwrap(), img);
        assert_eq!(p.link.report()["reconnects"], 0, "the link stayed up");
        task.abort();
    }
}
