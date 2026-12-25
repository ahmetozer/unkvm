// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2018-2024 Maxim Devaev <mdevaev@gmail.com>
// SPDX-FileCopyrightText: 2026 Ahmet OZER

// Parts derived from PiKVM kvmd (https://github.com/pikvm/kvmd),
// Copyright (C) 2018-2024 Maxim Devaev <mdevaev@gmail.com>, GPL-3.0-or-later
// (the MCU engine: queue, retries, reset; kvmd plugins/hid/_mcu/__init__.py).
// See THIRD-PARTY-NOTICES.

//! PiKVM MCU HID backend (Arduino, Pico, Pico HID Bridge firmware).
//!
//! Layers: [`proto`] (framing, CRC, state decoding) is pure; [`transport`] moves 8-byte
//! frames over a link (serial or SPI); this module is the engine: one dedicated
//! thread owns the link, drains a coalescing queue, pings when idle and retries like
//! kvmd's `_mcu/__init__.py`.

pub mod proto;
pub mod spi;
pub mod transport;

use super::{
    ErrorCounts, HidBackend, HidConfig, HidEvent, HidState, HidStats, Key, KeyboardOutput, Leds,
    MouseButton, MouseOutput, ResetDone, ResetError, ResetLevel,
};
use proto::{Command, McuStatus, Response};
use std::collections::VecDeque;
use std::io;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};
use tokio::sync::{oneshot, watch};
use transport::{Phy, SerialPhy, Transport};

/// Serial MCU backend.
pub type McuSerialHid = McuHid;

/// Retry and timing parameters (defaults match kvmd).
#[derive(Debug, Clone)]
pub struct McuParams {
    pub read_retries: u32,
    pub common_retries: u32,
    pub retries_delay: Duration,
    pub errors_threshold: u32,
    pub reset_self: bool,
    /// Pulse the reset line (if any) when the link first starts.
    pub reset_on_start: bool,
    pub noop: bool,
    /// Ping when the queue stays empty this long.
    pub idle_ping: Duration,
    /// How often to look for the device before reporting it missing.
    pub device_wait_attempts: u32,
    pub device_wait_delay: Duration,
    /// Pause after an unexpected failure before reconnecting.
    pub error_pause: Duration,
}

impl Default for McuParams {
    fn default() -> Self {
        Self {
            read_retries: 5,
            common_retries: 5,
            retries_delay: Duration::from_millis(500),
            errors_threshold: 5,
            reset_self: false,
            reset_on_start: true,
            noop: false,
            idle_ping: Duration::from_millis(100),
            device_wait_attempts: 10,
            device_wait_delay: Duration::from_secs(1),
            error_pause: Duration::from_secs(1),
        }
    }
}

/// Optional GPIO line wired to the MCU reset pin.
#[derive(Debug, Clone)]
pub struct ResetLine {
    pub chip: String,
    pub pin: u32,
    /// The line idles high and a reset drives it low (kvmd `reset_inverted`).
    pub inverted: bool,
    /// How long the reset level is held (kvmd `reset_delay`).
    pub pulse: Duration,
    /// Wait after the pulse before the MCU is used again (kvmd: 1 s).
    pub settle: Duration,
}

/// Drives the physical level of the reset line. The real one is a GPIO character-device
/// line request; tests use a recorder.
pub trait LineOut: Send {
    fn set_high(&mut self, high: bool) -> Result<(), String>;
}

/// A line requested from `/dev/gpiochipN` as an output.
struct ChipLine {
    req: gpiocdev::Request,
    pin: u32,
}

impl LineOut for ChipLine {
    fn set_high(&mut self, high: bool) -> Result<(), String> {
        use gpiocdev::line::Value;
        let v = if high { Value::Active } else { Value::Inactive };
        self.req.set_value(self.pin, v).map_err(|e| e.to_string())
    }
}

/// Request `c`'s line as an output at its idle level (high when inverted).
fn open_chip_line(c: &ResetLine) -> Result<Box<dyn LineOut>, String> {
    use gpiocdev::line::Value;
    let idle = if c.inverted {
        Value::Active
    } else {
        Value::Inactive
    };
    gpiocdev::Request::builder()
        .on_chip(&c.chip)
        .with_consumer("unkvm::hid-reset")
        .with_line(c.pin)
        .as_output(idle)
        .request()
        .map(|req| Box::new(ChipLine { req, pin: c.pin }) as Box<dyn LineOut>)
        .map_err(|e| format!("can't request reset GPIO {} line {}: {e}", c.chip, c.pin))
}

/// Reports whether the target side of the MCU is powered (kvmd `power_detect_pin`).
pub type PowerProbe = Box<dyn FnMut() -> bool + Send>;

/// Probe that reads a GPIO input; `Ok(None)` when `pin` is negative (no power detect).
fn gpio_power_probe(cfg: &HidConfig) -> anyhow::Result<Option<PowerProbe>> {
    use gpiocdev::line::{Bias, Value};
    let Ok(pin) = u32::try_from(cfg.power_detect_pin) else {
        return Ok(None);
    };
    let bias = if cfg.power_detect_pull_down {
        Bias::PullDown
    } else {
        Bias::Disabled
    };
    let req = gpiocdev::Request::builder()
        .on_chip(&cfg.gpio_device)
        .with_consumer("unkvm::hid")
        .with_line(pin)
        .as_input()
        .with_bias(bias)
        .request()
        .map_err(|e| anyhow::anyhow!("power-detect GPIO {} line {pin}: {e}", cfg.gpio_device))?;
    let mut last: Option<bool> = None;
    Ok(Some(Box::new(move || {
        let powered = match req.value(pin) {
            Ok(v) => v == Value::Active,
            Err(e) => {
                tracing::error!("hid: reading power-detect GPIO failed: {e}");
                true
            }
        };
        if last != Some(powered) {
            tracing::info!("hid: power state changed: {last:?} -> {powered}");
            last = Some(powered);
        }
        powered
    })))
}

const QUEUE_LIMIT: usize = 4096;

#[derive(Default)]
struct Queue {
    q: VecDeque<Command>,
}

impl Queue {
    /// Queue a command, merging it into the previous one when that keeps the meaning
    /// (mouse moves, wheel) so a slow link cannot make the queue grow.
    fn push(&mut self, c: Command) {
        match (self.q.back_mut(), c) {
            (Some(Command::MouseAbs { x, y }), Command::MouseAbs { x: nx, y: ny }) => {
                (*x, *y) = (nx, ny);
                return;
            }
            (Some(Command::MouseRel { dx, dy }), Command::MouseRel { dx: ax, dy: ay }) => {
                if let (Some(sx), Some(sy)) = (dx.checked_add(ax), dy.checked_add(ay)) {
                    if sx != i8::MIN && sy != i8::MIN {
                        (*dx, *dy) = (sx, sy);
                        return;
                    }
                }
            }
            (Some(Command::Wheel { dy }), Command::Wheel { dy: a }) => {
                if let Some(s) = dy.checked_add(a) {
                    if s != i8::MIN {
                        *dy = s;
                        return;
                    }
                }
            }
            _ => {}
        }
        let droppable = matches!(
            c,
            Command::MouseAbs { .. } | Command::MouseRel { .. } | Command::Wheel { .. }
        );
        if self.q.len() >= QUEUE_LIMIT && droppable {
            return;
        }
        self.q.push_back(c);
    }
}

/// What the engine counts, for [`HidStats`].
#[derive(Default)]
struct Counters {
    events_sent: u64,
    pings_sent: u64,
    ok: u64,
    errors: ErrorCounts,
    last_ok: Option<Instant>,
    last_error: Option<(String, Instant)>,
    resets: u64,
}

type Waiter = oneshot::Sender<Result<String, ResetError>>;

struct Shared {
    queue: Mutex<Queue>,
    cv: Condvar,
    stop: AtomicBool,
    reset_required: AtomicBool,
    /// Callers of [`McuHid::reset`] not yet taken by the engine. `reset_required` is set and
    /// cleared under this lock together with taking them.
    waiters: Mutex<Vec<Waiter>>,
    counters: Mutex<Counters>,
    state: watch::Sender<HidState>,
}

impl Shared {
    fn push(&self, c: Command) {
        if self.stop.load(Ordering::Relaxed) {
            return;
        }
        self.queue.lock().unwrap().push(c);
        self.cv.notify_one();
    }
    /// Drop everything queued, then queue `c` (kvmd's `clear=True`).
    fn push_clearing(&self, c: Command) {
        if self.stop.load(Ordering::Relaxed) {
            return;
        }
        let mut g = self.queue.lock().unwrap();
        g.q.clear();
        g.push(c);
        drop(g);
        self.cv.notify_one();
    }
    fn pop(&self, wait: Duration) -> Option<Command> {
        let mut g = self.queue.lock().unwrap();
        if g.q.is_empty() && !self.stop.load(Ordering::Relaxed) {
            g = self.cv.wait_timeout(g, wait).unwrap().0;
        }
        g.q.pop_front()
    }
    fn queue_empty(&self) -> bool {
        self.queue.lock().unwrap().q.is_empty()
    }
    fn stopping(&self) -> bool {
        self.stop.load(Ordering::Relaxed)
    }
    /// Sleep, but wake early when stopping.
    fn sleep(&self, d: Duration) {
        let end = Instant::now() + d;
        while !self.stopping() {
            let left = end.saturating_duration_since(Instant::now());
            if left.is_zero() {
                break;
            }
            std::thread::sleep(left.min(Duration::from_millis(20)));
        }
    }
}

pub struct McuHid {
    shared: Arc<Shared>,
    thread: Mutex<Option<JoinHandle<()>>>,
    can_reset: bool,
}

impl McuHid {
    /// Serial backend from `[hid]` config.
    pub fn new(cfg: &HidConfig) -> anyhow::Result<Self> {
        let phy = SerialPhy {
            path: cfg.device.clone(),
            speed: cfg.speed,
            read_timeout: secs(cfg.read_timeout),
        };
        let params = Self::params(cfg);
        let reset = Self::reset_line(cfg);
        Ok(Self::with_phy_power(
            phy,
            params,
            reset,
            gpio_power_probe(cfg)?,
        ))
    }

    /// SPI backend from `[hid]` and `[hid.spi]` config.
    pub fn new_spi(cfg: &HidConfig) -> anyhow::Result<Self> {
        let phy = spi::SpiPhy {
            cfg: cfg.spi.clone(),
            gpio_device: cfg.gpio_device.clone(),
        };
        Ok(Self::with_phy_power(
            phy,
            Self::params(cfg),
            Self::reset_line(cfg),
            gpio_power_probe(cfg)?,
        ))
    }

    fn params(cfg: &HidConfig) -> McuParams {
        McuParams {
            read_retries: cfg.read_retries.max(1),
            common_retries: cfg.common_retries.max(1),
            retries_delay: secs(cfg.retries_delay),
            errors_threshold: cfg.errors_threshold,
            reset_self: cfg.reset_self,
            reset_on_start: cfg.reset_on_start,
            noop: cfg.noop,
            ..McuParams::default()
        }
    }

    fn reset_line(cfg: &HidConfig) -> Option<ResetLine> {
        u32::try_from(cfg.reset_pin).ok().map(|pin| ResetLine {
            chip: cfg.gpio_device.clone(),
            pin,
            inverted: cfg.reset_inverted,
            pulse: secs(cfg.reset_delay),
            settle: secs(cfg.reset_settle),
        })
    }

    /// Backend over any transport (serial, SPI, tests).
    pub fn with_phy(phy: impl Phy, params: McuParams, reset: Option<ResetLine>) -> Self {
        Self::with_phy_power(phy, params, reset, None)
    }

    /// As [`Self::with_phy`], plus a power-detect probe: no request is sent while it says `false`.
    pub fn with_phy_power(
        phy: impl Phy,
        params: McuParams,
        reset: Option<ResetLine>,
        power: Option<PowerProbe>,
    ) -> Self {
        let gpio = match reset {
            None => Gpio::none(),
            Some(c) => {
                let out = open_chip_line(&c);
                if let Err(e) = &out {
                    tracing::error!("hid: {e}");
                }
                Gpio { cfg: Some(c), out }
            }
        };
        Self::with_gpio(phy, params, gpio, power)
    }

    /// Backend whose reset line is `out` (tests: a recorder instead of a GPIO chip).
    pub fn with_reset_out(
        phy: impl Phy,
        params: McuParams,
        line: ResetLine,
        out: Box<dyn LineOut>,
    ) -> Self {
        let gpio = Gpio {
            cfg: Some(line),
            out: Ok(out),
        };
        Self::with_gpio(phy, params, gpio, None)
    }

    fn with_gpio(phy: impl Phy, params: McuParams, gpio: Gpio, power: Option<PowerProbe>) -> Self {
        let shared = Arc::new(Shared {
            queue: Mutex::new(Queue::default()),
            cv: Condvar::new(),
            stop: AtomicBool::new(false),
            reset_required: AtomicBool::new(false),
            waiters: Mutex::new(Vec::new()),
            counters: Mutex::new(Counters::default()),
            state: watch::channel(HidState::offline()).0,
        });
        let can_reset = gpio.cfg.is_some();
        let mut eng = Engine {
            shared: shared.clone(),
            phy: Box::new(phy),
            p: params,
            gpio,
            power,
            online: false,
            busy: false,
            status: None,
            pending: Vec::new(),
            summary: Summary::new(Instant::now()),
            told_no_line: false,
        };
        let th = std::thread::Builder::new()
            .name("hid-mcu".into())
            .spawn(move || eng.run())
            .expect("spawn hid thread");
        Self {
            shared,
            thread: Mutex::new(Some(th)),
            can_reset,
        }
    }

    pub fn set_keyboard_output(&self, o: KeyboardOutput) {
        self.shared.push_clearing(Command::SetKeyboardOutput(o));
    }
    pub fn set_mouse_output(&self, o: MouseOutput) {
        self.shared.push_clearing(Command::SetMouseOutput(o));
    }
    pub fn set_connected(&self, c: bool) {
        self.shared.push_clearing(Command::SetConnected(c));
    }
    /// Ask for a reset (release everything, pulse the line, reconnect). `done` completes
    /// when the MCU answered again or the attempt failed.
    fn request_reset(&self, done: Waiter) {
        let mut w = self.shared.waiters.lock().unwrap();
        w.push(done);
        self.shared.reset_required.store(true, Ordering::Relaxed);
        drop(w);
        self.shared.cv.notify_one();
    }
    /// Send clear to the device and stop the thread. Also done on drop.
    pub fn shutdown(&self) {
        self.shared.stop.store(true, Ordering::Relaxed);
        self.shared.cv.notify_all();
        if let Some(t) = self.thread.lock().unwrap().take() {
            let _ = t.join();
        }
    }
}

impl Drop for McuHid {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn secs(f: f64) -> Duration {
    Duration::try_from_secs_f64(f.max(0.0)).unwrap_or(Duration::from_secs(1))
}

impl HidBackend for McuHid {
    fn key(&self, key: Key, down: bool) {
        self.shared.push(HidEvent::Key { key, down }.into());
    }
    fn mouse_button(&self, button: MouseButton, down: bool) {
        self.shared
            .push(HidEvent::MouseButton { button, down }.into());
    }
    fn mouse_abs(&self, x: i16, y: i16) {
        self.shared.push(Command::MouseAbs { x, y });
    }
    fn mouse_rel(&self, dx: i8, dy: i8) {
        self.shared.push(Command::MouseRel {
            dx: proto::clamp(dx),
            dy: proto::clamp(dy),
        });
    }
    fn wheel(&self, dy: i8) {
        self.shared.push(Command::Wheel {
            dy: proto::clamp(dy),
        });
    }
    fn clear(&self) {
        self.shared.push_clearing(Command::Clear);
    }
    fn state(&self) -> watch::Receiver<HidState> {
        self.shared.state.subscribe()
    }
    fn stats(&self) -> HidStats {
        let c = self.shared.counters.lock().unwrap();
        let age = |t: Instant| t.elapsed().as_millis().min(u64::MAX as u128) as u64;
        HidStats {
            can_reset: self.can_reset,
            events_sent: c.events_sent,
            pings_sent: c.pings_sent,
            ok_replies: c.ok,
            error_replies: c.errors.total(),
            errors: c.errors,
            last_ok_age_ms: c.last_ok.map(age),
            last_error: c.last_error.as_ref().map(|e| e.0.clone()),
            last_error_age_ms: c.last_error.as_ref().map(|e| age(e.1)),
            resets: c.resets,
            reset_levels: if self.can_reset {
                vec![ResetLevel::Reset]
            } else {
                vec![]
            },
            reset_by: None,
            reset_note: (!self.can_reset).then(|| crate::hid::NO_RESET_LINE.to_owned()),
            keep_awake: None,
        }
    }
    fn reset(&self, level: ResetLevel) -> Result<ResetDone, ResetError> {
        if level == ResetLevel::Replug {
            return Err(ResetError::Unsupported(
                "Re-plug is for the USB gadget; the HID microcontroller is reset with its reset \
                 line"
                    .into(),
            ));
        }
        if !self.can_reset {
            return Err(ResetError::NoResetLine);
        }
        let (tx, rx) = oneshot::channel();
        self.request_reset(tx);
        Ok(rx)
    }
}

// ---------------------------------------------------------------------------------------

enum Fault {
    /// MCU asked for a reset and `reset_self` is set; it reboots itself.
    SelfReset,
    Io(io::Error),
}

impl From<io::Error> for Fault {
    fn from(e: io::Error) -> Self {
        Fault::Io(e)
    }
}

enum Outcome {
    Stopped,
    ResetRequested,
}

/// Kind of a failed request, for the counters.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ErrKind {
    NoResponse,
    BadCrc,
    Timeout,
    CrcError,
    Unknown,
    Rebooted,
    Invalid,
}

impl ErrKind {
    fn add_to(self, c: &mut ErrorCounts) {
        let n = match self {
            Self::NoResponse => &mut c.no_response,
            Self::BadCrc => &mut c.bad_crc,
            Self::Timeout => &mut c.timeout,
            Self::CrcError => &mut c.crc_error,
            Self::Unknown => &mut c.unknown,
            Self::Rebooted => &mut c.rebooted,
            Self::Invalid => &mut c.invalid,
        };
        *n += 1;
    }
}

struct ReqError {
    kind: ErrKind,
    msg: String,
    /// Not retried (kvmd's permanent errors).
    perm: bool,
}

impl ReqError {
    fn temp(kind: ErrKind, msg: String) -> Self {
        Self {
            kind,
            msg,
            perm: false,
        }
    }
    fn perm(kind: ErrKind, msg: String) -> Self {
        Self {
            kind,
            msg,
            perm: true,
        }
    }
}

/// How often the link summary is logged while input flows.
const SUMMARY_EVERY: Duration = Duration::from_secs(10);

/// Counts for the periodic INFO line "events sent, ok replies, error replies by kind". A
/// window opens with the first input event and is logged once it is `SUMMARY_EVERY` old;
/// without input nothing is logged.
struct Summary {
    start: Instant,
    events: u64,
    pings: u64,
    ok: u64,
    errors: ErrorCounts,
}

impl Summary {
    fn new(now: Instant) -> Self {
        Self {
            start: now,
            events: 0,
            pings: 0,
            ok: 0,
            errors: ErrorCounts::default(),
        }
    }
    fn event(&mut self, now: Instant) {
        if self.events == 0 {
            *self = Self::new(now);
        }
        self.events += 1;
    }
    fn ping(&mut self) {
        self.pings += 1;
    }
    fn ok(&mut self) {
        self.ok += 1;
    }
    fn error(&mut self, k: ErrKind) {
        k.add_to(&mut self.errors);
    }
    /// The line to log when the window is due; starts a new window.
    fn poll(&mut self, now: Instant) -> Option<String> {
        let age = now.saturating_duration_since(self.start);
        if self.events == 0 || age < SUMMARY_EVERY {
            return None;
        }
        let errs = self.errors.total();
        let line = format!(
            "hid: last {:.0} s: {} events sent to the MCU, {} ok replies, {} error replies{}, {} idle pings",
            age.as_secs_f64(),
            self.events,
            self.ok,
            errs,
            if errs > 0 {
                format!(" ({})", self.errors.describe())
            } else {
                String::new()
            },
            self.pings
        );
        *self = Self::new(now);
        Some(line)
    }
}

struct Engine {
    shared: Arc<Shared>,
    phy: Box<dyn Phy>,
    p: McuParams,
    gpio: Gpio,
    power: Option<PowerProbe>,
    online: bool,
    busy: bool,
    status: Option<McuStatus>,
    /// Reset callers whose reset was performed; answered by the next valid reply or failure.
    pending: Vec<Waiter>,
    summary: Summary,
    /// "No reset line" was logged at info level once (later: debug).
    told_no_line: bool,
}

const LEGACY_OK: [u8; 4] = [0x33, 0x20, 0x98, 0x14];

impl Engine {
    fn run(&mut self) {
        let mut reset = self.p.reset_on_start;
        while !self.shared.stopping() {
            if !self.wait_device(reset) {
                self.fail_pending(format!("HID device not found: {}", self.phy.describe()));
                continue;
            }
            reset = true;
            let mut conn = match self.phy.connect() {
                Ok(c) => c,
                Err(e) => {
                    tracing::error!("hid: can't open {}: {e}", self.phy.describe());
                    self.fail_pending(format!("can't open {}: {e}", self.phy.describe()));
                    self.shared.sleep(self.p.error_pause);
                    continue;
                }
            };
            match self.session(&mut *conn) {
                Ok(_) => {}
                Err(Fault::SelfReset) => {
                    tracing::info!(
                        "hid: the MCU asked for a reset and reboots itself (hid.reset_self = true); reconnecting in 1 s"
                    );
                    self.shared.sleep(Duration::from_secs(1));
                    reset = false;
                }
                Err(Fault::Io(e)) => {
                    tracing::error!("hid: link error: {e}");
                    self.fail_pending(format!("link error: {e}"));
                    self.shared.queue.lock().unwrap().q.clear();
                    self.set_online(false);
                    self.shared.sleep(self.p.error_pause);
                }
            }
        }
        let mut w = std::mem::take(&mut *self.shared.waiters.lock().unwrap());
        self.pending.append(&mut w);
        self.fail_pending("the HID backend stopped".into());
    }

    fn wait_device(&mut self, reset: bool) -> bool {
        if reset {
            self.do_reset();
        }
        for _ in 0..self.p.device_wait_attempts {
            if self.phy.has_device() {
                tracing::info!("hid: physical interface found: {}", self.phy.describe());
                return true;
            }
            if self.shared.stopping() {
                break;
            }
            self.shared.sleep(self.p.device_wait_delay);
        }
        if !self.shared.stopping() {
            tracing::error!("hid: missing physical interface: {}", self.phy.describe());
        }
        self.set_online(false);
        false
    }

    /// Take the callers waiting for a reset and pulse the reset line (if there is one), then
    /// wait for the MCU to start (kvmd `__hid_loop_wait_device(reset=True)` and `gpio.reset()`).
    fn do_reset(&mut self) {
        {
            let mut w = self.shared.waiters.lock().unwrap();
            self.pending.append(&mut w);
            self.shared.reset_required.store(false, Ordering::Relaxed);
        }
        let Some(line) = self.gpio.cfg.clone() else {
            if self.told_no_line {
                tracing::debug!(
                    "hid: no reset line configured, waiting for {}",
                    self.phy.describe()
                );
            } else {
                tracing::info!(
                    "hid: no reset line configured (hid.reset_pin), waiting for {}",
                    self.phy.describe()
                );
                self.told_no_line = true;
            }
            return;
        };
        tracing::info!(
            "hid: resetting the MCU (GPIO {} line {}, {} ms {}) and waiting for {}",
            line.chip,
            line.pin,
            line.pulse.as_millis(),
            if line.inverted { "low" } else { "high" },
            self.phy.describe()
        );
        match self.gpio.pulse() {
            Ok(()) => {
                self.shared.counters.lock().unwrap().resets += 1;
                // The MCU restarts: nothing is known about it until it answers.
                self.online = false;
                self.status = None;
                self.publish();
                self.shared.sleep(line.settle);
                tracing::info!("hid: reset performed");
            }
            Err(e) => {
                tracing::error!("hid: reset failed: {e}");
                self.fail_pending(format!("reset line: {e}"));
            }
        }
    }

    fn fail_pending(&mut self, msg: String) {
        for w in self.pending.drain(..) {
            let _ = w.send(Err(ResetError::Failed(msg.clone())));
        }
    }

    fn note_event(&mut self) {
        self.shared.counters.lock().unwrap().events_sent += 1;
        self.summary.event(Instant::now());
    }
    fn note_ping(&mut self) {
        self.shared.counters.lock().unwrap().pings_sent += 1;
        self.summary.ping();
    }
    fn note_ok(&mut self) {
        {
            let mut c = self.shared.counters.lock().unwrap();
            c.ok += 1;
            c.last_ok = Some(Instant::now());
        }
        self.summary.ok();
        for w in self.pending.drain(..) {
            let _ = w.send(Ok(
                "pulsed the reset line; the HID microcontroller answers again".into(),
            ));
        }
    }
    fn note_error(&mut self, e: &ReqError) {
        {
            let mut c = self.shared.counters.lock().unwrap();
            e.kind.add_to(&mut c.errors);
            c.last_error = Some((e.msg.clone(), Instant::now()));
        }
        self.summary.error(e.kind);
    }

    fn session(&mut self, conn: &mut dyn Transport) -> Result<Outcome, Fault> {
        loop {
            if let Some(line) = self.summary.poll(Instant::now()) {
                tracing::info!("{line}");
            }
            if self.shared.stopping() && self.shared.queue_empty() {
                // Release everything on the target before leaving.
                tracing::info!("hid: clearing events");
                self.note_event();
                self.process_request(conn, Command::Clear.encode())?;
                return Ok(Outcome::Stopped);
            }
            if self.shared.reset_required.load(Ordering::Relaxed) {
                self.set_busy(true);
                let manual = !self.shared.waiters.lock().unwrap().is_empty();
                if manual {
                    tracing::info!("hid: reset requested: releasing all keys and buttons first");
                    self.shared.queue.lock().unwrap().q.clear();
                    self.note_event();
                    self.process_request(conn, Command::Clear.encode())?;
                }
                return Ok(Outcome::ResetRequested);
            }
            match self.shared.pop(self.p.idle_ping) {
                None => {
                    self.note_ping();
                    self.process_request(conn, proto::REQUEST_PING)?;
                }
                Some(c) => {
                    if matches!(
                        c,
                        Command::SetKeyboardOutput(_) | Command::SetMouseOutput(_)
                    ) {
                        self.set_busy(true);
                    }
                    self.note_event();
                    if !self.process_request(conn, c.encode())? {
                        self.shared.push_clearing(Command::Clear);
                    }
                }
            }
        }
    }

    /// Port of kvmd `__process_request`. `Ok(false)` means it gave up (queue gets cleared).
    fn process_request(
        &mut self,
        conn: &mut dyn Transport,
        mut req: [u8; 8],
    ) -> Result<bool, Fault> {
        let mut messages: Vec<String> = Vec::new();
        let mut live = false;
        let mut common = self.p.common_retries;
        let mut reads = self.p.read_retries;
        let mut retval = false;

        while self.powered() && common > 0 && reads > 0 {
            let resp = if self.p.noop {
                LEGACY_OK.to_vec()
            } else {
                conn.send(&req)?
            };
            let err = self.evaluate(&resp, &mut req, &mut reads)?;
            let Some(err) = err else { return Ok(true) };
            self.note_error(&err);
            common -= 1;
            if live {
                tracing::error!("hid: {}", err.msg);
            } else {
                messages.push(err.msg);
                if messages.len() > self.p.errors_threshold as usize {
                    messages.drain(..).for_each(|m| tracing::error!("hid: {m}"));
                    live = true;
                }
            }
            if err.perm {
                retval = true;
                break;
            }
            self.set_online(false);
            if common > 0 && reads > 0 {
                self.shared.sleep(self.p.retries_delay);
            }
        }
        if !self.powered() {
            self.set_online(false);
            return Ok(true);
        }
        let last = messages.last().cloned();
        messages.drain(..).for_each(|m| tracing::error!("hid: {m}"));
        if common == 0 || reads == 0 {
            tracing::error!("hid: can't process request due to many errors: {req:02x?}");
            self.fail_pending(format!(
                "no valid answer from the MCU{}",
                last.map(|m| format!(": {m}")).unwrap_or_default()
            ));
        }
        Ok(retval)
    }

    /// `Ok(None)` = success.
    fn evaluate(
        &mut self,
        resp: &[u8],
        req: &mut [u8; 8],
        reads: &mut u32,
    ) -> Result<Option<ReqError>, Fault> {
        if resp.len() < 4 {
            *reads -= 1;
            return Ok(Some(ReqError::temp(
                ErrKind::NoResponse,
                format!("no response from HID: request={req:02x?}"),
            )));
        }
        if !proto::check_response(resp) {
            *req = proto::REQUEST_REPEAT;
            return Ok(Some(ReqError::temp(
                ErrKind::BadCrc,
                "invalid response CRC; requesting response again".into(),
            )));
        }
        Ok(match proto::parse_response(resp) {
            Response::Timeout => Some(ReqError::temp(
                ErrKind::Timeout,
                format!("request timeout from HID: request={req:02x?}"),
            )),
            Response::CrcError => Some(ReqError::temp(
                ErrKind::CrcError,
                format!("CRC error of request reported by HID: request={req:02x?}"),
            )),
            Response::Unknown => Some(ReqError::perm(
                ErrKind::Unknown,
                format!("HID did not recognize the request={req:02x?}"),
            )),
            Response::Rebooted => Some(ReqError::perm(
                ErrKind::Rebooted,
                "no previous command state inside HID, seems it was rebooted".into(),
            )),
            Response::LegacyOk => {
                self.set_online(true);
                self.note_ok();
                None
            }
            Response::State(st) => {
                self.set_pong(st);
                self.note_ok();
                if st.reset_required() {
                    if self.p.reset_self {
                        return Err(Fault::SelfReset);
                    }
                    if self.gpio.cfg.is_some() {
                        self.shared.reset_required.store(true, Ordering::Relaxed);
                    } else if !self.told_no_line {
                        tracing::warn!(
                            "hid: the MCU asks for a reset, but no reset line is configured (hid.reset_pin) and hid.reset_self is false"
                        );
                        self.told_no_line = true;
                    }
                }
                None
            }
            Response::Invalid(_) => Some(ReqError::temp(
                ErrKind::Invalid,
                format!("invalid response from HID: request={req:02x?}, response={resp:02x?}"),
            )),
        })
    }

    fn powered(&mut self) -> bool {
        self.power.as_mut().is_none_or(|p| p())
    }

    fn set_online(&mut self, v: bool) {
        self.online = v;
        self.publish();
    }
    fn set_busy(&mut self, v: bool) {
        self.busy = v;
        self.publish();
    }
    fn set_pong(&mut self, st: McuStatus) {
        self.online = true;
        self.busy = st.reset_required();
        self.status = Some(st);
        self.publish();
    }

    fn publish(&self) {
        let new = state_from(self.online, self.busy, self.status);
        self.shared.state.send_if_modified(|cur| {
            if *cur != new {
                tracing::info!(
                    "hid: state: online={} busy={} keyboard_online={} mouse_online={} mouse_absolute={} outputs kbd={:?} mouse={:?} connected={:?} leds caps={} num={} scroll={} raw {}",
                    new.online,
                    new.busy,
                    new.keyboard_online,
                    new.mouse_online,
                    new.mouse_absolute,
                    new.keyboard_output,
                    new.mouse_output,
                    new.connected,
                    new.leds.caps,
                    new.leds.num,
                    new.leds.scroll,
                    raw_flags(self.status)
                );
                *cur = new;
                true
            } else {
                false
            }
        });
    }
}

/// The raw status bytes of the last pong for the log: `pong=0x18 outputs1=0x00 outputs2=0x00`
/// (pong bits: 0 caps, 1 scroll, 2 num, 3 keyboard offline, 4 mouse offline, 6 reset required).
fn raw_flags(status: Option<McuStatus>) -> String {
    match status {
        Some(s) => format!(
            "pong={:#04x} outputs1={:#04x} outputs2={:#04x}",
            s.pong, s.outputs1, s.outputs2
        ),
        None => "none (no status yet)".into(),
    }
}

/// The published state for the link state and the last pong (pure, for tests).
fn state_from(online: bool, busy: bool, status: Option<McuStatus>) -> HidState {
    let st = status.unwrap_or(McuStatus {
        pong: 0,
        outputs1: 0,
        outputs2: 0,
        extended: false,
    });
    let mouse = proto::active_mouse(st.outputs1);
    let absolute = !(online && matches!(mouse, MouseOutput::UsbRel | MouseOutput::Ps2));
    let dynamic = st.outputs1 & 0x80 != 0;
    HidState {
        online,
        busy,
        keyboard_online: online && !st.keyboard_offline(),
        mouse_online: online && !st.mouse_offline(),
        leds: Leds {
            caps: st.caps(),
            num: st.num(),
            scroll: st.scroll(),
        },
        mouse_absolute: absolute,
        keyboard_output: dynamic.then(|| proto::active_keyboard(st.outputs1)),
        mouse_output: dynamic.then_some(mouse),
        connected: (st.outputs2 & 0x80 != 0).then_some(st.outputs2 & 0x40 != 0),
        mouse_switchable: false,
        digitizer: None,
        digitizer_mode: None,
        digitizer_saved: None,
        digitizer_note: None,
    }
}

// ---------------------------------------------------------------------------------------

/// The reset line: its settings and the opened output (or why it could not be opened).
struct Gpio {
    cfg: Option<ResetLine>,
    out: Result<Box<dyn LineOut>, String>,
}

impl Gpio {
    fn none() -> Self {
        Self {
            cfg: None,
            out: Err("no reset line configured".into()),
        }
    }

    /// Drive the line to its reset level for `pulse`, then back to idle (kvmd `gpio.reset()`
    /// without the 1 s sleep, which the caller does). The line idles at `inverted` (high when
    /// inverted) and is driven to the opposite level.
    fn pulse(&mut self) -> Result<(), String> {
        let Some(c) = &self.cfg else {
            return Err("no reset line configured".into());
        };
        let out = self.out.as_mut().map_err(|e| e.clone())?;
        let idle_high = c.inverted;
        let asserted = out.set_high(!idle_high);
        std::thread::sleep(c.pulse);
        let back = out.set_high(idle_high);
        asserted.and(back)
    }
}

#[cfg(test)]
mod tests;
