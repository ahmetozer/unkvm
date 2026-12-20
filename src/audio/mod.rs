// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Ahmet OZER

//! Target sound: the HDMI capture dongle's USB audio interface, captured with
//! the kernel's PCM ioctls (`alsa.rs`), encoded to Opus (48 kHz stereo,
//! 20 ms frames) and handed to the WebRTC engine, which sends it as an audio
//! track in the viewer's existing PeerConnection. See docs/audio.md.
//!
//! Like video, capture runs only while someone listens: the first
//! [`Audio::subscribe`] starts the capture thread, dropping the last
//! subscription stops it and closes the device.
//!
//! The module only has a capture ("target to viewer") side. A playback side
//! (a viewer's microphone towards the target through a USB gadget) would sit
//! beside it as its own sink; nothing here assumes there is only one
//! direction except the names.

pub mod alsa;
pub mod device;
pub mod ogg;
pub mod opus;
pub mod source;

use serde::{Deserialize, Serialize};
use source::{CaptureError, PcmSource};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::broadcast;

/// Samples per second; the only rate captured, encoded and sent.
pub const RATE: u32 = 48_000;
/// Opus frame: 20 ms. See docs/audio.md for why not 10 ms.
pub const FRAME_MS: u32 = 20;
pub const FRAME_SAMPLES: u32 = RATE / 1000 * FRAME_MS;
const CHANNELS: u32 = 2;
/// Packets buffered per listener before the oldest are dropped (1 s).
const QUEUE: usize = 50;
/// Wait before trying a missing or broken device again.
const RETRY: Duration = Duration::from_secs(1);

/// `audio.enabled`: `"auto"`, `true` or `false`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Enabled {
    /// On when a sound card matching `audio.device` exists (looked up again
    /// whenever capture starts, so a dongle plugged in later is found).
    #[default]
    Auto,
    /// On; a missing device is reported as a problem.
    On,
    Off,
}

impl Serialize for Enabled {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        match self {
            Enabled::Auto => s.serialize_str("auto"),
            Enabled::On => s.serialize_bool(true),
            Enabled::Off => s.serialize_bool(false),
        }
    }
}

impl<'de> Deserialize<'de> for Enabled {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Raw {
            B(bool),
            S(String),
        }
        match Raw::deserialize(d)? {
            Raw::B(true) => Ok(Enabled::On),
            Raw::B(false) => Ok(Enabled::Off),
            Raw::S(s) if s.eq_ignore_ascii_case("auto") => Ok(Enabled::Auto),
            Raw::S(s) => Err(serde::de::Error::custom(format!(
                "audio.enabled must be \"auto\", true or false, not {s:?}"
            ))),
        }
    }
}

/// `[audio]` section of the config file.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct AudioConfig {
    /// "auto" (default): sound when a capture device matching `device` is
    /// found; true: always try; false: no sound.
    pub enabled: Enabled,
    /// "auto": the sound card on the same USB device as the video capture
    /// node. Else a PCM node ("/dev/snd/pcmC1D0c"), "hw:1" / "hw:1,0", a
    /// card id or name ("VZ632"), or "test" (a generated test tone).
    pub device: String,
    /// Opus bitrate, kbit/s (6 to 510).
    pub bitrate_kbps: u32,
    /// Opus encoder complexity, 0 (cheapest) to 10.
    pub complexity: u32,
}

impl Default for AudioConfig {
    fn default() -> Self {
        Self {
            enabled: Enabled::Auto,
            device: "auto".into(),
            bitrate_kbps: 64,
            complexity: 5,
        }
    }
}

/// One encoded 20 ms Opus frame.
#[derive(Debug, Clone)]
pub struct AudioPacket {
    pub data: Arc<[u8]>,
    /// RTP timestamp in 48 kHz units (continuous: +960 per packet; jumps
    /// forward after a gap in capture).
    pub ts48: u64,
    /// When the first sample was captured ([`crate::video::now_us`] clock,
    /// the same clock video frames are stamped with).
    pub captured_us: u64,
}

/// What `GET /api/audio`, the stats endpoint and the logs show.
#[derive(Debug, Clone, Default, Serialize, PartialEq)]
pub struct AudioStatus {
    /// `audio.enabled` is not false.
    pub enabled: bool,
    /// "off", "idle" (nobody listens; a device was found), "no_device",
    /// "starting", "running" or "error".
    pub state: &'static str,
    /// The PCM node in use or found.
    pub device: Option<String>,
    /// The card it belongs to, e.g. `card 1 "VZ632" (MACROSILICON ...)`.
    pub card: Option<String>,
    /// Why there is no sound (no device, open failed, ...).
    pub error: Option<String>,
    pub codec: &'static str,
    pub frame_ms: u32,
    pub bitrate_kbps: u32,
    /// Sessions that want sound now.
    pub listeners: usize,
    pub packets: u64,
    pub bytes: u64,
    /// Opus output over the last second, kbit/s.
    pub kbps: f64,
    /// Capture overruns (samples lost because the reader was late).
    pub xruns: u64,
    /// Times the device was opened again after it stalled or went away.
    pub reopens: u64,
    /// Peak and RMS level of the last second, dBFS (-inf = digital silence).
    pub peak_dbfs: Option<f64>,
    pub rms_dbfs: Option<f64>,
    /// Encode time per 20 ms frame, average and maximum of the last second, µs.
    pub encode_us_avg: f64,
    pub encode_us_max: f64,
    /// From the first sample's capture to the packet being handed on, ms
    /// (one frame of 20 ms is inherent), median and max of the last second.
    pub capture_to_packet_ms: f64,
    pub capture_to_packet_max_ms: f64,
    /// CPU time of the capture thread since it started / its age, %.
    pub thread_cpu_percent: Option<f64>,
}

/// Counters of the current second, folded into [`AudioStatus`] once a second.
#[derive(Default)]
struct Window {
    started: Option<Instant>,
    bytes: u64,
    peak: i32,
    sq: f64,
    samples: u64,
    enc_us: Vec<f64>,
    delay_ms: Vec<f64>,
}

fn dbfs(v: f64) -> f64 {
    if v <= 0.0 {
        f64::NEG_INFINITY
    } else {
        20.0 * (v / 32768.0).log10()
    }
}

impl Window {
    fn fold(&mut self, st: &mut AudioStatus, now: Instant) {
        let Some(t) = self.started else {
            self.started = Some(now);
            return;
        };
        let dt = now.saturating_duration_since(t).as_secs_f64();
        if dt < 1.0 {
            return;
        }
        st.kbps = self.bytes as f64 * 8.0 / 1000.0 / dt;
        if self.samples > 0 {
            st.peak_dbfs = Some(round1(dbfs(f64::from(self.peak))));
            st.rms_dbfs = Some(round1(dbfs((self.sq / self.samples as f64).sqrt())));
        }
        let (avg, max) = avg_max(&self.enc_us);
        st.encode_us_avg = avg.round();
        st.encode_us_max = max.round();
        self.delay_ms.sort_by(f64::total_cmp);
        st.capture_to_packet_ms = round1(
            self.delay_ms
                .get(self.delay_ms.len() / 2)
                .copied()
                .unwrap_or(0.0),
        );
        st.capture_to_packet_max_ms = round1(self.delay_ms.last().copied().unwrap_or(0.0));
        *self = Window {
            started: Some(now),
            ..Default::default()
        };
    }
}

fn round1(v: f64) -> f64 {
    if v.is_finite() {
        (v * 10.0).round() / 10.0
    } else {
        v
    }
}

fn avg_max(v: &[f64]) -> (f64, f64) {
    if v.is_empty() {
        return (0.0, 0.0);
    }
    (
        v.iter().sum::<f64>() / v.len() as f64,
        v.iter().copied().fold(0.0, f64::max),
    )
}

/// Cuts interleaved stereo periods into 20 ms frames, carrying each frame's
/// capture time (from the period's, advanced by the samples before it).
#[derive(Default)]
pub struct Framer {
    buf: Vec<i16>,
    start_us: u64,
}

impl Framer {
    pub fn reset(&mut self) {
        self.buf.clear();
    }

    /// Add a period; call `f` with every complete frame and its capture time.
    pub fn push(&mut self, samples: &[i16], captured_us: u64, mut f: impl FnMut(&[i16], u64)) {
        if self.buf.is_empty() {
            self.start_us = captured_us;
        }
        self.buf.extend_from_slice(samples);
        let n = (FRAME_SAMPLES * CHANNELS) as usize;
        let mut at = 0;
        while self.buf.len() - at >= n {
            f(&self.buf[at..at + n], self.start_us);
            at += n;
            self.start_us += u64::from(FRAME_MS) * 1000;
        }
        self.buf.drain(..at);
    }
}

/// RTP timestamps (48 kHz): +960 per frame while capture runs without a
/// gap, so the receiver's decoder sees a continuous stream; after a gap
/// (overrun, reopen) they continue from the capture clock again, never
/// going back.
#[derive(Default)]
pub struct RtpClock {
    next: Option<u64>,
    resync: bool,
}

impl RtpClock {
    pub fn gap(&mut self) {
        self.resync = true;
    }

    pub fn stamp(&mut self, captured_us: u64) -> u64 {
        let from_clock = captured_us * u64::from(RATE) / 1_000_000;
        let ts = match self.next {
            None => from_clock,
            Some(n) if self.resync => from_clock.max(n),
            Some(n) => n,
        };
        self.resync = false;
        self.next = Some(ts + u64::from(FRAME_SAMPLES));
        ts
    }
}

/// Where the capture loop's frames go.
trait Sink {
    /// One frame: its PCM (stereo, interleaved) and its Opus packet.
    fn frame(&mut self, pcm: &[i16], packet: &AudioPacket);
}

/// Opens the configured source. `Err(None)`: no device (yet); `Err(Some(m))`:
/// a device was found but cannot be used.
type Opener = Arc<dyn Fn(&Shared) -> Result<Box<dyn PcmSource>, OpenFail> + Send + Sync>;

pub enum OpenFail {
    NoDevice(String),
    Error(String),
}

struct Run {
    stop: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

struct Shared {
    cfg: AudioConfig,
    /// `video.device` (its USB device is where "auto" looks).
    video_device: String,
    /// `/` (tests: a fake tree).
    root: PathBuf,
    tx: broadcast::Sender<AudioPacket>,
    status: Mutex<AudioStatus>,
    run: Mutex<(usize, Option<Run>)>,
    opener: Opener,
}

/// The audio service. Cheap to clone.
#[derive(Clone)]
pub struct Audio {
    s: Arc<Shared>,
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// USB device directories of the video capture nodes, `video_device` first.
fn video_usbs(root: &Path, video_device: &str) -> Vec<PathBuf> {
    let mut out = Vec::new();
    if !crate::video::v4l2::detect::is_auto(video_device) {
        if let Some(u) = device::video_usb(root, Path::new(video_device)) {
            out.push(u);
        }
    }
    let mut names: Vec<String> = std::fs::read_dir(root.join("sys/class/video4linux"))
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| e.file_name().to_str().map(str::to_owned))
        .collect();
    names.sort();
    for n in names {
        if let Some(u) = device::video_usb(root, &Path::new("/dev").join(&n)) {
            if !out.contains(&u) {
                out.push(u);
            }
        }
    }
    out
}

/// Resolve `audio.device` against the cards present now.
fn resolve(s: &Shared) -> Result<device::Chosen, String> {
    let cards = device::scan(&s.root);
    device::choose(&s.cfg.device, &cards, &video_usbs(&s.root, &s.video_device))
}

fn open_real(s: &Shared) -> Result<Box<dyn PcmSource>, OpenFail> {
    if s.cfg.device.eq_ignore_ascii_case("test") {
        let mut st = lock(&s.status);
        st.device = Some("test tone".into());
        st.card = Some("generated 440/660 Hz tone, beep every second".into());
        return Ok(Box::new(source::TestTone::new(RATE)));
    }
    let c = resolve(s).map_err(OpenFail::NoDevice)?;
    {
        let mut st = lock(&s.status);
        st.device = Some(c.pcm.display().to_string());
        st.card = c.card.as_ref().map(device::Card::label);
    }
    let node = s.root.join(c.pcm.strip_prefix("/").unwrap_or(&c.pcm));
    if !node.exists() {
        return Err(OpenFail::NoDevice(format!(
            "{} does not exist",
            c.pcm.display()
        )));
    }
    alsa::AlsaCapture::open(&node, RATE)
        .map(|a| Box::new(a) as Box<dyn PcmSource>)
        .map_err(|e| OpenFail::Error(e.to_string()))
}

/// CPU time of the calling thread.
fn thread_cpu() -> Duration {
    let mut ts = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: a valid timespec out-pointer.
    unsafe { libc::clock_gettime(libc::CLOCK_THREAD_CPUTIME_ID, &mut ts) };
    Duration::new(
        ts.tv_sec.max(0) as u64,
        ts.tv_nsec.clamp(0, 999_999_999) as u32,
    )
}

/// Sleep up to `d`, returning early (true) when `stop` is set.
fn nap(stop: &AtomicBool, d: Duration) -> bool {
    let end = Instant::now() + d;
    while Instant::now() < end {
        if stop.load(Ordering::SeqCst) {
            return true;
        }
        std::thread::sleep(Duration::from_millis(50).min(end - Instant::now()));
    }
    stop.load(Ordering::SeqCst)
}

impl Shared {
    fn set_state(&self, state: &'static str, error: Option<String>) {
        let mut st = lock(&self.status);
        if st.state != state || st.error != error {
            match (&error, state) {
                (Some(e), _) => tracing::warn!("audio: {state}: {e}"),
                (None, "running") => tracing::info!(
                    "audio: capturing from {} ({})",
                    st.device.as_deref().unwrap_or("?"),
                    st.card.as_deref().unwrap_or("no card name")
                ),
                _ => tracing::debug!("audio: {state}"),
            }
        }
        st.state = state;
        st.error = error;
    }

    /// The capture loop: open, read, frame, encode, hand on; reopen after a
    /// stall or unplug; until `stop`.
    fn capture(&self, stop: &AtomicBool, sink: &mut dyn Sink) {
        let t0 = Instant::now();
        let cpu0 = thread_cpu();
        let mut enc = match opus::Encoder::new(CHANNELS, self.cfg.bitrate_kbps, self.cfg.complexity)
        {
            Ok(e) => e,
            Err(e) => {
                self.set_state("error", Some(e));
                return;
            }
        };
        let mut clock = RtpClock::default();
        let mut framer = Framer::default();
        let mut win = Window::default();
        let mut pcm = Vec::new();
        let mut wide = Vec::new();
        let mut out = vec![0u8; opus::MAX_PACKET];
        let mut first_open = true;
        'outer: while !stop.load(Ordering::SeqCst) {
            self.set_state("starting", None);
            let mut src = match (self.opener)(self) {
                Ok(s) => s,
                Err(OpenFail::NoDevice(m)) => {
                    self.set_state("no_device", Some(m));
                    nap(stop, RETRY);
                    continue;
                }
                Err(OpenFail::Error(m)) => {
                    self.set_state("error", Some(m));
                    nap(stop, RETRY);
                    continue;
                }
            };
            if !first_open {
                lock(&self.status).reopens += 1;
            }
            first_open = false;
            let fmt = src.format();
            if fmt.rate != RATE || !(1..=2).contains(&fmt.channels) {
                self.set_state(
                    "error",
                    Some(format!(
                        "{}: {} Hz {} channels, need 48000 Hz mono or stereo",
                        src.describe(),
                        fmt.rate,
                        fmt.channels
                    )),
                );
                nap(stop, RETRY);
                continue;
            }
            tracing::info!(
                "audio: {} open: {} Hz, {} ch, period {} frames, buffer {} frames",
                src.describe(),
                fmt.rate,
                fmt.channels,
                fmt.period_frames,
                fmt.buffer_frames
            );
            self.set_state("running", None);
            framer.reset();
            clock.gap();
            while !stop.load(Ordering::SeqCst) {
                let chunk = match src.read(&mut pcm, Duration::from_millis(100)) {
                    Ok(Some(c)) => c,
                    Ok(None) => continue,
                    Err(CaptureError::Xrun) => {
                        lock(&self.status).xruns += 1;
                        tracing::debug!("audio: capture overrun");
                        framer.reset();
                        clock.gap();
                        continue;
                    }
                    Err(e) => {
                        self.set_state(
                            "error",
                            Some(format!("{}: {e}; opening it again", src.describe())),
                        );
                        drop(src);
                        framer.reset();
                        nap(stop, RETRY / 2);
                        continue 'outer;
                    }
                };
                let samples: &[i16] = if fmt.channels == 1 {
                    wide.clear();
                    wide.extend(pcm.iter().flat_map(|&v| [v, v]));
                    &wide
                } else {
                    &pcm
                };
                let _ = chunk.frames;
                framer.push(samples, chunk.captured_us, |frame, captured_us| {
                    let t = Instant::now();
                    let n = match enc.encode(frame, &mut out) {
                        Ok(n) => n,
                        Err(e) => {
                            tracing::warn!("audio: {e}");
                            return;
                        }
                    };
                    let enc_us = t.elapsed().as_secs_f64() * 1e6;
                    let packet = AudioPacket {
                        data: Arc::from(&out[..n]),
                        ts48: clock.stamp(captured_us),
                        captured_us,
                    };
                    let now_us = crate::video::now_us();
                    win.bytes += n as u64;
                    win.enc_us.push(enc_us);
                    win.delay_ms
                        .push(now_us.saturating_sub(captured_us) as f64 / 1000.0);
                    for &v in frame {
                        let a = i32::from(v).abs();
                        win.peak = win.peak.max(a);
                        win.sq += f64::from(v) * f64::from(v);
                    }
                    win.samples += frame.len() as u64;
                    let mut st = lock(&self.status);
                    st.packets += 1;
                    st.bytes += n as u64;
                    let now = Instant::now();
                    win.fold(&mut st, now);
                    let age = now.saturating_duration_since(t0).as_secs_f64();
                    if age > 0.5 {
                        st.thread_cpu_percent =
                            Some(round1((thread_cpu() - cpu0).as_secs_f64() / age * 100.0));
                    }
                    drop(st);
                    sink.frame(frame, &packet);
                });
            }
        }
        self.set_state("idle", None);
    }
}

/// Publishes packets to listeners.
struct Publish(broadcast::Sender<AudioPacket>);

impl Sink for Publish {
    fn frame(&mut self, _: &[i16], p: &AudioPacket) {
        let _ = self.0.send(p.clone());
    }
}

/// A listener; capture stops when the last one is dropped.
pub struct AudioSubscription {
    rx: broadcast::Receiver<AudioPacket>,
    s: Arc<Shared>,
}

impl AudioSubscription {
    /// The next packet; `Lagged` (packets dropped for a slow listener) is
    /// skipped over.
    pub async fn recv(&mut self) -> Option<AudioPacket> {
        loop {
            match self.rx.recv().await {
                Ok(p) => return Some(p),
                Err(broadcast::error::RecvError::Lagged(_)) => continue,
                Err(broadcast::error::RecvError::Closed) => return None,
            }
        }
    }
}

impl Drop for AudioSubscription {
    fn drop(&mut self) {
        let mut r = lock(&self.s.run);
        r.0 = r.0.saturating_sub(1);
        lock(&self.s.status).listeners = r.0;
        if r.0 == 0 {
            if let Some(run) = &r.1 {
                run.stop.store(true, Ordering::SeqCst);
                tracing::info!("audio: last listener gone, closing the device");
            }
        }
    }
}

impl Audio {
    /// `None` when `audio.enabled = false`.
    pub fn from_config(cfg: &AudioConfig, video_device: &str) -> Option<Self> {
        if cfg.enabled == Enabled::Off {
            return None;
        }
        Some(Self::with(
            cfg.clone(),
            video_device,
            "/".into(),
            Arc::new(open_real),
        ))
    }

    fn with(cfg: AudioConfig, video_device: &str, root: PathBuf, opener: Opener) -> Self {
        let (tx, _) = broadcast::channel(QUEUE);
        let status = AudioStatus {
            enabled: true,
            state: "idle",
            codec: "opus",
            frame_ms: FRAME_MS,
            bitrate_kbps: cfg.bitrate_kbps.clamp(6, 510),
            ..Default::default()
        };
        Self {
            s: Arc::new(Shared {
                cfg,
                video_device: video_device.to_owned(),
                root,
                tx,
                status: Mutex::new(status),
                run: Mutex::new((0, None)),
                opener,
            }),
        }
    }

    /// Start listening (and capture, if nobody listened yet).
    pub fn subscribe(&self) -> AudioSubscription {
        let rx = self.s.tx.subscribe();
        let mut r = lock(&self.s.run);
        r.0 += 1;
        lock(&self.s.status).listeners = r.0;
        let need =
            r.1.as_ref()
                .is_none_or(|run| run.stop.load(Ordering::SeqCst));
        if need {
            let old = r.1.take().and_then(|mut o| o.thread.take());
            let stop = Arc::new(AtomicBool::new(false));
            let s = self.s.clone();
            let st = stop.clone();
            tracing::info!("audio: first listener, starting capture");
            let t = std::thread::Builder::new()
                .name("audio".into())
                .spawn(move || {
                    // The previous run must have closed the device first.
                    if let Some(o) = old {
                        let _ = o.join();
                    }
                    let mut sink = Publish(s.tx.clone());
                    s.capture(&st, &mut sink);
                });
            match t {
                Ok(t) => {
                    r.1 = Some(Run {
                        stop,
                        thread: Some(t),
                    })
                }
                Err(e) => tracing::error!("audio: cannot start the capture thread: {e}"),
            }
        }
        AudioSubscription {
            rx,
            s: self.s.clone(),
        }
    }

    /// Current state. While nobody listens the device is looked up (sysfs
    /// only, nothing is opened) so a page can say there is no source.
    pub fn status(&self) -> AudioStatus {
        let listening = lock(&self.s.run).0 > 0;
        let mut st = lock(&self.s.status).clone();
        if !listening {
            st.kbps = 0.0;
            st.peak_dbfs = None;
            st.rms_dbfs = None;
            st.encode_us_avg = 0.0;
            st.encode_us_max = 0.0;
            st.capture_to_packet_ms = 0.0;
            st.capture_to_packet_max_ms = 0.0;
            if self.s.cfg.device.eq_ignore_ascii_case("test") {
                st.state = "idle";
                st.device = Some("test tone".into());
                st.error = None;
            } else {
                match resolve(&self.s) {
                    Ok(c) => {
                        st.state = "idle";
                        st.device = Some(c.pcm.display().to_string());
                        st.card = c.card.as_ref().map(device::Card::label);
                        st.error = None;
                    }
                    Err(e) => {
                        st.state = "no_device";
                        st.error = Some(e);
                    }
                }
            }
        }
        st
    }
}

/// `GET /api/audio`: the audio state (always 200; `enabled: false` when off).
pub fn routes(audio: Option<Audio>) -> axum::Router {
    use axum::{routing::get, Json};
    axum::Router::new().route(
        "/api/audio",
        get(move || {
            let a = audio.clone();
            async move {
                Json(match a {
                    Some(a) => a.status(),
                    None => AudioStatus {
                        enabled: false,
                        state: "off",
                        codec: "opus",
                        frame_ms: FRAME_MS,
                        ..Default::default()
                    },
                })
            }
        }),
    )
}

/// Lines for `unkvm doctor`.
pub fn doctor(cfg: &AudioConfig, video_device: &str, root: &Path) -> Vec<String> {
    let mut v = vec![format!(
        "configured: audio.enabled = {}, audio.device = \"{}\", Opus {} kbit/s, {} ms frames, complexity {}",
        match cfg.enabled {
            Enabled::Auto => "\"auto\"",
            Enabled::On => "true",
            Enabled::Off => "false",
        },
        cfg.device,
        cfg.bitrate_kbps,
        FRAME_MS,
        cfg.complexity
    )];
    if cfg.enabled == Enabled::Off {
        v.push("off: no sound is sent".into());
        return v;
    }
    let cards = device::scan(root);
    if cards.is_empty() {
        v.push("no sound card with a capture device".into());
    }
    for c in &cards {
        let nodes: Vec<String> = c.capture.iter().map(|p| p.display().to_string()).collect();
        v.push(format!(
            "{}: capture {}{}",
            c.label(),
            nodes.join(", "),
            c.usb
                .as_ref()
                .map_or(String::new(), |u| format!(", USB {}", u.display()))
        ));
    }
    if cfg.device.eq_ignore_ascii_case("test") {
        v.push("source: a generated test tone (audio.device = \"test\")".into());
        return v;
    }
    let usbs = video_usbs(root, video_device);
    match device::choose(&cfg.device, &cards, &usbs) {
        Ok(c) => v.push(format!("source: {} ({})", c.pcm.display(), c.why)),
        Err(e) => v.push(format!(
            "{}: {e}",
            if cfg.enabled == Enabled::On {
                "missing"
            } else {
                "no source"
            }
        )),
    }
    v.push(format!("encoder: {}", opus::version()));
    v
}

/// Writes the dump files.
struct DumpSink {
    ogg: ogg::OggOpusWriter<std::io::BufWriter<std::fs::File>>,
    wav: Option<(std::io::BufWriter<std::fs::File>, u32)>,
    err: Option<std::io::Error>,
}

impl Sink for DumpSink {
    fn frame(&mut self, pcm: &[i16], p: &AudioPacket) {
        use std::io::Write;
        if self.err.is_some() {
            return;
        }
        let r = self
            .ogg
            .packet(&p.data, FRAME_SAMPLES)
            .and_then(|_| match &mut self.wav {
                Some((w, n)) => {
                    *n += (pcm.len() / 2) as u32;
                    let b: Vec<u8> = pcm.iter().flat_map(|v| v.to_le_bytes()).collect();
                    w.write_all(&b)
                }
                None => Ok(()),
            });
        if let Err(e) = r {
            self.err = Some(e);
        }
    }
}

/// `unkvm audio-dump`: capture and encode for `seconds`, write Ogg/Opus to
/// `out` (and the raw PCM as WAV to `wav`), print one line per second.
pub fn dump(
    cfg: &AudioConfig,
    video_device: &str,
    seconds: u64,
    out: &Path,
    wav: Option<&Path>,
) -> anyhow::Result<()> {
    use std::io::{Seek, Write};
    let a = Audio::with(cfg.clone(), video_device, "/".into(), Arc::new(open_real));
    let file = std::io::BufWriter::new(std::fs::File::create(out)?);
    let pre_skip = opus::Encoder::new(CHANNELS, cfg.bitrate_kbps, cfg.complexity)
        .map_err(anyhow::Error::msg)?
        .lookahead() as u16;
    let ogg = ogg::OggOpusWriter::new(file, CHANNELS as u8, pre_skip, 0x756e_6b76)?;
    let wav = match wav {
        Some(p) => {
            let mut f = std::io::BufWriter::new(std::fs::File::create(p)?);
            f.write_all(&ogg::wav_header(CHANNELS as u16, RATE, 0))?;
            Some((f, 0u32))
        }
        None => None,
    };
    let stop = Arc::new(AtomicBool::new(false));
    let s = a.s.clone();
    let st = stop.clone();
    let t = std::thread::spawn(move || {
        let mut sink = DumpSink {
            ogg,
            wav,
            err: None,
        };
        s.capture(&st, &mut sink);
        sink
    });
    let start = Instant::now();
    let mut last = 0u64;
    for sec in 1..=seconds {
        std::thread::sleep(
            (start + Duration::from_secs(sec)).saturating_duration_since(Instant::now()),
        );
        let x = lock(&a.s.status).clone();
        eprintln!(
            "t={sec}s state={} packets={} (+{}) kbps={:.1} peak={} rms={} dBFS encode_us avg={} max={} capture_to_packet_ms median={} max={} xruns={} reopens={}{}",
            x.state,
            x.packets,
            x.packets - last,
            x.kbps,
            x.peak_dbfs.map_or("-".into(), |v| format!("{v:.1}")),
            x.rms_dbfs.map_or("-".into(), |v| format!("{v:.1}")),
            x.encode_us_avg,
            x.encode_us_max,
            x.capture_to_packet_ms,
            x.capture_to_packet_max_ms,
            x.xruns,
            x.reopens,
            x.error.as_ref().map_or(String::new(), |e| format!(" error: {e}")),
        );
        last = x.packets;
    }
    stop.store(true, Ordering::SeqCst);
    let sink = t
        .join()
        .map_err(|_| anyhow::anyhow!("capture thread panicked"))?;
    if let Some(e) = sink.err {
        return Err(e.into());
    }
    sink.ogg.finish()?;
    if let Some((mut f, frames)) = sink.wav {
        f.seek(std::io::SeekFrom::Start(0))?;
        f.write_all(&ogg::wav_header(CHANNELS as u16, RATE, frames))?;
        f.flush()?;
    }
    let x = lock(&a.s.status).clone();
    eprintln!(
        "wrote {} packets, {} bytes to {} ({}); capture thread CPU {}%, device {} {}",
        x.packets,
        x.bytes,
        out.display(),
        opus::version(),
        x.thread_cpu_percent
            .map_or("-".into(), |v| format!("{v:.1}")),
        x.device.as_deref().unwrap_or("-"),
        x.card.as_deref().unwrap_or("")
    );
    Ok(())
}

/// Peak and RMS (dBFS) and clipped samples of interleaved PCM.
pub fn levels(pcm: &[i16]) -> (f64, f64, usize) {
    let peak = pcm.iter().map(|&v| i32::from(v).abs()).max().unwrap_or(0);
    let sq: f64 = pcm.iter().map(|&v| f64::from(v) * f64::from(v)).sum();
    let rms = if pcm.is_empty() {
        0.0
    } else {
        (sq / pcm.len() as f64).sqrt()
    };
    let clipped = pcm
        .iter()
        .filter(|&&v| v == i16::MAX || v == i16::MIN)
        .count();
    (dbfs(f64::from(peak)), dbfs(rms), clipped)
}

/// `unkvm audio-decode`: decode an Ogg/Opus file to WAV and print its levels.
pub fn decode(input: &Path, out: &Path) -> anyhow::Result<()> {
    let data = std::fs::read(input)?;
    let o = ogg::read(&data).map_err(anyhow::Error::msg)?;
    let mut dec = opus::Decoder::new(u32::from(o.channels)).map_err(anyhow::Error::msg)?;
    let mut pcm = Vec::new();
    let mut bad = 0;
    for p in &o.packets {
        if dec.decode(p, &mut pcm).is_err() {
            bad += 1;
        }
    }
    let skip = (usize::from(o.pre_skip) * usize::from(o.channels)).min(pcm.len());
    let pcm = &pcm[skip..];
    let frames = (pcm.len() / usize::from(o.channels)) as u32;
    let mut b = ogg::wav_header(u16::from(o.channels), RATE, frames);
    b.extend(pcm.iter().flat_map(|v| v.to_le_bytes()));
    std::fs::write(out, b)?;
    let (peak, rms, clipped) = levels(pcm);
    println!(
        "{} packets ({bad} undecodable), {:.2} s, {} ch: peak {peak:.1} dBFS, RMS {rms:.1} dBFS, {clipped} clipped samples; wrote {}",
        o.packets.len(),
        f64::from(frames) / f64::from(RATE),
        o.channels,
        out.display()
    );
    Ok(())
}

#[cfg(test)]
mod tests;
