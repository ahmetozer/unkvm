// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Ahmet OZER

//! `UvcSource`: capture from a USB HDMI dongle (`uvcvideo`).
//!
//! A dongle is a plain UVC camera as far as V4L2 is concerned: no DV timings,
//! no signal-loss events, no EDID. So the state machine is small:
//!
//! 1. open the device (resolving `auto`), enumerate formats, frame sizes and
//!    frame intervals, pick a mode with [`select`] and start streaming;
//! 2. per frame: MJPEG goes through [`MjpegDecoder`] to I420, YUYV is passed
//!    on packed (the encoder converts it). With `decode_threads` > 1 the JPEGs
//!    are decoded by a [`DecodePool`] (consecutive frames on different cores)
//!    while this thread goes on capturing; a JPEG byte-identical to the last
//!    decoded one (a still screen) is not decoded again;
//! 3. when the device vanishes (unplug, driver unbound: `ENODEV` or
//!    `POLLERR` from the node) the source reports [`Signal::NoDevice`], sends
//!    a placeholder picture, and tries to open the device again every `retry`
//!    until it returns, also under another node number
//!    ([`detect::Tracker`]);
//! 4. when no frame comes for `frame_timeout` while streaming (a device
//!    that hangs without going away) the source reports [`Signal::Lost`],
//!    closes and reopens it, and reports `Ok` again only with the next frame.
//!
//! There is no "no signal" state for the HDMI input: a dongle with nothing connected to its
//! HDMI input still streams (usually a blue or black picture), and that
//! picture is what the viewer gets. The state the UI sees is `Signal::Ok`,
//! `Signal::NoDevice`, `Signal::Lost` (the device stopped giving frames) or
//! `Signal::Unstable` (the device is there but offers nothing usable).
//!
//! Broken JPEG frames, which dongles produce now and then, are dropped and
//! counted; they are never passed on and never fatal.
//!
//! MJPEG passthrough: with a [`JpegTap`] attached, each JPEG is published to
//! it (before any decode) while it has viewers, and placeholders are
//! published JPEG-encoded. While `want_raw` is false (no H.264 viewer) the
//! JPEGs are not decoded at all.
//!
//! The device is reached through [`UvcDevice`] so the state machine can be
//! driven by a fake in tests.

use super::detect::{self, Want as DeviceWant};
use super::device::{
    is_gone, BufType, Capability, Device, DeviceKind, FormatDesc, FourCc, Fract, FrameIntervals,
    FrameSizes, PixFormat,
};
use super::source::Timing;
use super::stream::{copy_packed, Dequeued, MmapQueue};
use super::sys::V4L2_CAP_STREAMING;
use crate::video::capture::{CaptureControl, CaptureMode, Lister, ModeSize, Outcome};
use crate::video::hw_jpeg::{self, DecoderChoice, HwSetup};
use crate::video::jpeg::{self, MjpegDecoder};
use crate::video::jpeg_enc::JpegEncoder;
use crate::video::jpeg_pool::{DecodePool, Done};
use crate::video::jpeg_tap::{Availability, JpegTap};
use crate::video::pattern::render_message;
use crate::video::quality::{self, QualityControl};
use crate::video::types::*;
use bytes::Bytes;
use std::cell::Cell;
use std::collections::VecDeque;
use std::io;
use std::os::fd::{AsRawFd, RawFd};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

// ------------------------------------------------------------ mode selection

/// What the user asked for.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct WantMode {
    pub width: u32,
    pub height: u32,
    pub fps: u32,
}

/// One frame size a pixel format is offered at, with its frame intervals.
/// An empty `intervals` means the driver would not say.
#[derive(Debug, Clone, PartialEq)]
pub struct SizeOffer {
    pub width: u32,
    pub height: u32,
    pub intervals: Vec<Fract>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct FormatOffer {
    pub fourcc: FourCc,
    pub sizes: Vec<SizeOffer>,
}

/// A concrete capture mode.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Mode {
    pub fourcc: FourCc,
    pub width: u32,
    pub height: u32,
    /// `None`: the device did not report rates; leave its default.
    pub interval: Option<Fract>,
}

impl Mode {
    pub fn fps(&self) -> Option<f64> {
        self.interval.map(|i| i.fps())
    }
}

impl std::fmt::Display for Mode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} {}x{}", self.fourcc, self.width, self.height)?;
        match self.fps() {
            Some(r) => write!(f, " @{r:.0}"),
            None => Ok(()),
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Selection {
    pub chosen: Mode,
    /// The chosen mode reaches the requested rate.
    pub reaches_fps: bool,
    pub exact_size: bool,
    /// Every other mode that was considered, best first.
    pub alternatives: Vec<Mode>,
}

/// Rate tolerance: 29.97 counts as 30.
const FPS_SLACK: f64 = 0.5;

/// Choose a mode among the formats this source can handle (MJPEG and YUYV).
///
/// Order of preference: the requested size (else the nearest by area), then a
/// mode that reaches the requested rate, among those MJPEG over YUYV (so YUYV
/// only wins when MJPEG cannot reach the rate), then the highest rate.
pub fn select(offers: &[FormatOffer], want: WantMode) -> Option<Selection> {
    struct Cand {
        mode: Mode,
        key: (std::cmp::Reverse<u64>, bool, bool, u64, bool),
        reaches: bool,
        exact: bool,
    }
    let want_area = u64::from(want.width) * u64::from(want.height);
    let mut cands = Vec::new();
    for o in offers {
        let mjpeg = o.fourcc == FourCc::MJPEG;
        if !mjpeg && o.fourcc != FourCc::YUYV {
            continue;
        }
        for s in &o.sizes {
            let rates: Vec<Fract> = s.intervals.iter().copied().filter(|i| i.num > 0).collect();
            let ok = |i: &&Fract| i.fps() >= f64::from(want.fps) - FPS_SLACK;
            // The slowest rate that is still fast enough, else the fastest.
            let pick = rates
                .iter()
                .filter(ok)
                .min_by(|a, b| a.fps().total_cmp(&b.fps()))
                .or_else(|| rates.iter().max_by(|a, b| a.fps().total_cmp(&b.fps())))
                .copied();
            let reaches = pick.is_none_or(|i| i.fps() >= f64::from(want.fps) - FPS_SLACK);
            let area = u64::from(s.width) * u64::from(s.height);
            let dist = area.abs_diff(want_area);
            let exact = (s.width, s.height) == (want.width, want.height);
            let milli = pick.map_or(0, |i| (i.fps() * 1000.0) as u64);
            cands.push(Cand {
                mode: Mode {
                    fourcc: o.fourcc,
                    width: s.width,
                    height: s.height,
                    interval: pick,
                },
                key: (
                    std::cmp::Reverse(dist),
                    reaches,
                    reaches && mjpeg,
                    milli,
                    mjpeg,
                ),
                reaches,
                exact,
            });
        }
    }
    cands.sort_by_key(|a| std::cmp::Reverse(a.key));
    let mut it = cands.into_iter();
    let best = it.next()?;
    Some(Selection {
        chosen: best.mode,
        reaches_fps: best.reaches,
        exact_size: best.exact,
        alternatives: it.map(|c| c.mode).collect(),
    })
}

// ------------------------------------------------------------------- device

/// Outcome of one wait on a streaming device.
pub enum UvcWait {
    /// A frame was copied into the caller's buffer: the JPEG bytes for MJPEG,
    /// tightly packed YUYV rows otherwise.
    Frame {
        captured_us: u64,
    },
    Timeout,
}

/// What `start` negotiated.
#[derive(Debug, Clone, Copy)]
pub struct Started {
    pub fmt: PixFormat,
    /// The frame interval the driver settled on, if it reports one.
    pub interval: Option<Fract>,
}

/// An opened USB capture device, as the state machine needs it.
pub trait UvcDevice: Send {
    fn capability(&self) -> &Capability;
    fn offers(&mut self, want: WantMode) -> io::Result<Vec<FormatOffer>>;
    /// `S_FMT`, frame interval, buffers, `STREAMON`.
    fn start(&mut self, mode: &Mode, buffers: u32) -> io::Result<Started>;
    fn stop(&mut self);
    /// Wait for the newest good frame, at most `timeout`. If `wake` is
    /// given, also return (with `Timeout`) as soon as that fd is readable.
    fn wait_frame(
        &mut self,
        timeout: Duration,
        out: &mut Vec<u8>,
        wake: Option<RawFd>,
    ) -> io::Result<UvcWait>;
    /// Frames the device layer threw away as broken (cumulative).
    fn broken_frames(&self) -> u64;
    /// How this device's JPEG quality can be set, if it can.
    fn quality_backend(&self) -> Option<Arc<dyn quality::Backend>> {
        None
    }
}

pub trait UvcOpener: Send {
    fn open(&mut self, path: &Path) -> io::Result<Box<dyn UvcDevice>>;
}

/// Opens the real node; `auto` is resolved on every attempt, and a device
/// that comes back under another number (rebind, replug) is found again by
/// what it said about itself (see [`detect::Tracker`]).
pub struct RealUvcOpener(pub detect::Tracker);

impl UvcOpener for RealUvcOpener {
    fn open(&mut self, path: &Path) -> io::Result<Box<dyn UvcDevice>> {
        let (dev, _) = self.0.open(
            path,
            DeviceWant::Uvc,
            RealUvc::open,
            |d| &d.cap,
            detect::scan,
        )?;
        Ok(Box::new(dev))
    }
}

pub struct RealUvc {
    dev: Arc<Device>,
    cap: Capability,
    t: BufType,
    queue: Option<MmapQueue>,
    fmt: Option<PixFormat>,
    broken: u64,
}

impl RealUvc {
    pub fn open(path: &Path) -> io::Result<Self> {
        let dev = Device::open(path)?;
        let cap = dev.query_cap()?;
        if cap.kind() == DeviceKind::MemToMem || !cap.has(super::sys::V4L2_CAP_VIDEO_CAPTURE) {
            return Err(io::Error::other(format!(
                "{} ({}) is not a single-planar capture device",
                path.display(),
                cap.driver
            )));
        }
        if !cap.has(V4L2_CAP_STREAMING) {
            return Err(io::Error::other(format!(
                "{} ({}) does not support streaming I/O",
                path.display(),
                cap.driver
            )));
        }
        Ok(Self {
            dev: Arc::new(dev),
            cap,
            t: BufType::VideoCapture,
            queue: None,
            fmt: None,
            broken: 0,
        })
    }
}

/// Read the frame sizes and intervals of every format this source can use.
/// For stepwise sizes only the wanted size is offered, for stepwise
/// intervals the wanted rate and the fastest one.
fn read_offers(dev: &Device, t: BufType, want: WantMode) -> io::Result<Vec<FormatOffer>> {
    let mut out = Vec::new();
    for f in dev.enum_formats(t)? {
        if f.fourcc != FourCc::MJPEG && f.fourcc != FourCc::YUYV {
            continue;
        }
        let mut sizes = Vec::new();
        for s in dev.enum_frame_sizes(f.fourcc)? {
            let list: Vec<(u32, u32)> = match s {
                FrameSizes::Discrete(v) => vec![(v.width, v.height)],
                FrameSizes::Stepwise { min, max, step } => {
                    let fits = |v: u32, lo: u32, hi: u32, st: u32| {
                        v >= lo && v <= hi && (st <= 1 || (v - lo).is_multiple_of(st))
                    };
                    if fits(want.width, min.width, max.width, step.width)
                        && fits(want.height, min.height, max.height, step.height)
                    {
                        vec![(want.width, want.height)]
                    } else {
                        vec![(max.width, max.height)]
                    }
                }
            };
            for (width, height) in list {
                let mut intervals = Vec::new();
                for iv in dev.enum_frame_intervals(f.fourcc, width, height)? {
                    match iv {
                        FrameIntervals::Discrete(i) => intervals.push(i),
                        FrameIntervals::Stepwise { min, max, .. } => {
                            let w = f64::from(want.fps.max(1)).recip();
                            let (lo, hi) = (
                                f64::from(min.num) / f64::from(min.den.max(1)),
                                f64::from(max.num) / f64::from(max.den.max(1)),
                            );
                            if w >= lo && w <= hi {
                                intervals.push(Fract {
                                    num: 1,
                                    den: want.fps.max(1),
                                });
                            }
                            intervals.push(min);
                        }
                    }
                }
                sizes.push(SizeOffer {
                    width,
                    height,
                    intervals,
                });
            }
        }
        out.push(FormatOffer {
            fourcc: f.fourcc,
            sizes,
        });
    }
    Ok(out)
}

/// The MJPEG modes in `offers`, for the API: sizes with their rounded rates.
/// A size with no rates reported is left out (nothing to choose).
pub fn mjpeg_modes(offers: &[FormatOffer]) -> Vec<ModeSize> {
    let mut out: Vec<ModeSize> = Vec::new();
    for o in offers.iter().filter(|o| o.fourcc == FourCc::MJPEG) {
        for s in &o.sizes {
            let mut fps: Vec<u32> = s
                .intervals
                .iter()
                .filter(|i| i.num > 0)
                .map(|i| i.fps().round() as u32)
                .filter(|f| *f > 0)
                .collect();
            if fps.is_empty() {
                continue;
            }
            match out
                .iter_mut()
                .find(|m| (m.width, m.height) == (s.width, s.height))
            {
                Some(m) => m.fps.append(&mut fps),
                None => out.push(ModeSize {
                    width: s.width,
                    height: s.height,
                    fps,
                }),
            }
        }
    }
    crate::video::capture::sort_sizes(&mut out);
    out
}

/// Reads the MJPEG modes of the device at `path` (`auto` resolved) without
/// streaming: for the API while the pipeline is stopped.
fn real_lister(path: PathBuf, want: WantMode, tracker: detect::Tracker) -> Lister {
    Box::new(move || {
        let ((dev, _), _) = tracker.open(
            &path,
            DeviceWant::Uvc,
            |p| {
                let d = Device::open(p)?;
                let c = d.query_cap()?;
                Ok((d, c))
            },
            |(_, c)| c,
            detect::scan,
        )?;
        let offers = read_offers(&dev, BufType::VideoCapture, want)?;
        Ok(mjpeg_modes(&offers))
    })
}

/// Looks for a way to set the JPEG quality while the pipeline is stopped, on
/// the device the source opens (found again by `tracker` when renumbered).
fn real_prober(path: PathBuf, tracker: detect::Tracker) -> quality::Prober {
    Box::new(move || {
        let ((dev, _), _) = tracker
            .open(
                &path,
                DeviceWant::Uvc,
                |p| {
                    let d = Device::open(p)?;
                    let c = d.query_cap()?;
                    Ok((d, c))
                },
                |(_, c)| c,
                detect::scan,
            )
            .ok()?;
        quality::detect(&Arc::new(dev))
    })
}

/// Why a mode could not be started.
struct BeginErr {
    signal: Signal,
    msg: String,
}

/// Poll the capture device and `wake` together. True if the device is ready
/// (or reports an error, which the dequeue that follows will surface).
fn wait_either(dev: RawFd, wake: RawFd, timeout: Duration) -> io::Result<bool> {
    let mut fds = [
        libc::pollfd {
            fd: dev,
            events: libc::POLLIN | libc::POLLPRI,
            revents: 0,
        },
        libc::pollfd {
            fd: wake,
            events: libc::POLLIN,
            revents: 0,
        },
    ];
    let ms = timeout.as_millis().min(i32::MAX as u128) as i32;
    // SAFETY: two valid pollfds.
    let r = unsafe { libc::poll(fds.as_mut_ptr(), 2, ms) };
    if r < 0 {
        let e = io::Error::last_os_error();
        if e.kind() == io::ErrorKind::Interrupted {
            return Ok(false);
        }
        return Err(e);
    }
    Ok(fds[0].revents != 0)
}

fn monotonic_us() -> u64 {
    let mut ts = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: valid out pointer.
    unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut ts) };
    (ts.tv_sec as u64) * 1_000_000 + (ts.tv_nsec as u64) / 1000
}

impl UvcDevice for RealUvc {
    fn capability(&self) -> &Capability {
        &self.cap
    }

    fn offers(&mut self, want: WantMode) -> io::Result<Vec<FormatOffer>> {
        read_offers(&self.dev, self.t, want)
    }

    fn start(&mut self, mode: &Mode, buffers: u32) -> io::Result<Started> {
        self.stop();
        let fmt = self
            .dev
            .set_format(self.t, mode.fourcc, mode.width, mode.height, 0)?;
        let interval = match mode.interval {
            Some(iv) => match self.dev.set_frame_interval(self.t, iv) {
                Ok(got) => got,
                Err(e) if is_gone(&e) => return Err(e),
                Err(e) => {
                    tracing::debug!("video: cannot set frame interval: {e}");
                    None
                }
            },
            None => None,
        };
        let mut q = MmapQueue::new(self.dev.clone(), self.t, buffers)?;
        q.start()?;
        self.queue = Some(q);
        self.fmt = Some(fmt);
        Ok(Started { fmt, interval })
    }

    fn stop(&mut self) {
        self.queue = None; // Drop: STREAMOFF, munmap, REQBUFS 0
        self.fmt = None;
    }

    fn wait_frame(
        &mut self,
        mut timeout: Duration,
        out: &mut Vec<u8>,
        wake: Option<RawFd>,
    ) -> io::Result<UvcWait> {
        let (Some(q), Some(fmt)) = (self.queue.as_mut(), self.fmt) else {
            return Err(io::Error::other("not streaming"));
        };
        if let Some(wake) = wake {
            if !wait_either(self.dev.as_raw_fd(), wake, timeout)? {
                return Ok(UvcWait::Timeout);
            }
            timeout = Duration::ZERO;
        }
        let broken = Cell::new(0u64);
        let (d, _skipped) = if fmt.fourcc == FourCc::MJPEG {
            q.dequeue_latest(timeout, &|_, data| {
                let ok = jpeg::is_complete(data);
                if !ok {
                    broken.set(broken.get() + 1);
                }
                ok
            })?
        } else {
            let row = fmt.width as usize * 2;
            let stride = (fmt.bytesperline as usize).max(row);
            let need = stride * (fmt.height as usize).saturating_sub(1) + row;
            q.dequeue_latest(timeout, &|b, _| {
                let ok = b.bytesused as usize >= need;
                if !ok {
                    broken.set(broken.get() + 1);
                }
                ok
            })?
        };
        self.broken += broken.get();
        match d {
            Dequeued::Buffer(b) => {
                let age = monotonic_us().saturating_sub(b.timestamp_us);
                let captured_us = if b.timestamp_us > 0 && age < 1_000_000 {
                    now_us().saturating_sub(age)
                } else {
                    now_us()
                };
                let data = &q.data(b.index)[..b.bytesused as usize];
                let r = if fmt.fourcc == FourCc::MJPEG {
                    out.clear();
                    out.extend_from_slice(data);
                    Ok(())
                } else {
                    let row = fmt.width as usize * 2;
                    let stride = (fmt.bytesperline as usize).max(row);
                    copy_packed(data, stride, row, fmt.height as usize, out)
                };
                q.requeue(b)?;
                r?;
                Ok(UvcWait::Frame { captured_us })
            }
            _ => Ok(UvcWait::Timeout),
        }
    }

    fn broken_frames(&self) -> u64 {
        self.broken
    }

    fn quality_backend(&self) -> Option<Arc<dyn quality::Backend>> {
        quality::detect(&self.dev)
    }
}

// ------------------------------------------------------------- state machine

#[derive(Debug, Clone)]
pub struct UvcConfig {
    /// A device node, or "auto".
    pub device: PathBuf,
    pub buffers: u32,
    /// Requested picture size and rate (also the placeholder size before the
    /// first capture).
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub timing: Timing,
    /// MJPEG decode threads: 1 decodes on the capture thread; more run a
    /// [`DecodePool`] of that size.
    pub decode_threads: usize,
    /// `video.jpeg_decoder`: with the hardware decoder the JPEGs go to a
    /// pool whose worker 0 owns it (even with one decode thread).
    pub jpeg_decoder: DecoderChoice,
    /// `video.jpeg_decoder_device`.
    pub jpeg_decoder_device: PathBuf,
    /// Live changes of `jpeg_decoder` (the web API); `None` keeps the configured choice.
    pub decoder_switch: Option<std::sync::Arc<hw_jpeg::DecoderSwitch>>,
}

/// Decides on the hardware decoder ([`hw_jpeg::select`]; a fake in tests).
pub type HwSelector = Box<dyn FnMut(DecoderChoice, &Path) -> Result<HwSetup, String> + Send>;

/// `video.decode_threads = 0`: one thread fewer than the CPU has cores, at
/// most 3 (2 on a 3-core CPU, the capture thread in a 1-core one).
pub fn auto_decode_threads() -> usize {
    let cores = std::thread::available_parallelism().map_or(1, |n| n.get());
    cores.saturating_sub(1).clamp(1, 3)
}

/// Counters, for logs and for tests.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct UvcStats {
    pub frames: u64,
    /// Frames dropped as broken: cut short, or rejected by the decoder.
    pub dropped: u64,
    /// Opens after the first, i.e. recoveries from unplug or errors.
    pub reopens: u64,
    /// JPEGs decoded (on this thread or in the pool).
    pub decoded: u64,
    /// Of these, decoded by the hardware decoder.
    pub decoded_hw: u64,
    /// JPEGs passed to MJPEG viewers without decoding (no H.264 viewer).
    pub passed_undecoded: u64,
}

enum State {
    Closed {
        retry_at: Instant,
    },
    Streaming {
        dev: Box<dyn UvcDevice>,
        mjpeg: bool,
        last_frame: Instant,
    },
}

/// Per-window timing sums for the periodic log line.
#[derive(Default)]
struct Window {
    frames: u32,
    /// Frames actually decoded (the timing sums are over these).
    decoded: u32,
    /// Of these, on the hardware decoder.
    decoded_hw: u32,
    /// Frames identical to the last decoded JPEG, passed on without decoding.
    repeated: u32,
    /// Decoded or waiting frames skipped for a newer one (decode pool).
    skipped: u32,
    /// Frames only passed to MJPEG viewers, not decoded.
    passed: u32,
    decode_us: u64,
    convert_us: u64,
    dropped: u64,
}

const LOG_EVERY: Duration = Duration::from_secs(10);

pub struct UvcSource {
    cfg: UvcConfig,
    opener: Box<dyn UvcOpener>,
    state: State,
    signal: Option<Signal>,
    reason: String,
    /// After a stall: the `Ok` to report once a frame arrives again.
    ok_on_frame: Option<String>,
    events: VecDeque<SourceEvent>,
    placeholder: Option<(u32, u32, &'static str, Bytes)>,
    placeholder_at: Instant,
    last_size: Option<(u32, u32)>,
    /// JPEG (or packed YUYV) bytes of the frame being handled; reused.
    raw: Vec<u8>,
    decoder: MjpegDecoder,
    /// Created at the first MJPEG frame when `decode_threads` > 1.
    pool: Option<DecodePool>,
    pool_failed: bool,
    /// Generation of the decoder switch last applied.
    switch_gen: u64,
    /// The decoder (hardware or software, pool or not) has been chosen.
    decoder_chosen: bool,
    hw_selector: HwSelector,
    /// The last JPEG decoded and passed on, with its picture.
    last_jpeg: Vec<u8>,
    last_picture: Option<(u32, u32, Bytes)>,
    stats: UvcStats,
    broken_seen: u64,
    opened_before: bool,
    window: Window,
    window_start: Instant,
    tap: Option<Arc<JpegTap>>,
    /// Capture mode choice, shared with the web API.
    ctl: Arc<CaptureControl>,
    /// JPEG quality choice, shared with the web API.
    quality: Arc<QualityControl>,
    /// The placeholder as JPEG, for the tap: (text, width, height, bytes).
    placeholder_jpeg: Option<(&'static str, u32, u32, Vec<u8>)>,
}

impl UvcSource {
    /// The real device at `cfg.device`. Never fails: a missing device is a state.
    pub fn new(cfg: UvcConfig) -> Self {
        let tracker = detect::Tracker::default();
        let lister = real_lister(
            cfg.device.clone(),
            WantMode {
                width: cfg.width,
                height: cfg.height,
                fps: cfg.fps,
            },
            tracker.clone(),
        );
        let prober = real_prober(cfg.device.clone(), tracker.clone());
        let mut s = Self::build(cfg, Box::new(RealUvcOpener(tracker)), Some(lister));
        s.quality = Arc::new(QualityControl::new(Some(prober)));
        s
    }

    pub fn with_opener(cfg: UvcConfig, opener: Box<dyn UvcOpener>) -> Self {
        Self::build(cfg, opener, None)
    }

    /// The capture mode control (tests).
    pub fn control(&self) -> Arc<CaptureControl> {
        self.ctl.clone()
    }

    pub fn quality(&self) -> Arc<QualityControl> {
        self.quality.clone()
    }

    fn build(cfg: UvcConfig, opener: Box<dyn UvcOpener>, lister: Option<Lister>) -> Self {
        let now = Instant::now();
        let ctl = Arc::new(CaptureControl::new(
            CaptureMode {
                width: cfg.width,
                height: cfg.height,
                fps: cfg.fps,
            },
            lister,
        ));
        Self {
            ctl,
            quality: Arc::new(QualityControl::new(None)),
            cfg,
            opener,
            state: State::Closed { retry_at: now },
            signal: None,
            reason: String::new(),
            ok_on_frame: None,
            events: VecDeque::new(),
            placeholder: None,
            placeholder_at: now,
            last_size: None,
            raw: Vec::new(),
            decoder: MjpegDecoder::new(),
            pool: None,
            pool_failed: false,
            switch_gen: 0,
            decoder_chosen: false,
            hw_selector: Box::new(hw_jpeg::select),
            last_jpeg: Vec::new(),
            last_picture: None,
            stats: UvcStats::default(),
            broken_seen: 0,
            opened_before: false,
            window: Window::default(),
            window_start: now,
            tap: None,
            placeholder_jpeg: None,
        }
    }

    /// Replace how the hardware decoder is chosen (tests).
    pub fn set_hw_selector(&mut self, s: HwSelector) {
        self.hw_selector = s;
    }

    /// Decoded frames are wanted: no tap, or an H.264 viewer exists.
    fn want_raw(&self) -> bool {
        self.tap.as_ref().is_none_or(|t| t.want_raw())
    }

    pub fn stats(&self) -> UvcStats {
        self.stats
    }

    pub fn signal(&self) -> Option<Signal> {
        self.signal
    }

    fn path(&self) -> String {
        self.cfg.device.display().to_string()
    }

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
        self.ok_on_frame = None;
        self.ctl.set_current(None);
        self.quality.closed();
        self.state = State::Closed {
            retry_at: now + self.cfg.timing.retry,
        };
    }

    /// The mode to open: what the UI asked for last (the config's at start).
    fn want(&self) -> WantMode {
        let m = self.ctl.wanted();
        WantMode {
            width: m.width,
            height: m.height,
            fps: m.fps,
        }
    }

    /// Choose a mode on an opened device and start streaming. With `strict`
    /// (a mode the user picked) only exactly that MJPEG mode will do.
    fn begin(
        &mut self,
        dev: &mut Box<dyn UvcDevice>,
        want: WantMode,
        strict: bool,
    ) -> Result<Started, BeginErr> {
        let bad = |e: io::Error, what: &str| {
            if is_gone(&e) {
                BeginErr {
                    signal: Signal::NoDevice,
                    msg: format!("device lost ({e})"),
                }
            } else {
                BeginErr {
                    signal: Signal::Unstable,
                    msg: format!("{what}: {e}"),
                }
            }
        };
        let offers = dev.offers(want).map_err(|e| bad(e, "reading formats"))?;
        self.ctl.set_modes(mjpeg_modes(&offers));
        let Some(sel) = select(&offers, want) else {
            return Err(BeginErr {
                signal: Signal::Unstable,
                msg: "device offers neither MJPEG nor YUYV".into(),
            });
        };
        if strict && !(sel.exact_size && sel.reaches_fps && sel.chosen.fourcc == FourCc::MJPEG) {
            return Err(BeginErr {
                signal: Signal::Unstable,
                msg: format!(
                    "the device does not offer MJPEG {}x{} at {} fps",
                    want.width, want.height, want.fps
                ),
            });
        }
        let alts: Vec<String> = sel.alternatives.iter().map(|m| m.to_string()).collect();
        tracing::info!(
            "video: {}: chose {} ({}{}); alternatives: {}",
            self.path(),
            sel.chosen,
            if sel.exact_size {
                "requested size"
            } else {
                "requested size not offered"
            },
            if sel.reaches_fps {
                ""
            } else {
                ", below the requested rate"
            },
            if alts.is_empty() {
                "none".to_string()
            } else {
                alts.join(", ")
            }
        );
        let started = dev
            .start(&sel.chosen, self.cfg.buffers)
            .map_err(|e| bad(e, "starting capture"))?;
        let mjpeg = started.fmt.fourcc == FourCc::MJPEG;
        if !mjpeg && started.fmt.fourcc != FourCc::YUYV {
            dev.stop();
            return Err(BeginErr {
                signal: Signal::Unstable,
                msg: format!(
                    "device gives {}, this source needs MJPEG or YUYV",
                    started.fmt.fourcc
                ),
            });
        }
        if !mjpeg
            && PixelFormat::Yuyv
                .frame_len(started.fmt.width, started.fmt.height)
                .is_none()
        {
            dev.stop();
            return Err(BeginErr {
                signal: Signal::Unstable,
                msg: format!(
                    "driver chose unusable size {}x{}",
                    started.fmt.width, started.fmt.height
                ),
            });
        }
        if strict
            && (!mjpeg || (started.fmt.width, started.fmt.height) != (want.width, want.height))
        {
            dev.stop();
            return Err(BeginErr {
                signal: Signal::Unstable,
                msg: format!(
                    "the driver gave {} {}x{} instead of {}x{}",
                    started.fmt.fourcc,
                    started.fmt.width,
                    started.fmt.height,
                    want.width,
                    want.height
                ),
            });
        }
        Ok(started)
    }

    /// Bookkeeping after a successful start (first open or a mode change).
    fn started(&mut self, dev: &dyn UvcDevice, started: &Started, want_fps: u32) {
        let mjpeg = started.fmt.fourcc == FourCc::MJPEG;
        if let Some(t) = &self.tap {
            t.set_availability(if mjpeg {
                Availability::Yes
            } else {
                Availability::No(format!(
                    "the capture device gives {}, not MJPEG",
                    started.fmt.fourcc
                ))
            });
        }
        self.last_size = Some((started.fmt.width & !1, started.fmt.height & !1));
        // A picture of another size must not be repeated.
        self.last_jpeg.clear();
        self.last_picture = None;
        self.broken_seen = dev.broken_frames();
        let fps = started
            .interval
            .map_or(want_fps, |i| i.fps().round() as u32);
        self.ctl.set_current(Some(CaptureMode {
            width: started.fmt.width,
            height: started.fmt.height,
            fps,
        }));
        // Again after every start: a re-plugged device has its own quality back. Only MJPEG
        // pictures have one.
        self.quality
            .started(dev.quality_backend().filter(|_| mjpeg));
        let rate = started
            .interval
            .map(|i| format!(" @{:.0} fps", i.fps()))
            .unwrap_or_default();
        let reason = format!(
            "capturing {}x{} {}{rate} ({} on {})",
            started.fmt.width,
            started.fmt.height,
            started.fmt.fourcc,
            dev.capability().driver,
            dev.capability().card
        );
        if self.signal == Some(Signal::Lost) {
            // It stalled before: only a frame shows it works again.
            self.ok_on_frame = Some(reason);
        } else {
            self.ok_on_frame = None;
            self.set_signal(Signal::Ok, reason);
        }
    }

    fn fail_open(&mut self, e: BeginErr, dev: &mut Box<dyn UvcDevice>, now: Instant) {
        self.set_signal(e.signal, e.msg);
        dev.stop();
        self.close(now);
    }

    /// Open, negotiate a mode, start streaming.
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
        let want = self.want();
        let mut want_fps = want.fps;
        let started = match self.begin(&mut dev, want, false) {
            Ok(s) => s,
            Err(first) => {
                // A mode chosen in the UI that does not start: go back to the
                // last one that did.
                let back = self
                    .ctl
                    .last_good()
                    .filter(|g| (g.width, g.height, g.fps) != (want.width, want.height, want.fps));
                let Some(good) = back else {
                    return self.fail_open(first, &mut dev, now);
                };
                dev.stop();
                tracing::warn!(
                    "video: {}: capture mode {}x{}@{} failed ({}); going back to {good}",
                    self.path(),
                    want.width,
                    want.height,
                    want.fps,
                    first.msg
                );
                let gw = WantMode {
                    width: good.width,
                    height: good.height,
                    fps: good.fps,
                };
                match self.begin(&mut dev, gw, false) {
                    Ok(s) => {
                        want_fps = good.fps;
                        self.ctl.fell_back(
                            good,
                            format!("{}x{}@{}: {}", want.width, want.height, want.fps, first.msg),
                        );
                        s
                    }
                    Err(_) => return self.fail_open(first, &mut dev, now),
                }
            }
        };
        if self.opened_before {
            self.stats.reopens += 1;
        }
        self.opened_before = true;
        self.started(&*dev, &started, want_fps);
        self.state = State::Streaming {
            dev,
            mjpeg: started.fmt.fourcc == FourCc::MJPEG,
            last_frame: now,
        };
    }

    /// A request that came while the device was closed: it was used by the
    /// open that just ran (or it was not possible to open).
    fn answer_open(&mut self, n: u64, to: CaptureMode) {
        let o = match (&self.state, self.ctl.current()) {
            (State::Streaming { .. }, Some(c)) if c == to => Outcome::Applied(c),
            (State::Streaming { .. }, c) => Outcome::Failed {
                error: self
                    .ctl
                    .last_error()
                    .unwrap_or_else(|| "the mode did not start".into()),
                restored: c,
            },
            _ => Outcome::Deferred,
        };
        self.ctl.answer(n, o);
    }

    /// Change the capture mode on the running device. `false`: the device
    /// is no longer usable (the caller closes it and reopens).
    fn switch_mode(&mut self, dev: &mut Box<dyn UvcDevice>, n: u64, to: CaptureMode) -> bool {
        let prev = self.ctl.current().or(self.ctl.last_good());
        if self.ctl.current() == Some(to) {
            self.ctl.answer(n, Outcome::Applied(to));
            return true;
        }
        let wm = |m: CaptureMode| WantMode {
            width: m.width,
            height: m.height,
            fps: m.fps,
        };
        tracing::info!(
            "video: {}: switching capture to {}x{}@{}",
            self.path(),
            to.width,
            to.height,
            to.fps
        );
        dev.stop();
        match self.begin(dev, wm(to), true) {
            Ok(st) => {
                self.started(&**dev, &st, to.fps);
                let now = self.ctl.current().unwrap_or(to);
                self.ctl.answer(n, Outcome::Applied(now));
                true
            }
            Err(e) => {
                tracing::warn!(
                    "video: {}: capture mode {}x{}@{} failed: {}",
                    self.path(),
                    to.width,
                    to.height,
                    to.fps,
                    e.msg
                );
                dev.stop();
                let back = prev.map(|p| self.begin(dev, wm(p), false));
                match (prev, back) {
                    (Some(p), Some(Ok(st))) => {
                        self.started(&**dev, &st, p.fps);
                        tracing::info!(
                            "video: {}: back to {}x{}@{}",
                            self.path(),
                            p.width,
                            p.height,
                            p.fps
                        );
                        self.ctl.answer(
                            n,
                            Outcome::Failed {
                                error: e.msg,
                                restored: Some(p),
                            },
                        );
                        true
                    }
                    _ => {
                        self.ctl.set_current(None);
                        self.ctl.answer(
                            n,
                            Outcome::Failed {
                                error: e.msg,
                                restored: None,
                            },
                        );
                        false
                    }
                }
            }
        }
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
        let fresh = matches!(&self.placeholder, Some((pw, ph, pt, _)) if *pw == w && *ph == h && *pt == text);
        if !fresh {
            let data = render_message(w, h, text).expect("even, non-zero size");
            self.placeholder = Some((w, h, text, Bytes::from(data)));
        }
        let data = self.placeholder.as_ref().expect("set above").3.clone();
        if let Some(tap) = self.tap.as_ref().filter(|t| t.has_viewers()) {
            let fresh = matches!(&self.placeholder_jpeg, Some((t, pw, ph, _)) if *pw == w && *ph == h && *t == text);
            if !fresh {
                self.placeholder_jpeg = JpegEncoder::new(80)
                    .encode_i420(&data, w, h)
                    .map(|j| (text, w, h, j));
            }
            if let Some((_, _, _, j)) = &self.placeholder_jpeg {
                tap.publish(j, now_us());
            }
        }
        RawFrame {
            format: PixelFormat::I420,
            width: w,
            height: h,
            captured_us: now_us(),
            data,
        }
    }

    /// Turn the bytes in `self.raw` into a frame. `None`: dropped as broken.
    fn make_frame(
        &mut self,
        mjpeg: bool,
        dims: Option<(u32, u32)>,
        captured_us: u64,
    ) -> Option<RawFrame> {
        if !mjpeg {
            let (width, height) = dims?;
            let data = Bytes::copy_from_slice(&self.raw);
            return Some(RawFrame {
                format: PixelFormat::Yuyv,
                width,
                height,
                captured_us,
                data,
            });
        }
        if let Some(f) = self.repeat_frame(captured_us) {
            return Some(f);
        }
        if let Some(pool) = self.pool.as_mut() {
            if pool.submit(&self.raw, captured_us) {
                self.window.skipped += 1;
            }
            return None;
        }
        let mut out = Vec::new();
        let r = self.decoder.decode_i420(&self.raw, &mut out);
        let jpeg = std::mem::take(&mut self.raw);
        let (f, jpeg) = self.decoded(captured_us, jpeg, r.map(|d| (d, out)), false);
        self.raw = jpeg;
        f
    }

    /// The decoder choice was changed through the switch: drop the pool (its workers and the
    /// hardware decoder are released) and choose again at the next frame to decode.
    fn apply_decoder_switch(&mut self) {
        let Some(sw) = &self.cfg.decoder_switch else {
            return;
        };
        let (choice, gen) = sw.get();
        if gen == self.switch_gen {
            return;
        }
        self.switch_gen = gen;
        tracing::info!(
            "video: {}: MJPEG decoder choice is now \"{}\"",
            self.path(),
            choice.name()
        );
        self.cfg.jpeg_decoder = choice;
        self.pool = None;
        self.pool_failed = false;
        self.decoder_chosen = false;
    }

    /// Choose the decoder at the first MJPEG frame to decode: the hardware
    /// decoder if `video.jpeg_decoder` allows and it looks usable, else
    /// software; start the decode pool if either needs it.
    fn ensure_pool(&mut self) {
        if self.decoder_chosen {
            return;
        }
        self.decoder_chosen = true;
        let choice = self.cfg.jpeg_decoder;
        let hw = match choice {
            DecoderChoice::Software => Err("video.jpeg_decoder = \"software\"".to_string()),
            _ => (self.hw_selector)(choice, &self.cfg.jpeg_decoder_device),
        };
        let (hw, why) = match hw {
            Ok(h) => (Some(h), None),
            Err(why) => {
                if choice == DecoderChoice::Hardware {
                    tracing::warn!(
                        "video: {}: hardware MJPEG decoder not used: {why}; decoding in software",
                        self.path()
                    );
                } else if choice == DecoderChoice::Auto {
                    tracing::info!(
                        "video: {}: hardware MJPEG decoder not used: {why}",
                        self.path()
                    );
                }
                (None, Some(why))
            }
        };
        let threads = self.cfg.decode_threads.max(1);
        if hw.is_none() && threads <= 1 {
            tracing::info!(
                "video: {}: decoding MJPEG in software on the capture thread",
                self.path()
            );
            hw_jpeg::set_decoder("software, on the capture thread".into(), why);
            return;
        }
        let label = hw.as_ref().map(|h| h.label.clone());
        match DecodePool::with_hardware(threads, hw) {
            Ok(p) => {
                match &label {
                    Some(l) => {
                        tracing::info!(
                            "video: {}: decoding MJPEG on the hardware decoder {l} \
                             (video.jpeg_decoder = \"{}\"); {} software thread(s) take over if it fails",
                            self.path(),
                            if choice == DecoderChoice::Auto { "auto" } else { "hardware" },
                            p.threads()
                        );
                        hw_jpeg::set_decoder(format!("hardware ({l})"), None);
                    }
                    None => {
                        tracing::info!(
                            "video: {}: decoding MJPEG in software on {} threads",
                            self.path(),
                            p.threads()
                        );
                        hw_jpeg::set_decoder(format!("software, {} threads", p.threads()), why);
                    }
                }
                self.pool = Some(p);
            }
            Err(e) => {
                self.pool_failed = true;
                tracing::warn!(
                    "video: {}: no decode threads ({e}); decoding in software on the capture thread",
                    self.path()
                );
                hw_jpeg::set_decoder(
                    "software, on the capture thread".into(),
                    Some(e.to_string()),
                );
            }
        }
    }

    /// The JPEG in `self.raw` is the same as the last one decoded (and
    /// nothing newer is being decoded): reuse its picture.
    fn repeat_frame(&mut self, captured_us: u64) -> Option<RawFrame> {
        let (w, h, data) = self.last_picture.as_ref()?;
        if self.raw != self.last_jpeg || self.pool.as_ref().is_some_and(|p| p.in_flight() > 0) {
            return None;
        }
        self.window.repeated += 1;
        Some(RawFrame {
            format: PixelFormat::I420,
            width: *w,
            height: *h,
            captured_us,
            data: data.clone(),
        })
    }

    /// A finished decode from the pool.
    fn pool_frame(&mut self, d: Done) -> Option<RawFrame> {
        let (f, jpeg) = self.decoded(d.captured_us, d.jpeg, d.result, d.hw);
        if let Some(p) = &self.pool {
            p.recycle(jpeg);
        }
        f
    }

    /// Account for one decode of `jpeg`; on success remember it for
    /// [`Self::repeat_frame`]. Returns the frame and a spare JPEG buffer.
    fn decoded(
        &mut self,
        captured_us: u64,
        jpeg: Vec<u8>,
        r: Result<(jpeg::Decoded, Vec<u8>), jpeg::JpegError>,
        hw: bool,
    ) -> (Option<RawFrame>, Vec<u8>) {
        match r {
            Ok((d, out)) => {
                self.window.decoded += 1;
                self.stats.decoded += 1;
                hw_jpeg::note_decoded();
                if hw {
                    self.window.decoded_hw += 1;
                    self.stats.decoded_hw += 1;
                }
                self.window.decode_us += u64::from(d.decode_us);
                self.window.convert_us += u64::from(d.convert_us);
                tracing::trace!(
                    "video: {}: decode {:.2} ms, convert {:.2} ms",
                    self.path(),
                    f64::from(d.decode_us) / 1000.0,
                    f64::from(d.convert_us) / 1000.0
                );
                self.last_size = Some((d.width, d.height));
                let data = Bytes::from(out);
                self.last_picture = Some((d.width, d.height, data.clone()));
                let spare = std::mem::replace(&mut self.last_jpeg, jpeg);
                let f = RawFrame {
                    format: PixelFormat::I420,
                    width: d.width,
                    height: d.height,
                    captured_us,
                    data,
                };
                (Some(f), spare)
            }
            Err(e) => {
                self.stats.dropped += 1;
                self.window.dropped += 1;
                if self.stats.dropped == 1 || self.stats.dropped.is_multiple_of(100) {
                    tracing::warn!(
                        "video: {}: dropped broken frame ({e}); {} dropped so far",
                        self.path(),
                        self.stats.dropped
                    );
                }
                (None, jpeg)
            }
        }
    }

    fn log_window(&mut self, now: Instant) {
        if now - self.window_start < LOG_EVERY {
            return;
        }
        let w = std::mem::take(&mut self.window);
        self.window_start = now;
        if w.frames == 0 && w.dropped == 0 {
            return;
        }
        let n = f64::from(w.decoded.max(1));
        let decode_ms = w.decode_us as f64 / n / 1000.0;
        hw_jpeg::set_decode_ms((w.decoded > 0).then_some(decode_ms as f32));
        let threads = self.pool.as_ref().map_or(1, |p| p.threads());
        let decoded = if w.decoded_hw > 0 || self.pool.as_ref().is_some_and(|p| p.hardware_active())
        {
            format!(
                "{} decoded on the hardware decoder, {} in software",
                w.decoded_hw,
                w.decoded - w.decoded_hw
            )
        } else {
            format!("{} decoded in software on {threads} thread(s)", w.decoded)
        };
        // Info, not debug: with the "webrtc: delay" line it is the stage
        // budget of a device run.
        tracing::info!(
            "video: {}: {} frames in {:.0}s, decode {:.2} ms, convert {:.2} ms per decoded frame \
             ({decoded}, {} repeated without decoding, {} skipped for a newer one, \
             {} only passed through to MJPEG viewers), {} dropped ({} in total)",
            self.path(),
            w.frames,
            LOG_EVERY.as_secs_f64(),
            decode_ms,
            w.convert_us as f64 / n / 1000.0,
            w.repeated,
            w.skipped,
            w.passed,
            w.dropped,
            self.stats.dropped
        );
    }

    /// The newest frame the decode pool has finished, if any.
    fn take_decoded(&mut self) -> Option<RawFrame> {
        let pool = self.pool.as_mut()?;
        let (d, info) = pool.take();
        self.window.skipped += info.stale;
        self.pool_frame(d?)
    }

    fn step(&mut self) -> anyhow::Result<SourceEvent> {
        let now = Instant::now();
        let t = self.cfg.timing;
        let pending = self.ctl.poll();
        let state = std::mem::replace(&mut self.state, State::Closed { retry_at: now });
        match state {
            State::Closed { retry_at } if now >= retry_at => {
                self.try_open(now);
                if let Some((n, to)) = pending {
                    self.answer_open(n, to);
                }
            }
            State::Streaming {
                mut dev,
                mjpeg,
                last_frame,
            } => {
                if let Some((n, to)) = pending {
                    if !self.switch_mode(&mut dev, n, to) {
                        dev.stop();
                        self.close(now);
                        self.set_signal(Signal::Unstable, "capture mode change failed".into());
                        return Ok(self.events.pop_front().unwrap_or(SourceEvent::Idle));
                    }
                }
                let want_raw = self.want_raw();
                if mjpeg && want_raw {
                    self.apply_decoder_switch();
                    self.ensure_pool();
                }
                let wake = self.pool.as_ref().map(|p| p.wake_fd());
                let mut raw = std::mem::take(&mut self.raw);
                let r = dev.wait_frame(t.step, &mut raw, wake);
                self.raw = raw;
                let now = Instant::now();
                // Broken frames the device layer dropped.
                let b = dev.broken_frames();
                let new = b.saturating_sub(self.broken_seen);
                self.broken_seen = b;
                self.stats.dropped += new;
                self.window.dropped += new;
                let mut ev = SourceEvent::Idle;
                match r {
                    Ok(UvcWait::Frame { captured_us }) => {
                        if let Some(reason) = self.ok_on_frame.take() {
                            self.set_signal(Signal::Ok, reason);
                        }
                        let dims = self.last_size;
                        // YUYV size comes from the negotiated format.
                        let dims = if mjpeg { None } else { dims };
                        if mjpeg {
                            if let Some(tap) = &self.tap {
                                tap.publish(&self.raw, captured_us);
                            }
                        }
                        let f = if mjpeg && !want_raw {
                            // Only MJPEG viewers: no decode.
                            self.stats.passed_undecoded += 1;
                            self.window.passed += 1;
                            self.window.frames += 1;
                            None
                        } else {
                            self.make_frame(mjpeg, dims, captured_us)
                        };
                        // A dropped frame still proves the device is alive.
                        self.state = State::Streaming {
                            dev,
                            mjpeg,
                            last_frame: now,
                        };
                        if let Some(f) = f {
                            self.stats.frames += 1;
                            self.window.frames += 1;
                            ev = SourceEvent::Frame(f);
                        }
                    }
                    Ok(UvcWait::Timeout) if now - last_frame >= t.frame_timeout => {
                        // Streaming but silent: hung, or gone without saying so.
                        self.set_signal(
                            Signal::Lost,
                            format!(
                                "no frames for {:.1} s, reopening",
                                (now - last_frame).as_secs_f64()
                            ),
                        );
                        dev.stop();
                        self.close(now);
                    }
                    Ok(UvcWait::Timeout) => {
                        self.state = State::Streaming {
                            dev,
                            mjpeg,
                            last_frame,
                        };
                    }
                    Err(e) => {
                        dev.stop();
                        if is_gone(&e) {
                            self.set_signal(Signal::NoDevice, format!("device lost ({e})"));
                        } else {
                            self.set_signal(
                                Signal::Lost,
                                format!("capture error ({e}), reopening"),
                            );
                        }
                        self.close(now);
                    }
                }
                if matches!(ev, SourceEvent::Idle) {
                    if let Some(f) = self.take_decoded() {
                        self.stats.frames += 1;
                        self.window.frames += 1;
                        ev = SourceEvent::Frame(f);
                    }
                }
                self.log_window(now);
                return Ok(self.events.pop_front().unwrap_or(ev));
            }
            other => {
                self.state = other;
                if let Some((n, _)) = pending {
                    // No device now: the mode is used when it returns.
                    self.ctl.answer(n, Outcome::Deferred);
                }
            }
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
            State::Streaming { .. } => now,
        };
        let wait = next
            .min(self.placeholder_at)
            .saturating_duration_since(now)
            .min(t.step);
        std::thread::sleep(wait);
        Ok(self.events.pop_front().unwrap_or(SourceEvent::Idle))
    }
}

impl VideoSource for UvcSource {
    fn capture_control(&self) -> Option<Arc<CaptureControl>> {
        Some(self.ctl.clone())
    }

    fn quality_control(&self) -> Option<Arc<QualityControl>> {
        Some(self.quality.clone())
    }

    fn attach_jpeg_tap(&mut self, tap: Arc<JpegTap>) -> bool {
        self.tap = Some(tap);
        true
    }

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
        Signal::NoDevice => "NO VIDEO DEVICE",
        Signal::Lost => "NO FRAMES",
        // Present but unusable (no MJPEG/YUYV, cannot start).
        _ => "NO USABLE FORMAT",
    }
}

// ---------------------------------------------------------- video-formats

/// One line per format, size and rate a node offers, for `unkvm video-formats`.
pub fn list_formats(path: &Path) -> io::Result<Vec<String>> {
    let dev = Device::open(path)?;
    let cap = dev.query_cap()?;
    let mut out = vec![format!(
        "{}: {} ({}), {}",
        path.display(),
        cap.card,
        cap.driver,
        match cap.kind() {
            DeviceKind::CsiBridge => "csi bridge",
            DeviceKind::Uvc => "usb capture",
            DeviceKind::MemToMem => "codec/isp (not a capture source)",
            DeviceKind::OtherCapture => "other capture",
            DeviceKind::NotCapture => "not a capture node",
        }
    )];
    let Some(t) = cap.capture_buf_type().filter(|_| !cap.is_m2m()) else {
        return Ok(out);
    };
    let fmts: Vec<FormatDesc> = dev.enum_formats(t)?;
    for f in fmts {
        let used = if f.fourcc == FourCc::MJPEG || f.fourcc == FourCc::YUYV {
            "usable"
        } else {
            "not used by unkvm"
        };
        out.push(format!("  {} {:?} ({used})", f.fourcc, f.description));
        for s in dev.enum_frame_sizes(f.fourcc).unwrap_or_default() {
            let sizes = match s {
                FrameSizes::Discrete(v) => vec![(v.width, v.height)],
                FrameSizes::Stepwise { min, max, .. } => {
                    vec![(min.width, min.height), (max.width, max.height)]
                }
            };
            for (w, h) in sizes {
                let rates: Vec<String> = dev
                    .enum_frame_intervals(f.fourcc, w, h)
                    .unwrap_or_default()
                    .iter()
                    .map(|i| match i {
                        FrameIntervals::Discrete(r) => format!("{:.0}", r.fps()),
                        FrameIntervals::Stepwise { min, max, .. } => {
                            format!("{:.0}-{:.0}", max.fps(), min.fps())
                        }
                    })
                    .collect();
                out.push(format!("    {w}x{h}  fps: {}", rates.join(", ")));
            }
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    const F30: Fract = Fract { num: 1, den: 30 };
    const F60: Fract = Fract { num: 1, den: 60 };
    const F15: Fract = Fract { num: 1, den: 15 };
    const F10: Fract = Fract { num: 1, den: 10 };
    const F5: Fract = Fract { num: 1, den: 5 };

    fn offer(fourcc: FourCc, sizes: &[(u32, u32, &[Fract])]) -> FormatOffer {
        FormatOffer {
            fourcc,
            sizes: sizes
                .iter()
                .map(|&(width, height, iv)| SizeOffer {
                    width,
                    height,
                    intervals: iv.to_vec(),
                })
                .collect(),
        }
    }

    const W720: WantMode = WantMode {
        width: 1280,
        height: 720,
        fps: 30,
    };

    // ---- format selection

    #[test]
    fn mjpeg_only() {
        let o = [offer(
            FourCc::MJPEG,
            &[
                (1920, 1080, &[F30]),
                (1280, 720, &[F60, F30]),
                (640, 480, &[F30]),
            ],
        )];
        let s = select(&o, W720).unwrap();
        assert_eq!(s.chosen.fourcc, FourCc::MJPEG);
        assert_eq!((s.chosen.width, s.chosen.height), (1280, 720));
        // The slowest rate that still reaches 30, not the fastest.
        assert_eq!(s.chosen.interval, Some(F30));
        assert!(s.reaches_fps && s.exact_size);
        assert_eq!(s.alternatives.len(), 2);
    }

    #[test]
    fn mjpeg_beats_yuyv_when_both_reach_the_rate() {
        let o = [
            offer(FourCc::YUYV, &[(1280, 720, &[F30])]),
            offer(FourCc::MJPEG, &[(1280, 720, &[F30])]),
        ];
        assert_eq!(select(&o, W720).unwrap().chosen.fourcc, FourCc::MJPEG);
    }

    #[test]
    fn mjpeg_with_slow_yuyv_picks_mjpeg() {
        // The usual dongle on USB 2: YUYV 720p only reaches 10 fps.
        let o = [
            offer(FourCc::YUYV, &[(1280, 720, &[F10, F5])]),
            offer(FourCc::MJPEG, &[(1280, 720, &[F30])]),
        ];
        let s = select(&o, W720).unwrap();
        assert_eq!(s.chosen.fourcc, FourCc::MJPEG);
        assert!(s.reaches_fps);
        assert_eq!(s.alternatives[0].fourcc, FourCc::YUYV);
    }

    #[test]
    fn yuyv_wins_only_when_it_reaches_the_rate_and_mjpeg_does_not() {
        let o = [
            offer(FourCc::MJPEG, &[(1280, 720, &[F15])]),
            offer(FourCc::YUYV, &[(1280, 720, &[F30])]),
        ];
        let s = select(&o, W720).unwrap();
        assert_eq!(s.chosen.fourcc, FourCc::YUYV);
        assert!(s.reaches_fps);
    }

    #[test]
    fn yuyv_only() {
        let o = [offer(
            FourCc::YUYV,
            &[(640, 480, &[F30]), (1280, 720, &[F10])],
        )];
        let s = select(&o, W720).unwrap();
        assert_eq!(s.chosen.fourcc, FourCc::YUYV);
        // Right size, even though too slow: reported as below the rate.
        assert_eq!((s.chosen.width, s.chosen.height), (1280, 720));
        assert!(!s.reaches_fps && s.exact_size);
        assert_eq!(s.chosen.interval, Some(F10));
    }

    #[test]
    fn neither_reaches_the_rate_takes_the_faster_mode() {
        let o = [
            offer(FourCc::MJPEG, &[(1280, 720, &[F10])]),
            offer(FourCc::YUYV, &[(1280, 720, &[F5])]),
        ];
        let s = select(&o, W720).unwrap();
        assert_eq!(s.chosen.fourcc, FourCc::MJPEG);
        assert!(!s.reaches_fps);
    }

    #[test]
    fn size_not_offered_takes_the_nearest() {
        let o = [offer(
            FourCc::MJPEG,
            &[
                (1920, 1080, &[F30]),
                (1024, 768, &[F30]),
                (640, 480, &[F30]),
            ],
        )];
        let s = select(&o, W720).unwrap();
        assert_eq!((s.chosen.width, s.chosen.height), (1024, 768));
        assert!(!s.exact_size);
    }

    #[test]
    fn unusable_formats_give_nothing() {
        let o = [offer(
            FourCc(u32::from_le_bytes(*b"H264")),
            &[(1280, 720, &[F30])],
        )];
        assert!(select(&o, W720).is_none());
        assert!(select(&[], W720).is_none());
    }

    #[test]
    fn no_interval_info_is_taken_as_good_enough() {
        let o = [offer(FourCc::MJPEG, &[(1280, 720, &[])])];
        let s = select(&o, W720).unwrap();
        assert_eq!(s.chosen.interval, None);
        assert!(s.reaches_fps);
    }

    // ---- the state machine against a fake dongle

    enum Step {
        Frame(Vec<u8>),
        /// The device layer threw this many broken frames away.
        Broken(u64),
        Gone,
    }

    struct World {
        present: bool,
        offers: Vec<FormatOffer>,
        fmt: PixFormat,
        script: VecDeque<Step>,
        broken: u64,
        opens: u32,
        started: Vec<Mode>,
        /// `start` fails (the driver is busy) for these sizes.
        fail_start: Vec<(u32, u32)>,
        /// The driver gives the size that was asked for (else always `fmt`).
        follow: bool,
    }

    type Shared = Arc<Mutex<World>>;

    struct FakeOpener(Shared);
    struct FakeDev(Shared, Capability);

    fn errno(n: i32) -> io::Error {
        io::Error::from_raw_os_error(n)
    }

    impl UvcOpener for FakeOpener {
        fn open(&mut self, _: &Path) -> io::Result<Box<dyn UvcDevice>> {
            let mut w = self.0.lock().unwrap();
            if !w.present {
                return Err(errno(libc::ENOENT));
            }
            w.opens += 1;
            Ok(Box::new(FakeDev(
                self.0.clone(),
                Capability {
                    driver: "uvcvideo".into(),
                    card: "fake dongle".into(),
                    bus_info: String::new(),
                    caps: super::super::sys::V4L2_CAP_VIDEO_CAPTURE | V4L2_CAP_STREAMING,
                },
            )))
        }
    }

    impl UvcDevice for FakeDev {
        fn capability(&self) -> &Capability {
            &self.1
        }
        fn offers(&mut self, _: WantMode) -> io::Result<Vec<FormatOffer>> {
            Ok(self.0.lock().unwrap().offers.clone())
        }
        fn start(&mut self, m: &Mode, _: u32) -> io::Result<Started> {
            let mut w = self.0.lock().unwrap();
            if !w.present {
                return Err(errno(libc::ENODEV));
            }
            if w.fail_start.contains(&(m.width, m.height)) {
                return Err(io::Error::other("device or resource busy"));
            }
            w.started.push(*m);
            let mut fmt = w.fmt;
            if w.follow {
                fmt.width = m.width;
                fmt.height = m.height;
            }
            Ok(Started {
                fmt,
                interval: m.interval,
            })
        }
        fn stop(&mut self) {}
        fn wait_frame(
            &mut self,
            timeout: Duration,
            out: &mut Vec<u8>,
            _wake: Option<RawFd>,
        ) -> io::Result<UvcWait> {
            let mut w = self.0.lock().unwrap();
            if !w.present {
                return Err(errno(libc::ENODEV));
            }
            match w.script.pop_front() {
                Some(Step::Frame(d)) => {
                    out.clear();
                    out.extend_from_slice(&d);
                    Ok(UvcWait::Frame {
                        captured_us: now_us(),
                    })
                }
                Some(Step::Broken(n)) => {
                    w.broken += n;
                    Ok(UvcWait::Timeout)
                }
                Some(Step::Gone) => {
                    w.present = false;
                    Err(errno(libc::ENODEV))
                }
                None => {
                    drop(w);
                    std::thread::sleep(timeout.min(Duration::from_millis(2)));
                    Ok(UvcWait::Timeout)
                }
            }
        }
        fn broken_frames(&self) -> u64 {
            self.0.lock().unwrap().broken
        }
    }

    const SMALL_JPEG: &[u8] = include_bytes!("../fixtures/small_444.jpg");

    fn fmt(fourcc: FourCc, w: u32, h: u32) -> PixFormat {
        PixFormat {
            fourcc,
            width: w,
            height: h,
            bytesperline: 0,
            sizeimage: 0,
        }
    }

    fn world(offers: Vec<FormatOffer>, f: PixFormat) -> Shared {
        Arc::new(Mutex::new(World {
            present: true,
            offers,
            fmt: f,
            script: VecDeque::new(),
            broken: 0,
            opens: 0,
            started: Vec::new(),
            fail_start: Vec::new(),
            follow: false,
        }))
    }

    fn source(w: &Shared) -> UvcSource {
        source_with(w, 1)
    }

    fn source_with(w: &Shared, decode_threads: usize) -> UvcSource {
        UvcSource::with_opener(
            UvcConfig {
                device: "auto".into(),
                buffers: 4,
                width: 64,
                height: 48,
                fps: 30,
                decode_threads,
                jpeg_decoder: DecoderChoice::Software,
                decoder_switch: None,
                jpeg_decoder_device: "/dev/unkvm-no-decoder".into(),
                timing: Timing {
                    step: Duration::from_millis(5),
                    retry: Duration::from_millis(10),
                    frame_timeout: Duration::from_secs(5),
                    placeholder_interval: Duration::from_millis(5),
                },
            },
            Box::new(FakeOpener(w.clone())),
        )
    }

    fn mjpeg_world() -> Shared {
        world(
            vec![offer(FourCc::MJPEG, &[(64, 48, &[F30])])],
            fmt(FourCc::MJPEG, 64, 48),
        )
    }

    /// Run the source until `done` says so or 3 s pass.
    fn pump(s: &mut UvcSource, mut done: impl FnMut(&SourceEvent) -> bool) -> Vec<SourceEvent> {
        let end = Instant::now() + Duration::from_secs(3);
        let mut seen = Vec::new();
        while Instant::now() < end {
            let e = s.next_frame().unwrap();
            let d = done(&e);
            seen.push(e);
            if d {
                return seen;
            }
        }
        panic!("timed out; saw {} events", seen.len());
    }

    fn is_frame(e: &SourceEvent) -> bool {
        matches!(e, SourceEvent::Frame(f) if f.format != PixelFormat::I420 || !f.data.is_empty())
    }

    #[test]
    fn mjpeg_frame_is_decoded_to_i420() {
        let w = mjpeg_world();
        w.lock()
            .unwrap()
            .script
            .push_back(Step::Frame(SMALL_JPEG.to_vec()));
        let mut s = source(&w);
        let ev = pump(&mut s, |e| matches!(e, SourceEvent::Frame(_)));
        assert!(matches!(ev[0], SourceEvent::Signal(Signal::Ok)), "{ev:?}");
        let SourceEvent::Frame(f) = ev.last().unwrap() else {
            unreachable!()
        };
        assert_eq!((f.format, f.width, f.height), (PixelFormat::I420, 64, 48));
        assert_eq!(f.data.len(), 64 * 48 * 3 / 2);
        assert_eq!(s.stats().frames, 1);
        assert_eq!(s.stats().dropped, 0);
        let w = w.lock().unwrap();
        assert_eq!(w.started[0].fourcc, FourCc::MJPEG);
        assert_eq!(w.started[0].interval, Some(F30));
    }

    #[test]
    fn passthrough_publishes_jpegs_and_decodes_only_when_wanted() {
        let w = mjpeg_world();
        {
            let mut g = w.lock().unwrap();
            for i in 0..3 {
                g.script.push_back(Step::Frame(small_jpeg_variant(i)));
            }
        }
        let tap = JpegTap::new();
        tap.set_want_raw(false);
        let mut rx = tap.subscribe();
        let mut s = source(&w);
        assert!(s.attach_jpeg_tap(tap.clone()));
        let end = Instant::now() + Duration::from_secs(3);
        while s.stats().passed_undecoded < 3 && Instant::now() < end {
            let e = s.next_frame().unwrap();
            assert!(!is_frame(&e), "a frame came out with no H.264 viewer");
        }
        assert_eq!(s.stats().passed_undecoded, 3);
        assert_eq!(s.stats().decoded, 0, "nothing decoded");
        assert_eq!(tap.availability(), Availability::Yes);
        assert_eq!(tap.stats().published, 3);
        let f = rx.borrow_and_update().clone().unwrap();
        assert_eq!(&f.data[..], &small_jpeg_variant(2)[..]);

        // An H.264 viewer: decoded again, and still published.
        tap.set_want_raw(true);
        w.lock()
            .unwrap()
            .script
            .push_back(Step::Frame(small_jpeg_variant(9)));
        pump(&mut s, |e| matches!(e, SourceEvent::Frame(_)));
        assert_eq!(s.stats().decoded, 1);
        assert_eq!(tap.stats().published, 4);
    }

    #[test]
    fn passthrough_is_unavailable_for_yuyv() {
        let w = world(
            vec![offer(FourCc::YUYV, &[(64, 48, &[F30])])],
            fmt(FourCc::YUYV, 64, 48),
        );
        let tap = JpegTap::new();
        let mut s = source(&w);
        s.attach_jpeg_tap(tap.clone());
        pump(&mut s, |e| matches!(e, SourceEvent::Signal(Signal::Ok)));
        assert!(matches!(tap.availability(), Availability::No(_)));
    }

    #[test]
    fn placeholder_goes_to_passthrough_viewers_as_jpeg() {
        let w = mjpeg_world();
        w.lock().unwrap().present = false;
        let tap = JpegTap::new();
        let mut rx = tap.subscribe();
        let mut s = source(&w);
        s.attach_jpeg_tap(tap.clone());
        pump(&mut s, |e| matches!(e, SourceEvent::Frame(_)));
        let f = rx.borrow_and_update().clone().expect("placeholder JPEG");
        assert_eq!((f.width, f.height), (64, 48));
    }

    /// The same picture as `SMALL_JPEG` with different bytes (a comment
    /// segment after SOI), so it is decoded again rather than repeated.
    fn small_jpeg_variant(tag: u8) -> Vec<u8> {
        let mut j = SMALL_JPEG[..2].to_vec();
        j.extend_from_slice(&[0xFF, 0xFE, 0x00, 0x03, tag]);
        j.extend_from_slice(&SMALL_JPEG[2..]);
        j
    }

    fn frames_of(ev: &[SourceEvent]) -> Vec<&RawFrame> {
        ev.iter()
            .filter_map(|e| match e {
                SourceEvent::Frame(f) => Some(f),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn identical_jpeg_is_not_decoded_again() {
        for threads in [1, 2] {
            let w = mjpeg_world();
            {
                let mut g = w.lock().unwrap();
                g.script.push_back(Step::Frame(SMALL_JPEG.to_vec()));
            }
            let mut s = source_with(&w, threads);
            let ev = pump(&mut s, is_frame);
            let first = frames_of(&ev)[0].data.clone();
            // Same bytes again: the picture is passed on without a decode
            // (the very same buffer). Different bytes: a new decode.
            w.lock()
                .unwrap()
                .script
                .push_back(Step::Frame(SMALL_JPEG.to_vec()));
            let ev = pump(&mut s, is_frame);
            let again = frames_of(&ev)[0];
            assert_eq!(again.data.as_ptr(), first.as_ptr(), "threads {threads}");
            assert_eq!(s.window.repeated, 1, "threads {threads}");
            w.lock()
                .unwrap()
                .script
                .push_back(Step::Frame(small_jpeg_variant(1)));
            let ev = pump(&mut s, is_frame);
            let other = frames_of(&ev)[0];
            assert_ne!(other.data.as_ptr(), first.as_ptr(), "threads {threads}");
            assert_eq!(other.data, first, "same picture, threads {threads}");
            assert_eq!(s.window.decoded, 2, "threads {threads}");
            assert_eq!(s.stats().frames, 3);
        }
    }

    #[test]
    fn decode_pool_passes_frames_on_in_order() {
        let w = mjpeg_world();
        {
            let mut g = w.lock().unwrap();
            for i in 0..20 {
                g.script.push_back(Step::Frame(small_jpeg_variant(i)));
            }
        }
        let mut s = source_with(&w, 3);
        let mut times = Vec::new();
        pump(&mut s, |e| {
            if let SourceEvent::Frame(f) = e {
                assert_eq!((f.format, f.width, f.height), (PixelFormat::I420, 64, 48));
                times.push(f.captured_us);
            }
            w.lock().unwrap().script.is_empty() && s_idle_hint(e)
        });
        // Let the last decodes finish.
        let end = Instant::now() + Duration::from_secs(2);
        while Instant::now() < end && s.pool.as_ref().is_some_and(|p| p.in_flight() > 0) {
            if let SourceEvent::Frame(f) = s.next_frame().unwrap() {
                times.push(f.captured_us);
            }
        }
        while let SourceEvent::Frame(f) = s.next_frame().unwrap() {
            times.push(f.captured_us);
        }
        assert_eq!(s.pool.as_ref().map(|p| p.threads()), Some(3));
        assert!(!times.is_empty());
        assert!(times.windows(2).all(|t| t[0] <= t[1]), "{times:?}");
        let win = &s.window;
        assert_eq!(
            win.decoded + win.skipped,
            20,
            "every frame decoded or skipped for a newer one"
        );
        assert_eq!(s.stats().frames, u64::from(win.decoded));
    }

    fn hw_source(
        w: &Shared,
        threads: usize,
        mode: crate::video::hw_jpeg::tests::Mode,
    ) -> UvcSource {
        let mut s = source_with(w, threads);
        s.cfg.jpeg_decoder = DecoderChoice::Auto;
        let mut mode = Some(mode);
        s.set_hw_selector(Box::new(move |choice, _| {
            assert_eq!(choice, DecoderChoice::Auto);
            let (opener, _) = crate::video::hw_jpeg::tests::fake_opener(mode.take().unwrap());
            Ok(HwSetup {
                opener,
                cfg: crate::video::hw_jpeg::tests::quick(),
                label: "fake-decoder".into(),
            })
        }));
        s
    }

    /// Frames until `n` came out (or 5 s passed).
    fn frames_until(s: &mut UvcSource, n: u64) {
        let end = Instant::now() + Duration::from_secs(5);
        while s.stats().frames < n && Instant::now() < end {
            let _ = s.next_frame().unwrap();
        }
        assert_eq!(s.stats().frames, n);
    }

    #[test]
    fn hardware_decoder_decodes_and_repeats_are_still_skipped() {
        use crate::video::hw_jpeg::tests::Mode;
        let w = mjpeg_world();
        let mut s = hw_source(&w, 1, Mode::Works);
        for j in [
            SMALL_JPEG.to_vec(),
            SMALL_JPEG.to_vec(),
            small_jpeg_variant(1),
        ] {
            w.lock().unwrap().script.push_back(Step::Frame(j));
            let n = s.stats().frames + 1;
            frames_until(&mut s, n);
        }
        // A pool (one worker, with the hardware decoder) even with one thread.
        assert!(s.pool.as_ref().is_some_and(|p| p.hardware_active()));
        assert_eq!(s.stats().decoded, 2);
        assert_eq!(s.stats().decoded_hw, 2);
        assert_eq!(s.window.repeated, 1, "the identical JPEG was not decoded");
    }

    #[test]
    fn hardware_decoder_stalling_mid_stream_falls_back_without_losing_a_frame() {
        use crate::video::hw_jpeg::tests::Mode;
        for mode in [
            Mode::StallsAfter(2),
            Mode::ErrorsAfter(2),
            Mode::NeverOutputs,
        ] {
            let w = mjpeg_world();
            let mut s = hw_source(&w, 2, mode);
            for i in 0..5 {
                w.lock()
                    .unwrap()
                    .script
                    .push_back(Step::Frame(small_jpeg_variant(i)));
                frames_until(&mut s, u64::from(i) + 1);
            }
            let hw = match mode {
                Mode::NeverOutputs => 0,
                _ => 2,
            };
            assert_eq!(s.stats().decoded_hw, hw, "{mode:?}");
            assert_eq!(s.stats().decoded, 5, "{mode:?}");
            assert!(!s.pool.as_ref().unwrap().hardware_active(), "{mode:?}");
        }
    }

    #[test]
    fn live_decoder_switch_changes_the_decoder_and_retries_the_hardware_after_a_failure() {
        use crate::video::hw_jpeg::tests::Mode;
        use crate::video::hw_jpeg::DecoderSwitch;
        let w = mjpeg_world();
        let sw = Arc::new(DecoderSwitch::new(DecoderChoice::Software));
        let mut s = source_with(&w, 2);
        s.cfg.jpeg_decoder = DecoderChoice::Software;
        s.cfg.decoder_switch = Some(sw.clone());
        // Every hardware selection gets the next fake decoder; Software never asks.
        let modes = Arc::new(Mutex::new(std::collections::VecDeque::from([
            Mode::Works,
            Mode::ErrorsAfter(1),
            Mode::Works,
        ])));
        let asked = Arc::new(Mutex::new(Vec::new()));
        let (m2, a2) = (modes.clone(), asked.clone());
        s.set_hw_selector(Box::new(move |choice, _| {
            a2.lock().unwrap().push(choice);
            let mode = m2.lock().unwrap().pop_front().expect("a fake decoder");
            let (opener, _) = crate::video::hw_jpeg::tests::fake_opener(mode);
            Ok(HwSetup {
                opener,
                cfg: crate::video::hw_jpeg::tests::quick(),
                label: "fake-decoder".into(),
            })
        }));
        let mut n = 0u8;
        let mut feed = |s: &mut UvcSource, k: u32| {
            for _ in 0..k {
                w.lock()
                    .unwrap()
                    .script
                    .push_back(Step::Frame(small_jpeg_variant(n)));
                n += 1;
                let want = u64::from(n);
                frames_until(s, want);
            }
        };
        // Software: the hardware is not asked.
        feed(&mut s, 2);
        assert_eq!((s.stats().decoded, s.stats().decoded_hw), (2, 0));
        assert!(asked.lock().unwrap().is_empty());
        // Hardware at the next frame, without restarting anything.
        sw.set(DecoderChoice::Hardware);
        feed(&mut s, 2);
        assert_eq!(*asked.lock().unwrap(), vec![DecoderChoice::Hardware]);
        assert_eq!(s.stats().decoded_hw, 2);
        assert!(s.pool.as_ref().unwrap().hardware_active());
        // Back to software.
        sw.set(DecoderChoice::Software);
        feed(&mut s, 2);
        assert_eq!(s.stats().decoded_hw, 2);
        assert!(!s.pool.as_ref().unwrap().hardware_active());
        // A decoder that fails after one picture: software takes over, nothing is lost.
        sw.set(DecoderChoice::Auto);
        feed(&mut s, 4);
        assert_eq!(s.stats().decoded, 10);
        assert!(!s.pool.as_ref().unwrap().hardware_active(), "it failed");
        // Choosing it again tries the hardware again, and it works this time.
        let before = s.stats().decoded_hw;
        sw.set(DecoderChoice::Hardware);
        feed(&mut s, 2);
        assert_eq!(s.stats().decoded_hw, before + 2);
        assert!(s.pool.as_ref().unwrap().hardware_active());
        assert_eq!(asked.lock().unwrap().len(), 3);
    }

    #[test]
    fn unusable_hardware_decoder_means_software() {
        let w = mjpeg_world();
        let mut s = source_with(&w, 1);
        s.cfg.jpeg_decoder = DecoderChoice::Auto;
        s.set_hw_selector(Box::new(|_, _| Err("GPU memory is 48 MB".into())));
        w.lock()
            .unwrap()
            .script
            .push_back(Step::Frame(SMALL_JPEG.to_vec()));
        frames_until(&mut s, 1);
        assert!(
            s.pool.is_none(),
            "one thread, no hardware: the capture thread decodes"
        );
        assert_eq!(s.stats().decoded_hw, 0);
        // The selector is asked once only.
        s.set_hw_selector(Box::new(|_, _| panic!("asked again")));
        w.lock()
            .unwrap()
            .script
            .push_back(Step::Frame(small_jpeg_variant(2)));
        frames_until(&mut s, 2);
    }

    fn s_idle_hint(e: &SourceEvent) -> bool {
        matches!(e, SourceEvent::Idle)
    }

    #[test]
    fn truncated_and_corrupt_jpegs_are_dropped_and_counted_with_decode_pool() {
        let w = mjpeg_world();
        {
            let mut g = w.lock().unwrap();
            g.script
                .push_back(Step::Frame(SMALL_JPEG[..SMALL_JPEG.len() / 2].to_vec()));
            let mut bad = SMALL_JPEG.to_vec();
            for b in &mut bad[2..40] {
                *b = 0x55;
            }
            g.script.push_back(Step::Frame(bad));
        }
        let mut s = source_with(&w, 2);
        let end = Instant::now() + Duration::from_secs(3);
        while s.stats().dropped < 2 && Instant::now() < end {
            assert!(!is_frame(&s.next_frame().unwrap()));
        }
        // Frames may be skipped for a newer one before they reach a worker.
        assert_eq!(s.stats().dropped + u64::from(s.window.skipped), 2);
        w.lock()
            .unwrap()
            .script
            .push_back(Step::Frame(SMALL_JPEG.to_vec()));
        pump(&mut s, is_frame);
        assert_eq!(s.stats().frames, 1);
    }

    #[test]
    fn truncated_and_corrupt_jpegs_are_dropped_and_counted() {
        let w = mjpeg_world();
        {
            let mut g = w.lock().unwrap();
            // The device layer drops broken frames by itself, too.
            g.script.push_back(Step::Broken(3));
            g.script
                .push_back(Step::Frame(SMALL_JPEG[..SMALL_JPEG.len() / 2].to_vec()));
            // Whole, but with the frame header wrecked.
            let mut bad = SMALL_JPEG.to_vec();
            for b in &mut bad[2..40] {
                *b = 0x55;
            }
            g.script.push_back(Step::Frame(bad));
            g.script.push_back(Step::Frame(SMALL_JPEG.to_vec()));
        }
        let mut s = source(&w);
        let ev = pump(
            &mut s,
            |e| matches!(e, SourceEvent::Frame(f) if f.format == PixelFormat::I420 && f.data.len() == 64 * 48 * 3 / 2),
        );
        let frames = ev
            .iter()
            .filter(|e| matches!(e, SourceEvent::Frame(_)))
            .count();
        assert_eq!(frames, 1, "only the good frame gets through: {ev:?}");
        let st = s.stats();
        assert_eq!(st.frames, 1);
        assert_eq!(st.dropped, 2 + 3, "{st:?}");
    }

    #[test]
    fn yuyv_frames_pass_through_packed() {
        let w = world(
            vec![offer(FourCc::YUYV, &[(64, 48, &[F30])])],
            fmt(FourCc::YUYV, 64, 48),
        );
        let data: Vec<u8> = (0..64 * 48 * 2).map(|i| i as u8).collect();
        w.lock()
            .unwrap()
            .script
            .push_back(Step::Frame(data.clone()));
        let mut s = source(&w);
        let ev = pump(&mut s, |e| matches!(e, SourceEvent::Frame(_)));
        let SourceEvent::Frame(f) = ev.last().unwrap() else {
            unreachable!()
        };
        assert_eq!((f.format, f.width, f.height), (PixelFormat::Yuyv, 64, 48));
        assert_eq!(&f.data[..], &data[..]);
        assert_eq!(w.lock().unwrap().started[0].fourcc, FourCc::YUYV);
    }

    #[test]
    fn unplug_sends_placeholder_and_replug_recovers() {
        let w = mjpeg_world();
        {
            let mut g = w.lock().unwrap();
            g.script.push_back(Step::Frame(SMALL_JPEG.to_vec()));
            g.script.push_back(Step::Gone);
        }
        let mut s = source(&w);
        let ev = pump(&mut s, |e| {
            matches!(e, SourceEvent::Signal(Signal::NoDevice))
        });
        assert!(ev.iter().any(|e| matches!(e, SourceEvent::Frame(_))));
        assert_eq!(s.signal(), Some(Signal::NoDevice));
        // While it is gone, viewers get a picture of the right size.
        let ev = pump(&mut s, |e| matches!(e, SourceEvent::Frame(_)));
        let SourceEvent::Frame(f) = ev.last().unwrap() else {
            unreachable!()
        };
        assert_eq!((f.format, f.width, f.height), (PixelFormat::I420, 64, 48));
        // Plug it back in.
        {
            let mut g = w.lock().unwrap();
            g.present = true;
            g.script.push_back(Step::Frame(SMALL_JPEG.to_vec()));
        }
        let ev = pump(&mut s, |e| matches!(e, SourceEvent::Signal(Signal::Ok)));
        assert!(matches!(ev.last(), Some(SourceEvent::Signal(Signal::Ok))));
        let ev = pump(
            &mut s,
            |e| matches!(e, SourceEvent::Frame(f) if f.captured_us > 0),
        );
        assert!(is_frame(ev.last().unwrap()));
        assert_eq!(w.lock().unwrap().opens, 2);
        assert_eq!(s.stats().reopens, 1);
    }

    #[test]
    fn a_device_that_stops_giving_frames_is_lost_until_a_frame_comes_again() {
        let w = mjpeg_world();
        {
            // A still picture: the same JPEG again and again, then silence.
            let mut g = w.lock().unwrap();
            for _ in 0..3 {
                g.script.push_back(Step::Frame(SMALL_JPEG.to_vec()));
            }
        }
        let mut s = source(&w);
        s.cfg.timing.frame_timeout = Duration::from_millis(50);
        let ev = pump(&mut s, |e| matches!(e, SourceEvent::Signal(Signal::Lost)));
        assert!(matches!(ev[0], SourceEvent::Signal(Signal::Ok)), "{ev:?}");
        assert_eq!(frames_of(&ev).len(), 3);
        assert_eq!(s.signal(), Some(Signal::Lost));
        // It is reopened, but opening alone does not make it "ok".
        let ev = pump(&mut s, |_| w.lock().unwrap().opens >= 3);
        assert!(
            !ev.iter().any(|e| matches!(e, SourceEvent::Signal(_))),
            "{ev:?}"
        );
        assert_eq!(s.signal(), Some(Signal::Lost));
        // A frame: ok again.
        w.lock()
            .unwrap()
            .script
            .push_back(Step::Frame(SMALL_JPEG.to_vec()));
        let ev = pump(&mut s, |e| matches!(e, SourceEvent::Signal(Signal::Ok)));
        assert!(matches!(ev.last(), Some(SourceEvent::Signal(Signal::Ok))));
        assert_eq!(s.signal(), Some(Signal::Ok));
    }

    #[test]
    fn missing_device_is_a_state_with_a_placeholder() {
        let w = mjpeg_world();
        w.lock().unwrap().present = false;
        let mut s = source(&w);
        let ev = pump(&mut s, |e| matches!(e, SourceEvent::Frame(_)));
        assert!(
            matches!(ev[0], SourceEvent::Signal(Signal::NoDevice)),
            "{ev:?}"
        );
        assert_eq!(s.stats().frames, 0);
    }

    #[test]
    fn device_with_no_usable_format_is_unstable_not_fatal() {
        let w = world(
            vec![offer(
                FourCc(u32::from_le_bytes(*b"H264")),
                &[(64, 48, &[F30])],
            )],
            fmt(FourCc::MJPEG, 64, 48),
        );
        let mut s = source(&w);
        let ev = pump(&mut s, |e| matches!(e, SourceEvent::Frame(_)));
        assert!(
            ev.iter()
                .any(|e| matches!(e, SourceEvent::Signal(Signal::Unstable))),
            "{ev:?}"
        );
    }

    // ---- capture mode choice

    fn dongle() -> Shared {
        let w = world(
            vec![
                offer(FourCc::YUYV, &[(1280, 720, &[F10])]),
                offer(
                    FourCc::MJPEG,
                    &[
                        (640, 480, &[F30, F15]),
                        (1920, 1080, &[F30]),
                        (1280, 720, &[F60, F30, F15]),
                    ],
                ),
            ],
            fmt(FourCc::MJPEG, 1280, 720),
        );
        w.lock().unwrap().follow = true;
        w
    }

    fn cm(width: u32, height: u32, fps: u32) -> CaptureMode {
        CaptureMode { width, height, fps }
    }

    fn dongle_source(w: &Shared) -> UvcSource {
        let mut s = source(w);
        s.cfg.width = 1280;
        s.cfg.height = 720;
        s.cfg.fps = 30;
        s.ctl = Arc::new(CaptureControl::new(cm(1280, 720, 30), None));
        s
    }

    #[test]
    fn modes_are_the_mjpeg_ones_sorted_largest_first_with_rounded_rates() {
        let w = dongle();
        let offers = w.lock().unwrap().offers.clone();
        let m = mjpeg_modes(&offers);
        let sizes: Vec<(u32, u32, Vec<u32>)> = m
            .iter()
            .map(|s| (s.width, s.height, s.fps.clone()))
            .collect();
        assert_eq!(
            sizes,
            vec![
                (1920, 1080, vec![30]),
                (1280, 720, vec![60, 30, 15]),
                (640, 480, vec![30, 15]),
            ],
            "the YUYV-only rate is not listed"
        );
        // 29.97 and 7.5 round; a size with no rates is left out.
        let o = [offer(
            FourCc::MJPEG,
            &[
                (
                    800,
                    600,
                    &[
                        Fract {
                            num: 1001,
                            den: 30000,
                        },
                        Fract { num: 2, den: 15 },
                    ],
                ),
                (320, 240, &[]),
            ],
        )];
        let m = mjpeg_modes(&o);
        assert_eq!(m.len(), 1);
        assert_eq!(m[0].fps, vec![30, 8]);
    }

    #[test]
    fn the_source_publishes_what_the_device_offers_when_it_opens() {
        let w = dongle();
        let mut s = dongle_source(&w);
        let ctl = s.control();
        assert!(ctl.known_modes().is_none());
        pump(&mut s, |e| matches!(e, SourceEvent::Signal(Signal::Ok)));
        let i = ctl.info();
        assert_eq!(i.modes.len(), 3);
        assert_eq!(i.current, Some(cm(1280, 720, 30)));
        assert_eq!(i.wanted, cm(1280, 720, 30));
        assert!(i.active);
    }

    #[test]
    fn a_running_capture_switches_mode_and_reports_it() {
        let w = dongle();
        let mut s = dongle_source(&w);
        let ctl = s.control();
        pump(&mut s, |e| matches!(e, SourceEvent::Signal(Signal::Ok)));
        w.lock()
            .unwrap()
            .script
            .push_back(Step::Frame(SMALL_JPEG.to_vec()));
        let (n, active) = ctl.request(cm(640, 480, 15));
        assert!(active);
        let c2 = ctl.clone();
        let waiter = std::thread::spawn(move || c2.wait(n, Duration::from_secs(3)));
        pump(&mut s, |_| ctl.current() == Some(cm(640, 480, 15)));
        assert_eq!(
            waiter.join().unwrap(),
            Some(Outcome::Applied(cm(640, 480, 15)))
        );
        let g = w.lock().unwrap();
        let last = g.started.last().unwrap();
        assert_eq!((last.width, last.height), (640, 480));
        assert_eq!(last.interval, Some(F15));
        assert_eq!(last.fourcc, FourCc::MJPEG, "not the YUYV mode");
        assert_eq!(g.opens, 1, "the device stayed open");
        drop(g);
    }

    #[test]
    fn a_mode_that_fails_goes_back_to_the_previous_one_and_says_why() {
        let w = dongle();
        let mut s = dongle_source(&w);
        let ctl = s.control();
        pump(&mut s, |e| matches!(e, SourceEvent::Signal(Signal::Ok)));
        w.lock().unwrap().fail_start.push((1920, 1080));
        let (n, _) = ctl.request(cm(1920, 1080, 30));
        let c2 = ctl.clone();
        let waiter = std::thread::spawn(move || c2.wait(n, Duration::from_secs(3)));
        pump(&mut s, |_| waiter.is_finished());
        match waiter.join().unwrap() {
            Some(Outcome::Failed { error, restored }) => {
                assert!(error.contains("busy"), "{error}");
                assert_eq!(restored, Some(cm(1280, 720, 30)));
            }
            o => panic!("{o:?}"),
        }
        let i = ctl.info();
        assert_eq!(i.current, Some(cm(1280, 720, 30)), "capturing as before");
        assert_eq!(i.wanted, cm(1280, 720, 30));
        assert!(i.error.unwrap().contains("busy"));
        // Still alive: frames keep coming.
        w.lock()
            .unwrap()
            .script
            .push_back(Step::Frame(SMALL_JPEG.to_vec()));
        pump(&mut s, |e| matches!(e, SourceEvent::Frame(_)));
        assert_eq!(s.stats().reopens, 0);
        // A later good request clears the error.
        let (n, _) = ctl.request(cm(640, 480, 30));
        let c2 = ctl.clone();
        let waiter = std::thread::spawn(move || c2.wait(n, Duration::from_secs(3)));
        pump(&mut s, |_| waiter.is_finished());
        assert!(matches!(waiter.join().unwrap(), Some(Outcome::Applied(_))));
        assert_eq!(ctl.info().error, None);
    }

    #[test]
    fn a_driver_that_gives_another_size_counts_as_a_failure() {
        let w = dongle();
        let mut s = dongle_source(&w);
        let ctl = s.control();
        pump(&mut s, |e| matches!(e, SourceEvent::Signal(Signal::Ok)));
        // The driver ignores the request and keeps 1280x720.
        w.lock().unwrap().follow = false;
        let (n, _) = ctl.request(cm(640, 480, 30));
        let c2 = ctl.clone();
        let waiter = std::thread::spawn(move || c2.wait(n, Duration::from_secs(3)));
        pump(&mut s, |_| waiter.is_finished());
        match waiter.join().unwrap() {
            Some(Outcome::Failed { error, restored }) => {
                assert!(error.contains("instead of"), "{error}");
                assert_eq!(restored, Some(cm(1280, 720, 30)));
            }
            o => panic!("{o:?}"),
        }
    }

    #[test]
    fn a_mode_the_device_does_not_offer_is_refused_without_touching_the_capture() {
        let w = dongle();
        let mut s = dongle_source(&w);
        let ctl = s.control();
        pump(&mut s, |e| matches!(e, SourceEvent::Signal(Signal::Ok)));
        let starts = w.lock().unwrap().started.len();
        let (n, _) = ctl.request(cm(800, 600, 30));
        let c2 = ctl.clone();
        let waiter = std::thread::spawn(move || c2.wait(n, Duration::from_secs(3)));
        pump(&mut s, |_| waiter.is_finished());
        assert!(matches!(
            waiter.join().unwrap(),
            Some(Outcome::Failed { .. })
        ));
        assert_eq!(ctl.current(), Some(cm(1280, 720, 30)));
        // The size request was never started on the device: only the way back.
        let g = w.lock().unwrap();
        assert!(g.started[starts..]
            .iter()
            .all(|m| (m.width, m.height) == (1280, 720)));
    }

    #[test]
    fn a_request_before_the_first_open_is_used_at_open() {
        let w = dongle();
        let mut s = dongle_source(&w);
        let ctl = s.control();
        let (_, active) = ctl.request(cm(640, 480, 15));
        assert!(!active, "no source running yet");
        pump(&mut s, |e| matches!(e, SourceEvent::Signal(Signal::Ok)));
        assert_eq!(ctl.current(), Some(cm(640, 480, 15)));
    }

    #[test]
    fn a_wanted_mode_that_fails_at_open_falls_back_to_the_last_good_one() {
        let w = dongle();
        let mut s = dongle_source(&w);
        let ctl = s.control();
        pump(&mut s, |e| matches!(e, SourceEvent::Signal(Signal::Ok)));
        // The device goes away; meanwhile a mode is chosen that will not start.
        w.lock().unwrap().script.push_back(Step::Gone);
        pump(&mut s, |e| {
            matches!(e, SourceEvent::Signal(Signal::NoDevice))
        });
        ctl.request(cm(1920, 1080, 30));
        {
            let mut g = w.lock().unwrap();
            g.present = true;
            g.fail_start.push((1920, 1080));
        }
        pump(&mut s, |e| matches!(e, SourceEvent::Signal(Signal::Ok)));
        assert_eq!(ctl.current(), Some(cm(1280, 720, 30)));
        assert_eq!(ctl.wanted(), cm(1280, 720, 30));
        assert!(ctl.info().error.unwrap().contains("1920x1080@30"));
    }

    #[test]
    fn a_request_while_the_device_is_missing_is_answered() {
        let w = dongle();
        w.lock().unwrap().present = false;
        let mut s = dongle_source(&w);
        let ctl = s.control();
        s.next_frame().unwrap();
        let (n, active) = ctl.request(cm(640, 480, 15));
        assert!(active, "the source polled");
        let c2 = ctl.clone();
        let waiter = std::thread::spawn(move || c2.wait(n, Duration::from_secs(3)));
        pump(&mut s, |_| waiter.is_finished());
        assert_eq!(waiter.join().unwrap(), Some(Outcome::Deferred));
        assert_eq!(ctl.wanted(), cm(640, 480, 15), "kept for when it returns");
    }

    #[test]
    fn the_default_mode_is_unchanged() {
        // No request ever made: the configured size and rate are chosen as before.
        let w = dongle();
        let mut s = dongle_source(&w);
        pump(&mut s, |e| matches!(e, SourceEvent::Signal(Signal::Ok)));
        let g = w.lock().unwrap();
        assert_eq!(g.started.len(), 1);
        assert_eq!(
            (
                g.started[0].width,
                g.started[0].height,
                g.started[0].interval
            ),
            (1280, 720, Some(F30))
        );
    }
}
