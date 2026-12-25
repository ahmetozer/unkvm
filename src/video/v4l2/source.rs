// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Ahmet OZER

//! `V4l2Source`: capture from an HDMI-CSI bridge (TC358743) with DV timings,
//! following ustreamer's `capture.c`:
//!
//! 1. open the device; load the EDID if it differs from the wanted one;
//!    subscribe to `V4L2_EVENT_SOURCE_CHANGE`;
//! 2. read `V4L2_CID_DV_RX_POWER_PRESENT` (no cable?), then
//!    `VIDIOC_QUERY_DV_TIMINGS` (`ENOLINK` = no signal, `ENOLCK` = no sync);
//! 3. `VIDIOC_S_DV_TIMINGS`, `VIDIOC_S_FMT` UYVY at that size, MMAP buffers,
//!    `VIDIOC_STREAMON`;
//! 4. stream; on a source-change event, or no frame for `frame_timeout`,
//!    stop and go back to 2; if the device vanishes, go back to 1.
//!
//! Missing device, no cable, no signal and no sync are states, reported as
//! [`Signal`] changes, never as errors. While in one of them the source sends
//! a generated picture naming the state, so viewers stay connected.
//!
//! The device is reached through [`CaptureDevice`] so the state machine can be
//! driven by a fake in tests.

use super::device::{
    is_gone, is_unsupported, poll, BufType, Capability, Device, DvQueryError, DvTimings, Event,
    FourCc, PixFormat, PollFor,
};
use super::stream::{copy_packed, Dequeued, MmapQueue};
use super::sys::{V4L2_CAP_STREAMING, V4L2_CID_DV_RX_POWER_PRESENT, V4L2_EVENT_SOURCE_CHANGE};
use crate::video::pattern::render_message;
use crate::video::types::*;
use bytes::Bytes;
use std::collections::VecDeque;
use std::io;
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Largest frame accepted from DV timings (as ustreamer's `US_VIDEO_MAX_*`).
const MAX_WIDTH: u32 = 10240;
const MAX_HEIGHT: u32 = 4320;

/// How the source waits and retries. Defaults follow ustreamer
/// (`--timeout 1`, `--device-error-delay 1`).
#[derive(Debug, Clone, Copy)]
pub struct Timing {
    /// Longest single wait inside `next_frame`.
    pub step: Duration,
    /// Between attempts to open the device or to find a signal.
    pub retry: Duration,
    /// No frame for this long while streaming: restart capture.
    pub frame_timeout: Duration,
    /// Interval of the generated "no signal" picture.
    pub placeholder_interval: Duration,
}

impl Default for Timing {
    fn default() -> Self {
        Self {
            step: Duration::from_millis(100),
            retry: Duration::from_secs(1),
            frame_timeout: Duration::from_secs(1),
            placeholder_interval: Duration::from_millis(200),
        }
    }
}

#[derive(Debug, Clone)]
pub struct V4l2Config {
    pub device: PathBuf,
    /// EDID to load into the bridge; `None` leaves it alone.
    pub edid: Option<Vec<u8>>,
    pub buffers: u32,
    /// Size of the "no signal" picture before any capture, and the capture
    /// size for devices without DV timings.
    pub width: u32,
    pub height: u32,
    pub timing: Timing,
}

/// Outcome of a bounded wait on a streaming device.
#[derive(Debug)]
pub enum Wait {
    /// A frame was copied, tightly packed, into the caller's buffer.
    Frame {
        captured_us: u64,
    },
    /// The source changed (resolution, signal); capture must restart.
    SourceChange,
    Timeout,
}

/// An opened capture device, as the state machine needs it.
pub trait CaptureDevice: Send {
    fn capability(&self) -> &Capability;
    /// `Ok(None)` if the device has no RX power control.
    fn rx_power(&mut self) -> io::Result<Option<bool>>;
    fn query_dv_timings(&mut self) -> Result<DvTimings, DvQueryError>;
    fn set_dv_timings(&mut self, t: &DvTimings) -> io::Result<()>;
    fn edid(&mut self) -> io::Result<Vec<u8>>;
    fn set_edid(&mut self, edid: &[u8]) -> io::Result<()>;
    fn subscribe_source_change(&mut self) -> io::Result<()>;
    /// `S_FMT`, request and map buffers, `STREAMON`. Returns the format the
    /// driver chose.
    fn start(
        &mut self,
        fourcc: FourCc,
        width: u32,
        height: u32,
        buffers: u32,
    ) -> io::Result<PixFormat>;
    fn stop(&mut self);
    /// Wait for the newest frame or an event, at most `timeout`.
    fn wait_frame(&mut self, timeout: Duration, out: &mut Vec<u8>) -> io::Result<Wait>;
    /// While not streaming: wait for an event, at most `timeout`. True on a
    /// source change.
    fn wait_event(&mut self, timeout: Duration) -> io::Result<bool>;
}

/// Opens devices; the real one calls `open(2)`, tests use a fake.
pub trait Opener: Send {
    fn open(&mut self, path: &Path) -> io::Result<Box<dyn CaptureDevice>>;
}

// ---------------------------------------------------------------- real device

/// "auto" looks for the CSI bridge on every attempt (not once at start-up);
/// a bridge that comes back under another node number (driver rebound) is
/// found again (see [`super::detect::Tracker`]).
#[derive(Default)]
pub struct RealOpener(super::detect::Tracker);

impl Opener for RealOpener {
    fn open(&mut self, path: &Path) -> io::Result<Box<dyn CaptureDevice>> {
        let (dev, _) = self.0.open(
            path,
            super::detect::Want::Csi,
            RealDevice::open,
            |d| &d.cap,
            super::detect::scan,
        )?;
        Ok(Box::new(dev))
    }
}

/// [`CaptureDevice`] on a real V4L2 node.
pub struct RealDevice {
    dev: Arc<Device>,
    cap: Capability,
    t: BufType,
    queue: Option<MmapQueue>,
    fmt: Option<PixFormat>,
}

impl RealDevice {
    pub fn open(path: &Path) -> io::Result<Self> {
        let dev = Device::open(path)?;
        let cap = dev.query_cap()?;
        let t = cap.capture_buf_type().ok_or_else(|| {
            io::Error::other(format!(
                "{} ({}) cannot capture video",
                path.display(),
                cap.driver
            ))
        })?;
        if !cap.has(V4L2_CAP_STREAMING) {
            return Err(io::Error::other(format!(
                "{} ({}) does not support streaming I/O",
                path.display(),
                cap.driver
            )));
        }
        if !t.is_mplane() {
            if let Err(e) = dev.set_input(0) {
                if !is_unsupported(&e) {
                    return Err(e);
                }
            }
        }
        Ok(Self {
            dev: Arc::new(dev),
            cap,
            t,
            queue: None,
            fmt: None,
        })
    }
}

/// Monotonic clock in microseconds, the clock V4L2 buffer timestamps use.
fn monotonic_us() -> u64 {
    let mut ts = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: valid out pointer.
    unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut ts) };
    (ts.tv_sec as u64) * 1_000_000 + (ts.tv_nsec as u64) / 1000
}

impl CaptureDevice for RealDevice {
    fn capability(&self) -> &Capability {
        &self.cap
    }

    fn rx_power(&mut self) -> io::Result<Option<bool>> {
        match self.dev.get_control(V4L2_CID_DV_RX_POWER_PRESENT) {
            Ok(v) => Ok(Some(v != 0)),
            Err(e) if is_unsupported(&e) => Ok(None),
            Err(e) => Err(e),
        }
    }

    fn query_dv_timings(&mut self) -> Result<DvTimings, DvQueryError> {
        self.dev.query_dv_timings()
    }

    fn set_dv_timings(&mut self, t: &DvTimings) -> io::Result<()> {
        self.dev.set_dv_timings(t)
    }

    fn edid(&mut self) -> io::Result<Vec<u8>> {
        self.dev.get_edid()
    }

    fn set_edid(&mut self, edid: &[u8]) -> io::Result<()> {
        self.dev.set_edid(edid)
    }

    fn subscribe_source_change(&mut self) -> io::Result<()> {
        self.dev.subscribe_event(V4L2_EVENT_SOURCE_CHANGE, 0)
    }

    fn start(
        &mut self,
        fourcc: FourCc,
        width: u32,
        height: u32,
        buffers: u32,
    ) -> io::Result<PixFormat> {
        self.stop();
        let fmt = self.dev.set_format(self.t, fourcc, width, height, 0)?;
        let mut q = MmapQueue::new(self.dev.clone(), self.t, buffers)?;
        q.start()?;
        self.queue = Some(q);
        self.fmt = Some(fmt);
        Ok(fmt)
    }

    fn stop(&mut self) {
        self.queue = None; // Drop: STREAMOFF, munmap, REQBUFS 0
        self.fmt = None;
    }

    fn wait_frame(&mut self, timeout: Duration, out: &mut Vec<u8>) -> io::Result<Wait> {
        let (Some(q), Some(fmt)) = (self.queue.as_mut(), self.fmt) else {
            return Err(io::Error::other("not streaming"));
        };
        let row = fmt.width as usize * 2;
        let stride = (fmt.bytesperline as usize).max(row);
        let need = stride * (fmt.height as usize).saturating_sub(1) + row;
        // Frames shorter than a full picture are broken (ustreamer's min frame size).
        let (d, _skipped) = q.dequeue_latest(timeout, &|b, _| b.bytesused as usize >= need)?;
        match d {
            Dequeued::Buffer(b) => {
                let age = monotonic_us().saturating_sub(b.timestamp_us);
                let captured_us = if b.timestamp_us > 0 && age < 1_000_000 {
                    now_us().saturating_sub(age)
                } else {
                    now_us()
                };
                let r = copy_packed(
                    &q.data(b.index)[..b.bytesused as usize],
                    stride,
                    row,
                    fmt.height as usize,
                    out,
                );
                q.requeue(b)?;
                r?;
                Ok(Wait::Frame { captured_us })
            }
            Dequeued::Event(Event::SourceChange { .. } | Event::Eos) => Ok(Wait::SourceChange),
            Dequeued::Event(Event::Other(_)) | Dequeued::Timeout => Ok(Wait::Timeout),
        }
    }

    fn wait_event(&mut self, timeout: Duration) -> io::Result<bool> {
        let r = poll(self.dev.as_raw_fd(), timeout, PollFor::EventsOnly)?;
        if r.event {
            return Ok(matches!(
                self.dev.dequeue_event()?,
                Event::SourceChange { .. } | Event::Eos
            ));
        }
        if r.error {
            // Do not spin on a node that keeps reporting POLLERR.
            std::thread::sleep(timeout);
        }
        Ok(false)
    }
}

// ------------------------------------------------------------- state machine

enum State {
    /// No device open; try again at `retry_at`.
    Closed { retry_at: Instant },
    /// Device open, not streaming (no cable / signal / sync, or just opened).
    Waiting {
        dev: Box<dyn CaptureDevice>,
        probe_at: Instant,
    },
    Streaming {
        dev: Box<dyn CaptureDevice>,
        fmt: PixFormat,
        format: PixelFormat,
        last_frame: Instant,
    },
}

/// V4L2 capture source for HDMI-CSI bridges; see the module docs.
pub struct V4l2Source {
    cfg: V4l2Config,
    opener: Box<dyn Opener>,
    state: State,
    signal: Option<Signal>,
    /// Why there is no picture, shown in the placeholder and logged once.
    reason: String,
    events: VecDeque<SourceEvent>,
    placeholder: Option<(u32, u32, String, Bytes)>,
    placeholder_at: Instant,
    /// Last captured size, reused for the placeholder.
    last_size: Option<(u32, u32)>,
    buf: Vec<u8>,
    /// Count of capture restarts (source change, timeout, error).
    pub restarts: u64,
}

impl V4l2Source {
    /// The real device at `cfg.device`. Never fails: a missing device is a state.
    pub fn new(cfg: V4l2Config) -> Self {
        Self::with_opener(cfg, Box::<RealOpener>::default())
    }

    pub fn with_opener(cfg: V4l2Config, opener: Box<dyn Opener>) -> Self {
        let now = Instant::now();
        Self {
            cfg,
            opener,
            state: State::Closed { retry_at: now },
            signal: None,
            reason: String::new(),
            events: VecDeque::new(),
            placeholder: None,
            placeholder_at: now,
            last_size: None,
            buf: Vec::new(),
            restarts: 0,
        }
    }

    pub fn signal(&self) -> Option<Signal> {
        self.signal
    }

    fn path(&self) -> String {
        self.cfg.device.display().to_string()
    }

    /// Record a state change: queue a `Signal` event and log one line, but
    /// only when the state or its reason changed.
    fn set_signal(&mut self, s: Signal, reason: String) {
        if self.signal == Some(s) && self.reason == reason {
            return;
        }
        if s == Signal::Ok {
            tracing::info!("video: {}: {reason}", self.path());
        } else {
            tracing::warn!(
                "video: {}: {reason}; sending a \"{}\" picture until it recovers",
                self.path(),
                placeholder_text(s)
            );
        }
        if self.signal != Some(s) {
            self.events.push_back(SourceEvent::Signal(s));
        }
        self.signal = Some(s);
        self.reason = reason;
    }

    fn close(&mut self, now: Instant) {
        self.state = State::Closed {
            retry_at: now + self.cfg.timing.retry,
        };
    }

    fn try_open(&mut self, now: Instant) {
        let mut dev = match self.opener.open(&self.cfg.device) {
            Ok(d) => d,
            Err(e) => {
                let what = if is_gone(&e) {
                    format!("no capture device ({e})")
                } else {
                    format!("cannot use capture device: {e}")
                };
                self.set_signal(Signal::NoDevice, what);
                self.close(now);
                return;
            }
        };
        let c = dev.capability().clone();
        tracing::debug!("video: opened {} ({}, {})", self.path(), c.driver, c.card);
        if let Some(want) = self.cfg.edid.clone() {
            load_edid(&mut *dev, &want, &self.path());
        }
        if let Err(e) = dev.subscribe_source_change() {
            tracing::debug!("video: no source-change events on {}: {e}", self.path());
        }
        self.state = State::Waiting { dev, probe_at: now };
    }

    /// Look for a usable signal and start streaming if there is one.
    fn probe(&mut self, mut dev: Box<dyn CaptureDevice>, now: Instant) {
        let retry = now + self.cfg.timing.retry;
        macro_rules! wait_with {
            ($sig:expr, $why:expr) => {{
                self.set_signal($sig, $why);
                self.state = State::Waiting {
                    dev,
                    probe_at: retry,
                };
                return;
            }};
        }
        macro_rules! gone_or_wait {
            ($e:expr, $what:expr) => {{
                let e = $e;
                if is_gone(&e) {
                    self.set_signal(Signal::NoDevice, format!("device lost ({e})"));
                    self.close(now);
                    return;
                }
                wait_with!(Signal::Unstable, format!("{}: {e}", $what))
            }};
        }
        match dev.rx_power() {
            Ok(Some(false)) => wait_with!(Signal::NoCable, "no cable (no HDMI +5V)".into()),
            Ok(_) => {}
            Err(e) => gone_or_wait!(e, "reading RX power"),
        }
        let (width, height, desc) = match dev.query_dv_timings() {
            Ok(t) => {
                if t.width == 0
                    || t.height == 0
                    || t.width > MAX_WIDTH
                    || t.height > MAX_HEIGHT
                    || PixelFormat::Uyvy.frame_len(t.width, t.height).is_none()
                {
                    wait_with!(Signal::Unstable, format!("unsupported timings {t:?}"));
                }
                if let Err(e) = dev.set_dv_timings(&t) {
                    gone_or_wait!(e, "applying DV timings");
                }
                (t.width, t.height, format!("{t:?}"))
            }
            Err(DvQueryError::NoSignal) => wait_with!(Signal::Lost, "no signal".into()),
            Err(DvQueryError::NoSync) => wait_with!(Signal::Unstable, "no sync on signal".into()),
            Err(DvQueryError::Unsupported) => {
                // Not a bridge: capture at the configured size.
                (self.cfg.width, self.cfg.height, "no DV timings".to_string())
            }
            Err(DvQueryError::Io(e)) => gone_or_wait!(e, "querying DV timings"),
        };
        let fmt = match dev.start(FourCc::UYVY, width, height, self.cfg.buffers) {
            Ok(f) => f,
            Err(e) => gone_or_wait!(e, "starting capture"),
        };
        let format = match fmt.fourcc {
            FourCc::UYVY => PixelFormat::Uyvy,
            FourCc::YUYV => PixelFormat::Yuyv,
            other => {
                dev.stop();
                wait_with!(
                    Signal::Unstable,
                    format!("device gives {other}, this source needs UYVY or YUYV")
                );
            }
        };
        if PixelFormat::Uyvy.frame_len(fmt.width, fmt.height).is_none() {
            dev.stop();
            wait_with!(
                Signal::Unstable,
                format!("driver chose unusable size {}x{}", fmt.width, fmt.height)
            );
        }
        self.last_size = Some((fmt.width, fmt.height));
        self.set_signal(
            Signal::Ok,
            format!(
                "capturing {}x{} {} ({desc}, {} driver)",
                fmt.width,
                fmt.height,
                fmt.fourcc,
                dev.capability().driver
            ),
        );
        self.state = State::Streaming {
            dev,
            fmt,
            format,
            last_frame: now,
        };
    }

    /// Restart capture after a source change, timeout or error.
    fn restart(&mut self, mut dev: Box<dyn CaptureDevice>, now: Instant, why: &str) {
        tracing::info!("video: {}: {why}, restarting capture", self.path());
        self.restarts += 1;
        dev.stop();
        self.state = State::Waiting { dev, probe_at: now };
    }

    fn placeholder_frame(&mut self) -> RawFrame {
        let s = self.signal.unwrap_or(Signal::NoDevice);
        let text = placeholder_text(s);
        let (mut w, mut h) = self.last_size.unwrap_or((self.cfg.width, self.cfg.height));
        w &= !1;
        h &= !1;
        if PixelFormat::I420.frame_len(w, h).is_none() {
            (w, h) = (640, 360);
        }
        let fresh = matches!(&self.placeholder, Some((pw, ph, pt, _)) if *pw == w && *ph == h && pt == text);
        if !fresh {
            let data = render_message(w, h, text).expect("even, non-zero size");
            self.placeholder = Some((w, h, text.to_string(), Bytes::from(data)));
        }
        let data = self.placeholder.as_ref().expect("set above").3.clone();
        RawFrame {
            format: PixelFormat::I420,
            width: w,
            height: h,
            captured_us: now_us(),
            data,
        }
    }

    fn step(&mut self) -> anyhow::Result<SourceEvent> {
        let now = Instant::now();
        let t = self.cfg.timing;
        let state = std::mem::replace(&mut self.state, State::Closed { retry_at: now });
        match state {
            State::Closed { retry_at } if now >= retry_at => {
                self.try_open(now);
                // Probe at once, so the first thing reported is the real state.
                let st = std::mem::replace(&mut self.state, State::Closed { retry_at: now });
                match st {
                    State::Waiting { dev, .. } => self.probe(dev, now),
                    other => self.state = other,
                }
            }
            State::Waiting { dev, probe_at } if now >= probe_at => self.probe(dev, now),
            State::Streaming {
                mut dev,
                fmt,
                format,
                last_frame,
            } => {
                let mut buf = std::mem::take(&mut self.buf);
                let r = dev.wait_frame(t.step, &mut buf);
                let now = Instant::now();
                let ev = match r {
                    Ok(Wait::Frame { captured_us }) => {
                        let data = Bytes::copy_from_slice(&buf);
                        self.state = State::Streaming {
                            dev,
                            fmt,
                            format,
                            last_frame: now,
                        };
                        SourceEvent::Frame(RawFrame {
                            format,
                            width: fmt.width,
                            height: fmt.height,
                            captured_us,
                            data,
                        })
                    }
                    Ok(Wait::SourceChange) => {
                        self.restart(dev, now, "source changed");
                        SourceEvent::Idle
                    }
                    Ok(Wait::Timeout) if now - last_frame >= t.frame_timeout => {
                        self.restart(dev, now, "no frames");
                        SourceEvent::Idle
                    }
                    Ok(Wait::Timeout) => {
                        self.state = State::Streaming {
                            dev,
                            fmt,
                            format,
                            last_frame,
                        };
                        SourceEvent::Idle
                    }
                    Err(e) if is_gone(&e) => {
                        dev.stop();
                        self.restarts += 1;
                        self.set_signal(Signal::NoDevice, format!("device lost ({e})"));
                        self.close(now);
                        SourceEvent::Idle
                    }
                    Err(e) => {
                        self.restart(dev, now, &format!("capture error ({e})"));
                        SourceEvent::Idle
                    }
                };
                self.buf = buf;
                return Ok(self.events.pop_front().unwrap_or(ev));
            }
            other => self.state = other,
        }
        if let Some(e) = self.events.pop_front() {
            return Ok(e);
        }
        if matches!(self.state, State::Streaming { .. }) {
            return Ok(SourceEvent::Idle);
        }
        // No picture: send the placeholder on schedule, otherwise wait.
        let now = Instant::now();
        if now >= self.placeholder_at {
            self.placeholder_at = now + t.placeholder_interval;
            return Ok(SourceEvent::Frame(self.placeholder_frame()));
        }
        let next = match &self.state {
            State::Closed { retry_at } => *retry_at,
            State::Waiting { probe_at, .. } => *probe_at,
            State::Streaming { .. } => now,
        };
        let wait = next
            .min(self.placeholder_at)
            .saturating_duration_since(now)
            .min(t.step);
        if let State::Waiting { dev, probe_at } = &mut self.state {
            match dev.wait_event(wait) {
                Ok(true) => *probe_at = Instant::now(), // signal may be back
                Ok(false) => {}
                Err(e) if is_gone(&e) => {
                    self.set_signal(Signal::NoDevice, format!("device lost ({e})"));
                    self.close(Instant::now());
                }
                Err(e) => return Err(e.into()),
            }
        } else {
            std::thread::sleep(wait);
        }
        Ok(self.events.pop_front().unwrap_or(SourceEvent::Idle))
    }
}

impl VideoSource for V4l2Source {
    fn next_frame(&mut self) -> anyhow::Result<SourceEvent> {
        if let Some(e) = self.events.pop_front() {
            return Ok(e);
        }
        self.step()
    }
}

fn placeholder_text(s: Signal) -> &'static str {
    match s {
        Signal::Ok => "",
        Signal::Lost => "NO SIGNAL",
        Signal::Unstable => "NO SYNC",
        Signal::NoCable => "NO CABLE",
        Signal::NoDevice => "NO VIDEO DEVICE",
    }
}

/// Load `want` unless the device already has it (loading makes the bridge
/// toggle hot-plug, so it must not happen on every reopen).
fn load_edid(dev: &mut dyn CaptureDevice, want: &[u8], path: &str) {
    match dev.edid() {
        Ok(cur) if cur == want => {
            tracing::debug!("video: {path}: EDID already loaded");
            return;
        }
        Err(e) if is_unsupported(&e) => {
            tracing::debug!("video: {path}: no EDID support ({e})");
            return;
        }
        _ => {}
    }
    match dev.set_edid(want) {
        Ok(()) => tracing::info!("video: {path}: loaded {}-byte EDID", want.len()),
        Err(e) => tracing::warn!("video: {path}: cannot load EDID: {e}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::video::v4l2::sys::{V4L2_CAP_STREAMING, V4L2_CAP_VIDEO_CAPTURE};
    use std::sync::Mutex;

    /// What the fake HDMI input currently shows.
    #[derive(Clone, Copy, Debug, PartialEq)]
    enum Input {
        NoCable,
        NoSignal,
        NoSync,
        Mode(u32, u32),
        NotDv,
    }

    #[derive(Default)]
    struct World {
        present: bool,
        input: Option<Input>,
        rx_power_supported: bool,
        edid: Vec<u8>,
        edid_supported: bool,
        edid_writes: u32,
        opens: u32,
        starts: Vec<(u32, u32)>,
        applied: Vec<(u32, u32)>,
        streaming: bool,
        stream_size: (u32, u32),
        pending_change: bool,
        /// Stop delivering frames (stuck receiver).
        stall: bool,
        /// Next wait fails with this errno.
        fail_errno: Option<i32>,
        /// Driver gives back this fourcc instead of the requested one.
        force_fourcc: Option<FourCc>,
        frames: u32,
    }

    type Shared = Arc<Mutex<World>>;

    struct FakeOpener(Shared);
    struct FakeDev(Shared, Capability);

    fn errno(n: i32) -> io::Error {
        io::Error::from_raw_os_error(n)
    }

    impl Opener for FakeOpener {
        fn open(&mut self, _: &Path) -> io::Result<Box<dyn CaptureDevice>> {
            let mut w = self.0.lock().unwrap();
            if !w.present {
                return Err(errno(libc::ENOENT));
            }
            w.opens += 1;
            Ok(Box::new(FakeDev(
                self.0.clone(),
                Capability {
                    driver: "unicam".into(),
                    card: "fake".into(),
                    bus_info: String::new(),
                    caps: V4L2_CAP_VIDEO_CAPTURE | V4L2_CAP_STREAMING,
                },
            )))
        }
    }

    impl FakeDev {
        fn w(&self) -> std::sync::MutexGuard<'_, World> {
            self.0.lock().unwrap()
        }
        fn check_present(&self) -> io::Result<()> {
            if self.w().present {
                Ok(())
            } else {
                Err(errno(libc::ENODEV))
            }
        }
    }

    impl CaptureDevice for FakeDev {
        fn capability(&self) -> &Capability {
            &self.1
        }
        fn rx_power(&mut self) -> io::Result<Option<bool>> {
            self.check_present()?;
            let w = self.w();
            if !w.rx_power_supported {
                return Ok(None);
            }
            Ok(Some(w.input != Some(Input::NoCable)))
        }
        fn query_dv_timings(&mut self) -> Result<DvTimings, DvQueryError> {
            self.check_present().map_err(DvQueryError::Io)?;
            match self.w().input.unwrap_or(Input::NoSignal) {
                Input::NoCable | Input::NoSignal => Err(DvQueryError::NoSignal),
                Input::NoSync => Err(DvQueryError::NoSync),
                Input::NotDv => Err(DvQueryError::Unsupported),
                Input::Mode(w, h) => Ok(DvTimings::new(w, h, 148_500_000, w + 280, h + 45)),
            }
        }
        fn set_dv_timings(&mut self, t: &DvTimings) -> io::Result<()> {
            self.check_present()?;
            self.w().applied.push((t.width, t.height));
            Ok(())
        }
        fn edid(&mut self) -> io::Result<Vec<u8>> {
            let w = self.w();
            if !w.edid_supported {
                return Err(errno(libc::ENOTTY));
            }
            Ok(w.edid.clone())
        }
        fn set_edid(&mut self, e: &[u8]) -> io::Result<()> {
            let mut w = self.w();
            w.edid = e.to_vec();
            w.edid_writes += 1;
            Ok(())
        }
        fn subscribe_source_change(&mut self) -> io::Result<()> {
            Ok(())
        }
        fn start(&mut self, f: FourCc, width: u32, height: u32, _: u32) -> io::Result<PixFormat> {
            self.check_present()?;
            let mut w = self.w();
            w.streaming = true;
            w.stream_size = (width, height);
            w.starts.push((width, height));
            Ok(PixFormat {
                fourcc: w.force_fourcc.unwrap_or(f),
                width,
                height,
                bytesperline: width * 2,
                sizeimage: width * height * 2,
            })
        }
        fn stop(&mut self) {
            self.w().streaming = false;
        }
        fn wait_frame(&mut self, timeout: Duration, out: &mut Vec<u8>) -> io::Result<Wait> {
            let mut w = self.w();
            if let Some(e) = w.fail_errno.take() {
                return Err(errno(e));
            }
            if !w.present {
                return Err(errno(libc::ENODEV));
            }
            assert!(w.streaming, "wait_frame while not streaming");
            if std::mem::take(&mut w.pending_change) {
                return Ok(Wait::SourceChange);
            }
            if w.stall || !matches!(w.input, Some(Input::Mode(..)) | Some(Input::NotDv)) {
                drop(w);
                std::thread::sleep(timeout.min(Duration::from_millis(5)));
                return Ok(Wait::Timeout);
            }
            let (sw, sh) = w.stream_size;
            w.frames += 1;
            out.clear();
            out.resize((sw * sh * 2) as usize, w.frames as u8);
            Ok(Wait::Frame {
                captured_us: now_us(),
            })
        }
        fn wait_event(&mut self, timeout: Duration) -> io::Result<bool> {
            let changed = std::mem::take(&mut self.w().pending_change);
            if !changed {
                std::thread::sleep(timeout.min(Duration::from_millis(5)));
            }
            Ok(changed)
        }
    }

    fn fast_timing() -> Timing {
        Timing {
            step: Duration::from_millis(20),
            retry: Duration::from_millis(40),
            frame_timeout: Duration::from_millis(100),
            placeholder_interval: Duration::from_millis(30),
        }
    }

    fn source(world: &Shared, edid: Option<Vec<u8>>) -> V4l2Source {
        V4l2Source::with_opener(
            V4l2Config {
                device: "/dev/fake".into(),
                edid,
                buffers: 4,
                width: 320,
                height: 180,
                timing: fast_timing(),
            },
            Box::new(FakeOpener(world.clone())),
        )
    }

    fn world(input: Input) -> Shared {
        Arc::new(Mutex::new(World {
            present: true,
            input: Some(input),
            rx_power_supported: true,
            edid_supported: true,
            ..Default::default()
        }))
    }

    /// What the source produced, in a compact form.
    #[derive(Debug, PartialEq, Clone)]
    enum Seen {
        Sig(Signal),
        Frame(PixelFormat, u32, u32),
    }

    /// Run until `pred` matches (or panic after `limit`). Every call must
    /// return within a bounded time.
    fn run_until(s: &mut V4l2Source, limit: Duration, pred: impl Fn(&Seen) -> bool) -> Vec<Seen> {
        let start = Instant::now();
        let mut seen = Vec::new();
        while start.elapsed() < limit {
            let t = Instant::now();
            let ev = s.next_frame().unwrap();
            assert!(
                t.elapsed() < Duration::from_millis(150),
                "next_frame blocked {:?}",
                t.elapsed()
            );
            let x = match ev {
                SourceEvent::Frame(f) => {
                    assert_eq!(
                        Some(f.data.len()),
                        f.format.frame_len(f.width, f.height),
                        "frame size"
                    );
                    Seen::Frame(f.format, f.width, f.height)
                }
                SourceEvent::Signal(g) => Seen::Sig(g),
                SourceEvent::Idle => continue,
            };
            let done = pred(&x);
            seen.push(x);
            if done {
                return seen;
            }
        }
        panic!("condition not reached; saw {seen:?}");
    }

    fn is_frame(fmt: PixelFormat, w: u32, h: u32) -> impl Fn(&Seen) -> bool {
        move |s| *s == Seen::Frame(fmt, w, h)
    }

    const LIMIT: Duration = Duration::from_secs(3);

    #[test]
    fn missing_device_gives_placeholder_then_recovers() {
        let w = world(Input::Mode(640, 480));
        w.lock().unwrap().present = false;
        let mut s = source(&w, None);
        let seen = run_until(&mut s, LIMIT, is_frame(PixelFormat::I420, 320, 180));
        assert_eq!(seen[0], Seen::Sig(Signal::NoDevice));
        // Several placeholders, no second NoDevice event.
        run_until(&mut s, LIMIT, is_frame(PixelFormat::I420, 320, 180));
        w.lock().unwrap().present = true;
        let seen = run_until(&mut s, LIMIT, is_frame(PixelFormat::Uyvy, 640, 480));
        assert!(seen.contains(&Seen::Sig(Signal::Ok)), "{seen:?}");
        assert_eq!(s.signal(), Some(Signal::Ok));
        let g = w.lock().unwrap();
        assert_eq!(g.applied, vec![(640, 480)], "DV timings applied once");
        assert_eq!(g.starts, vec![(640, 480)]);
    }

    #[test]
    fn no_cable_then_no_signal_then_picture() {
        let w = world(Input::NoCable);
        let mut s = source(&w, None);
        let seen = run_until(&mut s, LIMIT, is_frame(PixelFormat::I420, 320, 180));
        assert_eq!(seen[0], Seen::Sig(Signal::NoCable));
        w.lock().unwrap().input = Some(Input::NoSignal);
        run_until(&mut s, LIMIT, |x| *x == Seen::Sig(Signal::Lost));
        w.lock().unwrap().input = Some(Input::NoSync);
        run_until(&mut s, LIMIT, |x| *x == Seen::Sig(Signal::Unstable));
        assert!(!w.lock().unwrap().streaming, "no streaming without signal");
        w.lock().unwrap().input = Some(Input::Mode(400, 300));
        run_until(&mut s, LIMIT, is_frame(PixelFormat::Uyvy, 400, 300));
    }

    #[test]
    fn source_change_restarts_with_new_resolution() {
        let w = world(Input::Mode(640, 480));
        let mut s = source(&w, None);
        run_until(&mut s, LIMIT, is_frame(PixelFormat::Uyvy, 640, 480));
        {
            let mut g = w.lock().unwrap();
            g.input = Some(Input::Mode(320, 256));
            g.pending_change = true;
        }
        let seen = run_until(&mut s, LIMIT, is_frame(PixelFormat::Uyvy, 320, 256));
        // Signal stayed Ok: no Signal event, no placeholder in between.
        assert!(
            seen.iter()
                .all(|x| matches!(x, Seen::Frame(PixelFormat::Uyvy, ..))),
            "{seen:?}"
        );
        assert_eq!(s.restarts, 1);
        let g = w.lock().unwrap();
        assert_eq!(g.applied, vec![(640, 480), (320, 256)]);
        assert_eq!(g.opens, 1, "device stays open across a source change");
    }

    #[test]
    fn unplug_while_streaming_shows_placeholder_at_last_size() {
        let w = world(Input::Mode(640, 480));
        let mut s = source(&w, None);
        run_until(&mut s, LIMIT, is_frame(PixelFormat::Uyvy, 640, 480));
        {
            let mut g = w.lock().unwrap();
            g.input = Some(Input::NoCable);
            g.pending_change = true;
        }
        let seen = run_until(&mut s, LIMIT, is_frame(PixelFormat::I420, 640, 480));
        assert!(seen.contains(&Seen::Sig(Signal::NoCable)), "{seen:?}");
        w.lock().unwrap().input = Some(Input::Mode(640, 480));
        w.lock().unwrap().pending_change = true; // the bridge reports hot-plug
        let seen = run_until(&mut s, LIMIT, is_frame(PixelFormat::Uyvy, 640, 480));
        assert!(seen.contains(&Seen::Sig(Signal::Ok)), "{seen:?}");
    }

    #[test]
    fn stalled_capture_restarts_after_frame_timeout() {
        let w = world(Input::Mode(400, 300));
        let mut s = source(&w, None);
        run_until(&mut s, LIMIT, is_frame(PixelFormat::Uyvy, 400, 300));
        w.lock().unwrap().stall = true;
        let t = Instant::now();
        while s.restarts == 0 {
            assert!(t.elapsed() < LIMIT);
            s.next_frame().unwrap();
        }
        assert!(
            t.elapsed() >= Duration::from_millis(90),
            "{:?}",
            t.elapsed()
        );
        w.lock().unwrap().stall = false;
        run_until(&mut s, LIMIT, is_frame(PixelFormat::Uyvy, 400, 300));
        assert_eq!(w.lock().unwrap().starts.len(), 2);
    }

    #[test]
    fn device_vanishing_reopens() {
        let w = world(Input::Mode(400, 300));
        let mut s = source(&w, None);
        run_until(&mut s, LIMIT, is_frame(PixelFormat::Uyvy, 400, 300));
        w.lock().unwrap().present = false;
        let seen = run_until(&mut s, LIMIT, is_frame(PixelFormat::I420, 400, 300));
        assert!(seen.contains(&Seen::Sig(Signal::NoDevice)), "{seen:?}");
        w.lock().unwrap().present = true;
        run_until(&mut s, LIMIT, is_frame(PixelFormat::Uyvy, 400, 300));
        assert_eq!(w.lock().unwrap().opens, 2);
    }

    #[test]
    fn transient_error_restarts_without_reopen() {
        let w = world(Input::Mode(400, 300));
        let mut s = source(&w, None);
        run_until(&mut s, LIMIT, is_frame(PixelFormat::Uyvy, 400, 300));
        w.lock().unwrap().fail_errno = Some(libc::EPIPE);
        run_until(&mut s, LIMIT, is_frame(PixelFormat::Uyvy, 400, 300));
        assert_eq!(s.restarts, 1);
        assert_eq!(w.lock().unwrap().opens, 1);
    }

    #[test]
    fn edid_loaded_only_when_different() {
        let edid = crate::video::v4l2::edid::builtin();
        let w = world(Input::Mode(400, 300));
        let mut s = source(&w, Some(edid.clone()));
        run_until(&mut s, LIMIT, is_frame(PixelFormat::Uyvy, 400, 300));
        assert_eq!(w.lock().unwrap().edid, edid);
        assert_eq!(w.lock().unwrap().edid_writes, 1);
        // Reopen: same EDID already there, not written again.
        w.lock().unwrap().present = false;
        run_until(&mut s, LIMIT, |x| *x == Seen::Sig(Signal::NoDevice));
        w.lock().unwrap().present = true;
        run_until(&mut s, LIMIT, is_frame(PixelFormat::Uyvy, 400, 300));
        assert_eq!(w.lock().unwrap().edid_writes, 1);
        // A device without EDID support is fine.
        let w2 = world(Input::Mode(400, 300));
        w2.lock().unwrap().edid_supported = false;
        let mut s2 = source(&w2, Some(edid));
        run_until(&mut s2, LIMIT, is_frame(PixelFormat::Uyvy, 400, 300));
    }

    #[test]
    fn device_without_dv_timings_uses_configured_size() {
        let w = world(Input::NotDv);
        w.lock().unwrap().rx_power_supported = false;
        let mut s = source(&w, None);
        run_until(&mut s, LIMIT, is_frame(PixelFormat::Uyvy, 320, 180));
        assert!(w.lock().unwrap().applied.is_empty());
    }

    #[test]
    fn unsupported_pixel_format_is_a_state_not_an_error() {
        let w = world(Input::Mode(400, 300));
        w.lock().unwrap().force_fourcc = Some(FourCc::MJPEG);
        let mut s = source(&w, None);
        let seen = run_until(&mut s, LIMIT, is_frame(PixelFormat::I420, 320, 180));
        assert!(seen.contains(&Seen::Sig(Signal::Unstable)), "{seen:?}");
        w.lock().unwrap().force_fourcc = Some(FourCc::YUYV);
        run_until(&mut s, LIMIT, is_frame(PixelFormat::Yuyv, 400, 300));
    }

    #[test]
    fn odd_timings_are_rejected() {
        let w = world(Input::Mode(1365, 768));
        let mut s = source(&w, None);
        let seen = run_until(&mut s, LIMIT, is_frame(PixelFormat::I420, 320, 180));
        assert!(seen.contains(&Seen::Sig(Signal::Unstable)), "{seen:?}");
        assert!(w.lock().unwrap().starts.is_empty());
    }

    #[test]
    fn real_missing_device_gives_placeholder() {
        let mut s = V4l2Source::new(V4l2Config {
            device: "/dev/unkvm-no-such-video".into(),
            edid: None,
            buffers: 4,
            width: 640,
            height: 360,
            timing: fast_timing(),
        });
        let seen = run_until(&mut s, LIMIT, is_frame(PixelFormat::I420, 640, 360));
        assert_eq!(seen[0], Seen::Sig(Signal::NoDevice));
    }

    #[test]
    fn real_non_v4l2_node_is_no_device_state() {
        // /dev/null opens but is not a V4L2 device.
        let mut s = V4l2Source::new(V4l2Config {
            device: "/dev/null".into(),
            edid: None,
            buffers: 4,
            width: 640,
            height: 360,
            timing: fast_timing(),
        });
        let seen = run_until(&mut s, LIMIT, is_frame(PixelFormat::I420, 640, 360));
        assert_eq!(seen[0], Seen::Sig(Signal::NoDevice));
    }
}
