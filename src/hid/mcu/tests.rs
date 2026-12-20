// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Ahmet OZER

use super::proto::{crc16, Command, REQUEST_PING, REQUEST_REPEAT};
use super::*;
use std::os::fd::RawFd;

/// Pseudo-terminal pair; the test thread plays the MCU on the master side.
struct FakeMcu {
    path: String,
    stop: Arc<AtomicBool>,
    th: Option<JoinHandle<()>>,
    slave: RawFd,
    seen: Arc<Mutex<Vec<[u8; 8]>>>,
}

type Handler = Box<dyn FnMut(&[u8; 8], usize) -> Vec<u8> + Send>;

fn with_crc(mut v: Vec<u8>) -> Vec<u8> {
    let c = crc16(&v).to_be_bytes();
    v.extend(c);
    v
}
/// 8-byte response like the Pico firmware: 0x34, pong, outputs1, outputs2, 0, 0, crc.
fn resp8(pong: u8, o1: u8, o2: u8) -> Vec<u8> {
    with_crc(vec![0x34, pong, o1, o2, 0, 0])
}
fn legacy() -> Vec<u8> {
    with_crc(vec![0x33, 0x20])
}
fn err8(code: u8) -> Vec<u8> {
    with_crc(vec![0x34, code, 0, 0, 0, 0])
}

impl FakeMcu {
    fn new(mut handler: Handler) -> Self {
        let (mut m, mut s) = (0, 0);
        let mut name = [0 as libc::c_char; 128];
        unsafe {
            assert_eq!(
                libc::openpty(
                    &mut m,
                    &mut s,
                    name.as_mut_ptr(),
                    std::ptr::null(),
                    std::ptr::null()
                ),
                0
            );
            let mut t: libc::termios = std::mem::zeroed();
            libc::tcgetattr(s, &mut t);
            libc::cfmakeraw(&mut t);
            libc::tcsetattr(s, libc::TCSANOW, &t);
        }
        let path = unsafe { std::ffi::CStr::from_ptr(name.as_ptr()) }
            .to_str()
            .unwrap()
            .to_string();
        let stop = Arc::new(AtomicBool::new(false));
        let seen = Arc::new(Mutex::new(Vec::new()));
        let (st, sn) = (stop.clone(), seen.clone());
        let th = std::thread::spawn(move || {
            let mut buf: Vec<u8> = Vec::new();
            let mut n = 0usize;
            while !st.load(Ordering::Relaxed) {
                let mut p = libc::pollfd {
                    fd: m,
                    events: libc::POLLIN,
                    revents: 0,
                };
                if unsafe { libc::poll(&mut p, 1, 20) } <= 0 {
                    continue;
                }
                let mut tmp = [0u8; 64];
                let k = unsafe { libc::read(m, tmp.as_mut_ptr().cast(), tmp.len()) };
                if k <= 0 {
                    continue;
                }
                buf.extend_from_slice(&tmp[..k as usize]);
                while buf.len() >= 8 {
                    let req: [u8; 8] = buf[..8].try_into().unwrap();
                    buf.drain(..8);
                    sn.lock().unwrap().push(req);
                    let r = handler(&req, n);
                    n += 1;
                    if !r.is_empty() {
                        unsafe { libc::write(m, r.as_ptr().cast(), r.len()) };
                    }
                }
            }
            unsafe { libc::close(m) };
        });
        Self {
            path,
            stop,
            th: Some(th),
            slave: s,
            seen,
        }
    }
    fn requests(&self) -> Vec<[u8; 8]> {
        self.seen.lock().unwrap().clone()
    }
    fn hid(&self) -> McuHid {
        let phy = SerialPhy {
            path: self.path.clone(),
            speed: 115_200,
            read_timeout: Duration::from_millis(150),
        };
        let p = McuParams {
            retries_delay: Duration::from_millis(10),
            idle_ping: Duration::from_millis(20),
            device_wait_delay: Duration::from_millis(20),
            error_pause: Duration::from_millis(20),
            ..McuParams::default()
        };
        McuHid::with_phy(phy, p, None)
    }
}

impl Drop for FakeMcu {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(t) = self.th.take() {
            let _ = t.join();
        }
        unsafe { libc::close(self.slave) };
    }
}

fn wait_for(rx: &mut watch::Receiver<HidState>, f: impl Fn(&HidState) -> bool) -> HidState {
    let end = Instant::now() + Duration::from_secs(5);
    loop {
        let s = rx.borrow().clone();
        if f(&s) {
            return s;
        }
        assert!(Instant::now() < end, "state never matched; last = {s:?}");
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn wait_requests(m: &FakeMcu, f: impl Fn(&[[u8; 8]]) -> bool) -> Vec<[u8; 8]> {
    let end = Instant::now() + Duration::from_secs(5);
    loop {
        let r = m.requests();
        if f(&r) {
            return r;
        }
        assert!(Instant::now() < end, "requests never matched; got {r:02x?}");
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn key(name: &str) -> Key {
    Key::from_web_name(name).unwrap()
}

#[test]
fn normal_exchange_and_led_state() {
    // caps (bit0) + num (bit2), dynamic outputs: USB keyboard, USB abs mouse
    let mcu = FakeMcu::new(Box::new(|_, _| {
        resp8(0x80 | 0b101, 0x80 | 0x01 | 0x08, 0x80 | 0x01 | 0x40)
    }));
    let hid = mcu.hid();
    let mut rx = hid.state();
    let st = wait_for(&mut rx, |s| s.online && s.leds.caps);
    assert!(st.leds.num && !st.leds.scroll);
    assert!(st.keyboard_online && st.mouse_online && st.mouse_absolute);
    assert_eq!(st.keyboard_output, Some(KeyboardOutput::Usb));
    assert_eq!(st.mouse_output, Some(MouseOutput::Usb));
    assert_eq!(st.connected, Some(true));
    hid.key(key("KeyA"), true);
    hid.mouse_button(MouseButton::Left, true);
    let want_key = Command::Key {
        mcu_code: 1,
        down: true,
    }
    .encode();
    let want_btn = Command::MouseButton {
        button: MouseButton::Left,
        down: true,
    }
    .encode();
    let reqs = wait_requests(&mcu, |r| r.contains(&want_btn));
    let ki = reqs
        .iter()
        .position(|r| *r == want_key)
        .expect("key request");
    assert!(ki < reqs.iter().position(|r| *r == want_btn).unwrap());
    assert!(reqs.contains(&REQUEST_PING), "idle pings expected");
}

#[test]
fn relative_mouse_and_offline_flags() {
    // keyboard offline (bit 3), mouse output usb_rel
    let mcu = FakeMcu::new(Box::new(|_, _| resp8(0x80 | 0b1000, 0x80 | 0x10, 0x80)));
    let hid = mcu.hid();
    let mut rx = hid.state();
    let st = wait_for(&mut rx, |s| s.online);
    assert!(!st.keyboard_online && st.mouse_online && !st.mouse_absolute);
    assert_eq!(st.mouse_output, Some(MouseOutput::UsbRel));
}

#[test]
fn corrupted_response_is_followed_by_repeat() {
    let key_req = Command::Key {
        mcu_code: 1,
        down: true,
    }
    .encode();
    let mcu = FakeMcu::new(Box::new(move |req, _| {
        if *req == key_req {
            let mut r = resp8(0x80, 0, 0);
            r[7] ^= 0xff; // bad CRC
            r
        } else {
            resp8(0x80, 0, 0)
        }
    }));
    let hid = mcu.hid();
    hid.key(key("KeyA"), true);
    let reqs = wait_requests(&mcu, |r| r.contains(&REQUEST_REPEAT));
    let i = reqs.iter().position(|r| *r == key_req).unwrap();
    assert_eq!(reqs[i + 1], REQUEST_REPEAT);
    // key is not sent a second time; link recovers
    assert_eq!(reqs.iter().filter(|r| **r == key_req).count(), 1);
    let mut rx = hid.state();
    wait_for(&mut rx, |s| s.online);
}

#[test]
fn timeout_resends_then_recovers() {
    let key_req = Command::Key {
        mcu_code: 1,
        down: true,
    }
    .encode();
    let mcu = FakeMcu::new(Box::new(move |req, _| {
        // swallow the first two copies of the key request, then answer
        static SWALLOWED: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        if *req == key_req && SWALLOWED.fetch_add(1, Ordering::Relaxed) < 2 {
            Vec::new()
        } else {
            resp8(0x80, 0, 0)
        }
    }));
    let hid = mcu.hid();
    hid.key(key("KeyA"), true);
    let reqs = wait_requests(&mcu, |r| r.iter().filter(|x| **x == key_req).count() >= 3);
    assert_eq!(reqs.iter().filter(|x| **x == key_req).count(), 3);
    let mut rx = hid.state();
    wait_for(&mut rx, |s| s.online);
}

#[test]
fn silence_marks_offline() {
    let mcu = FakeMcu::new(Box::new(
        |_, n| if n < 2 { resp8(0x80, 0, 0) } else { Vec::new() },
    ));
    let hid = mcu.hid();
    let mut rx = hid.state();
    wait_for(&mut rx, |s| s.online);
    wait_for(&mut rx, |s| !s.online);
}

#[test]
fn legacy_four_byte_response() {
    let mcu = FakeMcu::new(Box::new(|_, _| legacy()));
    let hid = mcu.hid();
    let mut rx = hid.state();
    let st = wait_for(&mut rx, |s| s.online);
    assert_eq!(st.leds, Leds::default());
    assert!(st.keyboard_online && st.mouse_absolute);
    assert_eq!(st.keyboard_output, None);
    hid.wheel(-1);
    let want = Command::Wheel { dy: -1 }.encode();
    wait_requests(&mcu, |r| r.contains(&want));
}

#[test]
fn unknown_command_does_not_wedge() {
    let want = Command::Wheel { dy: 1 }.encode();
    let mcu = FakeMcu::new(Box::new(move |req, _| {
        if *req == want {
            err8(0x45)
        } else {
            resp8(0x80, 0, 0)
        }
    }));
    let hid = mcu.hid();
    hid.wheel(1);
    let reqs = wait_requests(&mcu, |r| r.contains(&want));
    assert_eq!(
        reqs.iter().filter(|x| **x == want).count(),
        1,
        "permanent error is not retried"
    );
    // still talking afterwards
    hid.key(key("KeyB"), true);
    let kb = Command::Key {
        mcu_code: 2,
        down: true,
    }
    .encode();
    wait_requests(&mcu, |r| r.contains(&kb));
}

#[test]
fn clear_is_sent_on_shutdown() {
    let mcu = FakeMcu::new(Box::new(|_, _| resp8(0x80, 0, 0)));
    let hid = mcu.hid();
    let mut rx = hid.state();
    wait_for(&mut rx, |s| s.online);
    hid.key(key("KeyA"), true);
    wait_requests(&mcu, |r| {
        r.contains(
            &Command::Key {
                mcu_code: 1,
                down: true,
            }
            .encode(),
        )
    });
    drop(hid);
    let reqs = mcu.requests();
    assert_eq!(*reqs.last().unwrap(), Command::Clear.encode());
}

#[test]
fn clear_method_drops_queue_and_sends_clear() {
    let mcu = FakeMcu::new(Box::new(|_, _| resp8(0x80, 0, 0)));
    let hid = mcu.hid();
    hid.key(key("ShiftLeft"), true);
    hid.clear();
    wait_requests(&mcu, |r| r.contains(&Command::Clear.encode()));
}

#[test]
fn queue_coalesces_mouse_moves() {
    let mut q = Queue::default();
    for i in 0..1000 {
        q.push(Command::MouseAbs { x: i, y: -i });
    }
    assert_eq!(q.q.len(), 1);
    assert_eq!(q.q[0], Command::MouseAbs { x: 999, y: -999 });
    q.push(Command::Key {
        mcu_code: 1,
        down: true,
    });
    q.push(Command::MouseRel { dx: 100, dy: 0 });
    q.push(Command::MouseRel { dx: 20, dy: 5 });
    q.push(Command::MouseRel { dx: 20, dy: 5 }); // would overflow 127: new entry
    assert_eq!(q.q.len(), 4);
    assert_eq!(q.q[2], Command::MouseRel { dx: 120, dy: 5 });
    q.push(Command::Wheel { dy: 1 });
    q.push(Command::Wheel { dy: 2 });
    assert_eq!(*q.q.back().unwrap(), Command::Wheel { dy: 3 });
    // a key between moves is never reordered
    q.push(Command::Key {
        mcu_code: 1,
        down: false,
    });
    q.push(Command::MouseAbs { x: 1, y: 1 });
    assert_eq!(q.q.len(), 7);
}

#[test]
fn queue_drops_moves_at_limit_but_keeps_keys() {
    let mut q = Queue::default();
    for _ in 0..QUEUE_LIMIT {
        q.push(Command::Key {
            mcu_code: 1,
            down: true,
        });
    }
    for i in 0..1000 {
        q.push(Command::MouseAbs { x: i, y: 0 });
        q.push(Command::Wheel { dy: 1 });
    }
    assert_eq!(q.q.len(), QUEUE_LIMIT);
    q.push(Command::Key {
        mcu_code: 2,
        down: false,
    });
    assert_eq!(q.q.len(), QUEUE_LIMIT + 1);
}

// --- In-memory link and a fake reset line ----------------------------------------------

type Seen = Arc<Mutex<Vec<(Instant, [u8; 8])>>>;

/// A link that answers each request with `handler(request, n)` (no pty, no timing).
struct MemPhy {
    handler: Arc<Mutex<Handler>>,
    seen: Seen,
    n: Arc<std::sync::atomic::AtomicUsize>,
}

struct MemConn {
    handler: Arc<Mutex<Handler>>,
    seen: Seen,
    n: Arc<std::sync::atomic::AtomicUsize>,
}

impl Transport for MemConn {
    fn send(&mut self, req: &[u8; 8]) -> io::Result<Vec<u8>> {
        self.seen.lock().unwrap().push((Instant::now(), *req));
        let n = self.n.fetch_add(1, Ordering::Relaxed);
        let r = (self.handler.lock().unwrap())(req, n);
        if r.is_empty() {
            std::thread::sleep(Duration::from_millis(5)); // read timeout
        }
        Ok(r)
    }
}

impl Phy for MemPhy {
    fn has_device(&self) -> bool {
        true
    }
    fn connect(&self) -> io::Result<Box<dyn Transport>> {
        Ok(Box::new(MemConn {
            handler: self.handler.clone(),
            seen: self.seen.clone(),
            n: self.n.clone(),
        }))
    }
    fn describe(&self) -> String {
        "Mem".into()
    }
}

fn mem(handler: Handler) -> (MemPhy, Seen) {
    let seen: Seen = Default::default();
    (
        MemPhy {
            handler: Arc::new(Mutex::new(handler)),
            seen: seen.clone(),
            n: Default::default(),
        },
        seen,
    )
}

/// Records every level written, with the time.
#[derive(Clone, Default)]
struct FakeLine {
    log: Arc<Mutex<Vec<(Instant, bool)>>>,
    fail: bool,
}

impl LineOut for FakeLine {
    fn set_high(&mut self, high: bool) -> Result<(), String> {
        self.log.lock().unwrap().push((Instant::now(), high));
        if self.fail {
            Err("Device or resource busy".into())
        } else {
            Ok(())
        }
    }
}

impl FakeLine {
    fn levels(&self) -> Vec<bool> {
        self.log.lock().unwrap().iter().map(|x| x.1).collect()
    }
}

fn fast_params(reset_on_start: bool, reset_self: bool) -> McuParams {
    McuParams {
        retries_delay: Duration::from_millis(10),
        idle_ping: Duration::from_millis(10),
        device_wait_delay: Duration::from_millis(10),
        error_pause: Duration::from_millis(10),
        reset_on_start,
        reset_self,
        ..McuParams::default()
    }
}

fn line(inverted: bool) -> ResetLine {
    ResetLine {
        chip: "/dev/gpiochip-fake".into(),
        pin: 25,
        inverted,
        pulse: Duration::from_millis(40),
        settle: Duration::from_millis(120),
    }
}

fn wait_until(what: &str, f: impl Fn() -> bool) {
    let end = Instant::now() + Duration::from_secs(5);
    while !f() {
        assert!(Instant::now() < end, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// Wait for a reset result on a plain thread.
fn block_on_reset(rx: ResetDone) -> Result<String, ResetError> {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .build()
        .unwrap();
    rt.block_on(async {
        tokio::time::timeout(Duration::from_secs(5), rx)
            .await
            .expect("reset answered")
            .expect("sender kept")
    })
}

#[test]
fn initial_reset_pulses_inverted_line_low_then_settles() {
    let (phy, seen) = mem(Box::new(|_, _| resp8(0x80, 0, 0)));
    let fake = FakeLine::default();
    let hid = McuHid::with_reset_out(
        phy,
        fast_params(true, true),
        line(true),
        Box::new(fake.clone()),
    );
    let mut rx = hid.state();
    wait_for(&mut rx, |s| s.online);
    // Inverted: idle high, so the pulse is low, then back high.
    assert_eq!(fake.levels(), [false, true]);
    let log = fake.log.lock().unwrap().clone();
    let held = log[1].0 - log[0].0;
    assert!(held >= Duration::from_millis(40), "pulse {held:?}");
    let first_req = seen.lock().unwrap()[0].0;
    assert!(
        first_req - log[1].0 >= Duration::from_millis(120),
        "the MCU is left alone for the settle time"
    );
    assert_eq!(hid.stats().resets, 1);
    assert!(hid.stats().can_reset);
}

#[test]
fn non_inverted_line_pulses_high() {
    let (phy, _) = mem(Box::new(|_, _| resp8(0x80, 0, 0)));
    let fake = FakeLine::default();
    let hid = McuHid::with_reset_out(
        phy,
        fast_params(true, false),
        line(false),
        Box::new(fake.clone()),
    );
    wait_for(&mut hid.state(), |s| s.online);
    assert_eq!(fake.levels(), [true, false]);
}

#[test]
fn no_initial_reset_when_disabled() {
    let (phy, _) = mem(Box::new(|_, _| resp8(0x80, 0, 0)));
    let fake = FakeLine::default();
    let hid = McuHid::with_reset_out(
        phy,
        fast_params(false, true),
        line(true),
        Box::new(fake.clone()),
    );
    wait_for(&mut hid.state(), |s| s.online);
    std::thread::sleep(Duration::from_millis(50));
    assert!(fake.levels().is_empty());
}

#[test]
fn manual_reset_releases_everything_pulses_and_reports_when_the_mcu_answers() {
    let (phy, seen) = mem(Box::new(|_, _| resp8(0x80, 0, 0)));
    let fake = FakeLine::default();
    let hid = McuHid::with_reset_out(
        phy,
        fast_params(false, true),
        line(true),
        Box::new(fake.clone()),
    );
    wait_for(&mut hid.state(), |s| s.online);
    hid.key(key("ShiftLeft"), true);
    let shift = Command::Key {
        mcu_code: key("ShiftLeft").mcu_code(),
        down: true,
    }
    .encode();
    wait_until("shift sent", || {
        seen.lock().unwrap().iter().any(|r| r.1 == shift)
    });
    let rx = HidBackend::reset(&hid, ResetLevel::Reset).expect("reset line configured");
    assert!(block_on_reset(rx).is_ok_and(|m| m.contains("reset line")));
    assert_eq!(fake.levels(), [false, true]);
    let pulse_at = fake.log.lock().unwrap()[0].0;
    let reqs = seen.lock().unwrap().clone();
    let clear = Command::Clear.encode();
    let clear_at = reqs
        .iter()
        .find(|r| r.1 == clear)
        .expect("clear sent before the reset")
        .0;
    assert!(clear_at < pulse_at);
    let after: Vec<_> = reqs.iter().filter(|r| r.0 > pulse_at).collect();
    assert!(!after.is_empty(), "re-probed after the reset");
    let st = hid.state().borrow().clone();
    assert!(st.online && !st.busy);
    assert_eq!(hid.stats().resets, 1);
}

#[test]
fn manual_reset_without_line_is_refused() {
    let (phy, _) = mem(Box::new(|_, _| resp8(0x80, 0, 0)));
    let hid = McuHid::with_phy(phy, fast_params(true, false), None);
    assert_eq!(
        HidBackend::reset(&hid, ResetLevel::Reset).err(),
        Some(ResetError::NoResetLine)
    );
    assert!(!hid.stats().can_reset);
    assert!(hid.stats().reset_levels.is_empty());
    assert!(hid.stats().reset_note.unwrap().contains("hid.reset_pin"));
    assert!(matches!(
        HidBackend::reset(&hid, ResetLevel::Replug),
        Err(ResetError::Unsupported(_))
    ));
}

#[test]
fn manual_reset_reports_a_broken_line() {
    let (phy, _) = mem(Box::new(|_, _| resp8(0x80, 0, 0)));
    let fake = FakeLine {
        fail: true,
        ..Default::default()
    };
    let hid = McuHid::with_reset_out(phy, fast_params(false, true), line(true), Box::new(fake));
    wait_for(&mut hid.state(), |s| s.online);
    let r = block_on_reset(HidBackend::reset(&hid, ResetLevel::Reset).unwrap());
    assert!(
        r.as_ref()
            .is_err_and(|e| e.to_string().contains("reset line") && e.to_string().contains("busy")),
        "{r:?}"
    );
}

#[test]
fn reset_required_pulses_the_line_when_reset_self_is_off() {
    // The first two answers ask for a reset (pong bit 0x40), later ones do not.
    let (phy, _) = mem(Box::new(|_, n| {
        resp8(if n < 2 { 0x80 | 0x40 } else { 0x80 }, 0, 0)
    }));
    let fake = FakeLine::default();
    let hid = McuHid::with_reset_out(
        phy,
        fast_params(false, false),
        line(true),
        Box::new(fake.clone()),
    );
    wait_until("one reset pulse", || fake.levels().len() >= 2);
    let st = wait_for(&mut hid.state(), |s| s.online && !s.busy);
    assert!(st.online);
    assert_eq!(&fake.levels()[..2], [false, true]);
}

#[test]
fn reset_required_with_reset_self_waits_for_the_mcu_instead() {
    let (phy, seen) = mem(Box::new(|_, n| {
        resp8(if n == 0 { 0x80 | 0x40 } else { 0x80 }, 0, 0)
    }));
    let fake = FakeLine::default();
    let hid = McuHid::with_reset_out(
        phy,
        fast_params(false, true),
        line(true),
        Box::new(fake.clone()),
    );
    let mut rx = hid.state();
    wait_for(&mut rx, |s| s.busy);
    let t0 = seen.lock().unwrap()[0].0;
    wait_until("second request", || seen.lock().unwrap().len() >= 2);
    let t1 = seen.lock().unwrap()[1].0;
    assert!(
        t1 - t0 >= Duration::from_millis(900),
        "waits ~1 s: {:?}",
        t1 - t0
    );
    wait_for(&mut rx, |s| s.online && !s.busy);
    assert!(fake.levels().is_empty(), "no pulse: the MCU resets itself");
}

#[test]
fn counters_count_events_replies_and_errors_by_kind() {
    let wheel = Command::Wheel { dy: 1 }.encode();
    let (phy, _) = mem(Box::new(move |req, _| {
        static TIMEOUTS: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        if *req == wheel && TIMEOUTS.fetch_add(1, Ordering::Relaxed) < 1 {
            err8(0x48)
        } else {
            resp8(0x80, 0, 0)
        }
    }));
    let hid = McuHid::with_phy(phy, fast_params(true, false), None);
    wait_for(&mut hid.state(), |s| s.online);
    hid.wheel(1);
    wait_until("wheel answered", || {
        let s = hid.stats();
        s.events_sent >= 1 && s.errors.timeout == 1 && s.ok_replies > s.pings_sent
    });
    let s = hid.stats();
    assert_eq!(s.error_replies, 1);
    assert!(s.last_error.unwrap().contains("timeout"));
    assert!(s.last_ok_age_ms.unwrap() < 5000);
    assert!(!s.can_reset);
}

#[test]
fn pong_flags_map_to_state() {
    let st = |pong: u8| McuStatus {
        pong,
        outputs1: 0,
        outputs2: 0,
        extended: true,
    };
    let s = state_from(true, false, Some(st(0x80)));
    assert!(s.online && s.keyboard_online && s.mouse_online && !s.busy);
    let s = state_from(true, false, Some(st(0x80 | 0x08)));
    assert!(
        !s.keyboard_online && s.mouse_online,
        "0x08: keyboard offline"
    );
    let s = state_from(true, false, Some(st(0x80 | 0x10)));
    assert!(s.keyboard_online && !s.mouse_online, "0x10: mouse offline");
    let s = state_from(false, false, Some(st(0x80)));
    assert!(
        !s.keyboard_online && !s.mouse_online,
        "offline link: both offline"
    );
    let s = state_from(true, true, Some(st(0x80 | 0x40)));
    assert!(s.busy);
    assert!(st(0x80 | 0x40).reset_required());
}

#[test]
fn pong_reset_required_sets_busy() {
    let (phy, _) = mem(Box::new(|_, _| resp8(0x80 | 0x40, 0, 0)));
    // No reset line and reset_self off: nothing can be done, the state stays busy.
    let hid = McuHid::with_phy(phy, fast_params(true, false), None);
    let s = wait_for(&mut hid.state(), |s| s.online);
    assert!(s.busy);
}

#[test]
fn summary_is_logged_every_10_s_only_while_input_flows() {
    let t0 = Instant::now();
    let mut s = Summary::new(t0);
    s.ping();
    assert_eq!(
        s.poll(t0 + Duration::from_secs(30)),
        None,
        "no input: no line"
    );
    s.event(t0 + Duration::from_secs(31));
    s.ok();
    s.event(t0 + Duration::from_secs(32));
    s.ok();
    s.error(ErrKind::Timeout);
    s.error(ErrKind::NoResponse);
    s.ping();
    assert_eq!(
        s.poll(t0 + Duration::from_secs(40)),
        None,
        "window not over"
    );
    let line = s.poll(t0 + Duration::from_secs(41)).expect("due");
    assert_eq!(
        line,
        "hid: last 10 s: 2 events sent to the MCU, 2 ok replies, 2 error replies (no response 1, timeout 1), 1 idle pings"
    );
    assert_eq!(
        s.poll(t0 + Duration::from_secs(60)),
        None,
        "new window empty"
    );
}

#[test]
fn raw_flags_print_the_pong_and_output_bytes() {
    let st = McuStatus {
        pong: 0x80 | 0x08 | 0x04,
        outputs1: 0x81,
        outputs2: 0xc0,
        extended: true,
    };
    assert_eq!(raw_flags(Some(st)), "pong=0x8c outputs1=0x81 outputs2=0xc0");
    assert!(raw_flags(None).starts_with("none"));
}
