// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Ahmet OZER

//! The microphone's player: one thread that decodes the viewer's Opus packets, keeps them in
//! the jitter buffer ([`super::playout`]) and writes PCM to a sound card's playback device (the
//! USB gadget's UAC2 card, so the target sees a microphone).
//!
//! The device is opened with the first packet and closed again after [`IDLE`] without one
//! (the gadget then sends silence to the host by itself). About two 10 ms periods are kept in
//! the device; the rest of the latency is the jitter buffer's target.

use super::playout::{Place, Playout, Sequencer, RATE};
use crate::audio::alsa::{AlsaPlayback, PlaybackError};
use crate::audio::opus::Decoder;
use serde::Serialize;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError, SyncSender, TrySendError};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// No packet for this long (and the buffer played out): the device is closed.
pub const IDLE: Duration = Duration::from_secs(1);
/// Packets waiting for the player thread at most (1.3 s of 20 ms packets).
const QUEUE: usize = 64;
/// Statistics are logged this often while the microphone is in use.
const LOG_EVERY: Duration = Duration::from_secs(10);
/// A device that cannot be opened is tried again after this long.
const RETRY: Duration = Duration::from_secs(1);
/// A packet after a gap this long: the sender had paused (the empty buffer meanwhile was no
/// underrun).
const STREAM_PAUSE: Duration = Duration::from_millis(200);
/// Nothing taken from the device for this long while data waits: the host is not reading.
const HOST_SILENT: Duration = Duration::from_millis(300);

/// One Opus packet of the viewer's microphone.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MicPacket {
    /// RTP sequence number (low 16 bits).
    pub seq: u16,
    /// RTP timestamp, 48 kHz.
    pub ts: u32,
    pub data: Vec<u8>,
}

/// Why a sink write failed.
#[derive(Debug)]
pub enum SinkError {
    /// The device ran dry and was restarted.
    Xrun,
    Gone(String),
}

impl From<PlaybackError> for SinkError {
    fn from(e: PlaybackError) -> Self {
        match e {
            PlaybackError::Xrun => SinkError::Xrun,
            PlaybackError::Gone(m) => SinkError::Gone(m),
        }
    }
}

/// Where the PCM goes: a playback device, or a stand-in in tests.
pub trait PcmSink: Send {
    fn describe(&self) -> String;
    /// Frames per period.
    fn period(&self) -> usize;
    /// Frames written and not played yet.
    fn queued(&mut self) -> Result<usize, SinkError>;
    /// Write mono samples; the number taken.
    fn write(&mut self, mono: &[i16]) -> Result<usize, SinkError>;
}

impl PcmSink for AlsaPlayback {
    fn describe(&self) -> String {
        let f = self.format();
        format!(
            "{} ({} ch, {} frame periods)",
            self.path().display(),
            f.channels,
            f.period_frames
        )
    }
    fn period(&self) -> usize {
        self.format().period_frames as usize
    }
    fn queued(&mut self) -> Result<usize, SinkError> {
        Ok(self.delay()? as usize)
    }
    fn write(&mut self, mono: &[i16]) -> Result<usize, SinkError> {
        Ok(AlsaPlayback::write(self, mono)?)
    }
}

/// The time a [`NullSink`] plays by: real time ([`RealClock`]), or a test's simulated time.
pub trait CardClock: Send {
    /// The first write: the card starts.
    fn start(&mut self);
    /// Seconds since the card started; `None` before the first write.
    fn elapsed(&self) -> Option<f64>;
    /// Frames in the card after each write and each look (written and not played yet,
    /// negative when it ran dry). Real time ignores it; a simulated host watches it.
    fn filled(&mut self, _frames: f64) {}
}

/// Real time, from the first write.
#[derive(Default)]
pub struct RealClock(Option<Instant>);

impl CardClock for RealClock {
    fn start(&mut self) {
        self.0.get_or_insert_with(Instant::now);
    }
    fn elapsed(&self) -> Option<f64> {
        self.0.map(|s| s.elapsed().as_secs_f64())
    }
}

/// `microphone.device = "null"`: a sound card that plays nothing, in real time, at 48 kHz
/// times `1 + ppm / 1e6` (a host clock that differs). For tests and trying the path on a
/// machine without a gadget. Tests can give it a simulated clock instead (`mic::sim`).
pub struct NullSink<C: CardClock = RealClock> {
    /// The clock starts with the first write.
    clock: C,
    /// Frames handed in since the start plus those skipped over by underruns.
    written: f64,
    rate: f64,
    pub xruns: u64,
}

impl NullSink {
    pub fn new(ppm: f64) -> Self {
        Self::with_clock(ppm, RealClock::default())
    }
}

impl<C: CardClock> NullSink<C> {
    pub fn with_clock(ppm: f64, clock: C) -> Self {
        Self {
            clock,
            written: 0.0,
            rate: f64::from(RATE) * (1.0 + ppm / 1e6),
            xruns: 0,
        }
    }
    fn consumed(&self) -> f64 {
        self.clock.elapsed().map_or(0.0, |e| e * self.rate)
    }
}

impl<C: CardClock> PcmSink for NullSink<C> {
    fn describe(&self) -> String {
        "null (plays nothing)".into()
    }
    fn period(&self) -> usize {
        RATE as usize / 100
    }
    fn queued(&mut self) -> Result<usize, SinkError> {
        let c = self.consumed();
        self.clock.filled(self.written - c);
        if c > self.written + 1.0 {
            // Ran dry: like a card, it starts again from the next write.
            self.written = c;
            self.xruns += 1;
            return Err(SinkError::Xrun);
        }
        Ok((self.written - c).max(0.0) as usize)
    }
    fn write(&mut self, mono: &[i16]) -> Result<usize, SinkError> {
        self.clock.start();
        let c = self.consumed();
        if c > self.written {
            self.written = c;
        }
        self.written += mono.len() as f64;
        self.clock.filled(self.written - c);
        Ok(mono.len())
    }
}

/// Opens the sink when a stream starts (the device is looked up again each time).
pub type Opener = Box<dyn Fn() -> Result<Box<dyn PcmSink>, String> + Send>;

/// The playback device for `microphone.device`, opened when the stream starts.
pub fn opener(setting: &str) -> Opener {
    let setting = setting.trim().to_owned();
    if setting.eq_ignore_ascii_case("null") {
        return Box::new(|| Ok(Box::new(NullSink::new(0.0)) as Box<dyn PcmSink>));
    }
    Box::new(move || {
        let path = find_device(&setting, Path::new("/"))?;
        let p = AlsaPlayback::open(&path, RATE)?;
        Ok(Box::new(p) as Box<dyn PcmSink>)
    })
}

/// Id prefix of the sound card a UAC2 gadget function makes (`UAC2Gadget`, `UAC2Gadget_1`).
pub const GADGET_CARD: &str = "UAC2Gadget";

fn card_ids(root: &Path) -> Vec<(u32, String)> {
    let mut v: Vec<(u32, String)> = std::fs::read_dir(root.join("sys/class/sound"))
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| {
            let n = e.file_name().to_str()?.strip_prefix("card")?.parse().ok()?;
            let id = std::fs::read_to_string(e.path().join("id")).ok()?;
            Some((n, id.trim().to_owned()))
        })
        .collect();
    v.sort();
    v
}

fn first_playback(root: &Path, card: u32) -> Option<PathBuf> {
    let mut v: Vec<(u32, String)> = std::fs::read_dir(root.join("sys/class/sound"))
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| {
            let n = e.file_name().to_str()?.to_owned();
            let (c, d, cap) = crate::audio::device::parse_pcm_name(&n)?;
            (c == card && !cap).then_some((d, n))
        })
        .collect();
    v.sort();
    v.first().map(|(_, n)| Path::new("/dev/snd").join(n))
}

/// Resolve `microphone.device` below `root` (`/` on a device):
/// - `"auto"`: the USB gadget's UAC2 card (id `UAC2Gadget…`), its first playback device;
/// - a path (`/dev/snd/pcmC1D0p`);
/// - `"hw:N"` / `"hw:N,D"`;
/// - a card id (`/sys/class/sound/cardN/id`, case ignored).
pub fn find_device(setting: &str, root: &Path) -> Result<PathBuf, String> {
    let s = setting.trim();
    if s.starts_with('/') {
        return Ok(PathBuf::from(s));
    }
    if let Some(hw) = s.strip_prefix("hw:") {
        let (c, d) = hw.split_once(',').unwrap_or((hw, ""));
        let c: u32 = c.parse().map_err(|_| format!("bad card number in {s:?}"))?;
        if d.is_empty() {
            return first_playback(root, c)
                .ok_or_else(|| format!("{s}: card {c} has no playback device"));
        }
        let d: u32 = d
            .parse()
            .map_err(|_| format!("bad device number in {s:?}"))?;
        return Ok(PathBuf::from(format!("/dev/snd/pcmC{c}D{d}p")));
    }
    let cards = card_ids(root);
    let card = if crate::audio::device::is_auto(s) {
        cards
            .iter()
            .find(|(_, id)| id.starts_with(GADGET_CARD))
            .ok_or_else(|| {
                "auto: no USB gadget sound card (UAC2Gadget) on this host: the gadget has no \
                 microphone function"
                    .to_owned()
            })?
    } else {
        cards
            .iter()
            .find(|(_, id)| id.eq_ignore_ascii_case(s))
            .ok_or_else(|| format!("no sound card with id {s:?}"))?
    };
    first_playback(root, card.0)
        .ok_or_else(|| format!("card {} {:?} has no playback device", card.0, card.1))
}

/// The player's state and counters (`GET /api/mic`, the helper's `health`).
#[derive(Debug, Clone, Default, PartialEq, Serialize, serde::Deserialize)]
pub struct PlayoutStatus {
    /// `idle` (device closed), `buffering`, `playing`, `error`.
    pub state: String,
    pub device: Option<String>,
    pub error: Option<String>,
    /// The latency aimed at: jitter buffer plus the device's two periods, ms.
    pub target_ms: f64,
    /// The host takes samples from the device (it records from the microphone).
    pub host_reading: bool,
    pub packets: u64,
    /// Packets lost on the way and made up by the decoder.
    pub concealed: u64,
    /// Packets that came after their time (dropped).
    pub late: u64,
    /// Jumps in the stream (the browser paused sending).
    pub restarts: u64,
    pub decode_errors: u64,
    /// Packets dropped because the player thread was behind.
    pub queue_full: u64,
    /// Periods without samples while playing (silence was played).
    pub underruns: u64,
    /// The device ran dry (should stay 0: silence is written instead).
    pub xruns: u64,
    /// Samples dropped and repeated to follow the clock difference.
    pub drift_dropped: u64,
    pub drift_inserted: u64,
    /// Clock difference the correction followed over the last window, ppm (+: the browser is
    /// faster than the USB host).
    pub drift_ppm: f64,
    /// Audio thrown away because far too much had piled up, ms.
    pub overflow_ms: f64,
    /// Time from a sample's arrival to the host taking it (jitter buffer plus device), over
    /// the last window, ms.
    pub latency_ms_p50: Option<f64>,
    pub latency_ms_max: Option<f64>,
    /// Loudest sample played over the last window, dBFS.
    pub peak_dbfs: Option<f64>,
}

enum Msg {
    Packet(MicPacket),
}

/// The running player. Dropping it stops the thread.
pub struct Player {
    /// `None` only while dropping.
    tx: Option<SyncSender<Msg>>,
    /// Set when the player is dropped: the thread ends at its next look, whatever is queued.
    stop: Arc<AtomicBool>,
    status: Arc<Mutex<PlayoutStatus>>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Drop for Player {
    fn drop(&mut self) {
        // The flag, then the sender: with a full queue a `Stop` message would not fit, and the
        // thread would wait for it forever. Without a sender its `recv` ends at once.
        self.stop.store(true, Ordering::Release);
        self.tx.take();
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

impl Player {
    /// Start the thread; `latency_ms` is the target from arrival to the host.
    pub fn start(open: Opener, latency_ms: u32) -> std::io::Result<Self> {
        let (tx, rx) = mpsc::sync_channel(QUEUE);
        let stop = Arc::new(AtomicBool::new(false));
        let status = Arc::new(Mutex::new(PlayoutStatus {
            state: "idle".into(),
            target_ms: f64::from(latency_ms),
            ..Default::default()
        }));
        let (st, stop2) = (status.clone(), stop.clone());
        let thread = std::thread::Builder::new()
            .name("mic".into())
            .spawn(move || run(rx, open, latency_ms, st, &stop2))?;
        Ok(Self {
            tx: Some(tx),
            stop,
            status,
            thread: Some(thread),
        })
    }

    /// Hand over a packet; never waits (dropped and counted when the thread is behind).
    pub fn push(&self, p: MicPacket) {
        let Some(tx) = &self.tx else { return };
        if let Err(TrySendError::Full(_)) = tx.try_send(Msg::Packet(p)) {
            self.lock().queue_full += 1;
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, PlayoutStatus> {
        self.status.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn status(&self) -> PlayoutStatus {
        self.lock().clone()
    }
}

/// Per-window figures for the log line and the status.
#[derive(Default)]
struct Window {
    latency: Vec<f64>,
    peak: i32,
    packets: u64,
    concealed: u64,
    late: u64,
    underruns: u64,
    played: u64,
    drift: i64,
}

fn dbfs(peak: i32) -> Option<f64> {
    (peak > 0).then(|| (20.0 * (f64::from(peak) / 32768.0).log10() * 10.0).round() / 10.0)
}

fn lock(m: &Mutex<PlayoutStatus>) -> std::sync::MutexGuard<'_, PlayoutStatus> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

struct Run {
    status: Arc<Mutex<PlayoutStatus>>,
    seq: Sequencer,
    play: Playout,
    dec: Option<Decoder>,
    pcm: Vec<i16>,
    win: Window,
}

impl Run {
    fn st(&self) -> std::sync::MutexGuard<'_, PlayoutStatus> {
        self.status.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn packet(&mut self, p: MicPacket) {
        lock(&self.status).packets += 1;
        self.win.packets += 1;
        let Some(dec) = self.dec.as_mut() else {
            return;
        };
        let place = self.seq.place(p.seq, p.ts);
        self.pcm.clear();
        match place {
            Place::Late => {
                lock(&self.status).late += 1;
                self.win.late += 1;
                return;
            }
            Place::AfterGap(n) => {
                let n = n as usize / 120 * 120;
                if n > 0 && dec.conceal(n, &mut self.pcm).is_ok() {
                    let lost = n.div_ceil(960) as u64;
                    lock(&self.status).concealed += lost;
                    self.win.concealed += lost;
                }
            }
            Place::Restart => lock(&self.status).restarts += 1,
            Place::Next => {}
        }
        let at = self.pcm.len();
        match dec.decode(&p.data, &mut self.pcm) {
            Ok(n) => self.seq.played(p.seq, p.ts, n as u32),
            Err(_) => {
                self.pcm.truncate(at);
                lock(&self.status).decode_errors += 1;
            }
        }
        self.play.push(&self.pcm);
    }

    fn publish_counts(&mut self) {
        let c = self.play.counts;
        let mut s = self.status.lock().unwrap_or_else(|e| e.into_inner());
        s.underruns = c.underruns;
        s.drift_dropped = c.drift_dropped;
        s.drift_inserted = c.drift_inserted;
        s.overflow_ms = c.overflow_dropped as f64 * 1000.0 / f64::from(RATE);
        s.state = if self.play.playing() {
            "playing"
        } else {
            "buffering"
        }
        .into();
    }

    /// Close the window: status figures and one log line.
    fn window(&mut self, device: &str, before: super::playout::Counts) {
        let c = self.play.counts;
        self.win.underruns = c.underruns - before.underruns;
        self.win.played = c.played - before.played;
        self.win.drift = (c.drift_dropped - before.drift_dropped) as i64
            - (c.drift_inserted - before.drift_inserted) as i64;
        let w = std::mem::take(&mut self.win);
        let mut l = w.latency.clone();
        l.sort_by(f64::total_cmp);
        let p50 = (!l.is_empty()).then(|| (l[l.len() / 2] * 10.0).round() / 10.0);
        let max = l.last().map(|m| (m * 10.0).round() / 10.0);
        let ppm = if w.played > 0 {
            (w.drift as f64 * 1e6 / w.played as f64).round()
        } else {
            0.0
        };
        let host = {
            let mut s = self.st();
            s.latency_ms_p50 = p50;
            s.latency_ms_max = max;
            s.peak_dbfs = dbfs(w.peak);
            s.drift_ppm = ppm;
            s.host_reading
        };
        if w.packets > 0 || w.played > 0 {
            tracing::info!(
                "mic: last {} s: {} packets, {} concealed, {} late; latency median {} / max {} \
                 ms; {} underruns; drift {ppm:+} ppm; peak {} dBFS; {}{}",
                LOG_EVERY.as_secs(),
                w.packets,
                w.concealed,
                w.late,
                p50.map_or("-".into(), |v| format!("{v:.1}")),
                max.map_or("-".into(), |v| format!("{v:.1}")),
                w.underruns,
                dbfs(w.peak).map_or("-inf".into(), |v| format!("{v:.1}")),
                device,
                if host {
                    ""
                } else {
                    " (the host is not reading the microphone)"
                }
            );
        }
    }
}

/// Write `buf[*off..]` until the device has taken all of it, or it is full (a write takes
/// nothing: the rest waits for the next turn, `*off` says where it starts), or it fails. A short
/// write is not the end of the period: the rest goes in the next write. The frames taken.
fn write_rest(sink: &mut dyn PcmSink, buf: &[i16], off: &mut usize) -> Result<usize, SinkError> {
    let mut taken = 0;
    while *off < buf.len() {
        let n = sink.write(&buf[*off..])?.min(buf.len() - *off);
        if n == 0 {
            break;
        }
        *off += n;
        taken += n;
    }
    Ok(taken)
}

fn run(
    rx: mpsc::Receiver<Msg>,
    open: Opener,
    latency_ms: u32,
    status: Arc<Mutex<PlayoutStatus>>,
    stop: &AtomicBool,
) {
    let mut r = Run {
        status,
        seq: Sequencer::default(),
        // Two periods sit in the device; the rest is the jitter buffer.
        play: Playout::new(0, 0),
        dec: None,
        pcm: Vec::with_capacity(5760),
        win: Window::default(),
    };
    let mut out: Vec<i16> = Vec::with_capacity(1024);
    loop {
        let first = match rx.recv() {
            Ok(Msg::Packet(p)) => p,
            Err(_) => return,
        };
        if stop.load(Ordering::Acquire) {
            return;
        }
        let mut sink = match open() {
            Ok(s) => s,
            Err(e) => {
                {
                    let mut s = r.st();
                    if s.error.as_deref() != Some(&e) {
                        tracing::warn!("mic: cannot open the playback device: {e}");
                    }
                    s.state = "error".into();
                    s.error = Some(e);
                    s.packets += 1;
                }
                // Drop what comes meanwhile, then try again with the next packet.
                let until = Instant::now() + RETRY;
                while let Some(left) = until.checked_duration_since(Instant::now()) {
                    match rx.recv_timeout(left) {
                        Ok(Msg::Packet(_)) if !stop.load(Ordering::Acquire) => r.st().packets += 1,
                        Ok(_) | Err(RecvTimeoutError::Disconnected) => return,
                        Err(RecvTimeoutError::Timeout) => break,
                    }
                }
                continue;
            }
        };
        let period = sink.period().max(48);
        let device_target = 2 * period;
        let jitter = (latency_ms as usize * RATE as usize / 1000).saturating_sub(device_target);
        r.play = Playout::new(jitter.max(period), RATE as usize / 10);
        r.play.counts = Default::default();
        r.seq.reset();
        r.dec = match Decoder::new(1) {
            Ok(d) => Some(d),
            Err(e) => {
                tracing::error!("mic: {e}");
                return;
            }
        };
        let device = sink.describe();
        tracing::info!(
            "mic: playing into {device}; latency target {latency_ms} ms ({} ms jitter buffer)",
            r.play.target() * 1000 / RATE as usize
        );
        {
            let mut s = r.st();
            s.device = Some(device.clone());
            s.error = None;
            s.state = "buffering".into();
            s.host_reading = true;
        }
        r.packet(first);
        let mut last_packet = Instant::now();
        let mut last_log = Instant::now();
        let mut counts_at_log = r.play.counts;
        let mut last_queued = 0usize;
        let mut last_taken = Instant::now();
        let mut dry_since: Option<Instant> = None;
        // Where the device's last short write stopped in `out` (all of it taken: `out.len()`).
        out.clear();
        let mut off = 0usize;
        let why = 'stream: loop {
            if stop.load(Ordering::Acquire) {
                return;
            }
            // Keep about two periods in the device.
            let mut queued = match sink.queued() {
                Ok(q) => q,
                Err(SinkError::Xrun) => {
                    r.st().xruns += 1;
                    0
                }
                Err(SinkError::Gone(e)) => break 'stream Some(e),
            };
            if queued < last_queued || queued == 0 {
                last_taken = Instant::now();
            }
            let reading = last_taken.elapsed() < HOST_SILENT;
            {
                let mut s = r.st();
                if s.host_reading != reading {
                    tracing::info!(
                        "mic: the host {} the microphone",
                        if reading { "reads" } else { "does not read" }
                    );
                    s.host_reading = reading;
                }
            }
            // The rest of a period the device did not take goes first (dropping it would cut a
            // hole into the audio).
            if off < out.len() {
                match write_rest(&mut *sink, &out, &mut off) {
                    Ok(n) => queued += n,
                    Err(SinkError::Xrun) => {
                        r.st().xruns += 1;
                        off = out.len();
                    }
                    Err(SinkError::Gone(e)) => break 'stream Some(e),
                }
            }
            while off >= out.len() && queued + period <= device_target {
                let under = r.play.counts.underruns;
                r.play.period(period, &mut out);
                if r.play.counts.underruns > under {
                    // Counted only when the stream goes on soon (a late packet), not when it
                    // paused or ended (mic off).
                    r.play.counts.underruns = under;
                    dry_since.get_or_insert_with(Instant::now);
                }
                if !r.play.playing() || out.iter().all(|&s| s == 0) {
                    // Silence or buffering: no latency sample.
                } else {
                    let ms = (r.play.level() + queued + period) as f64 * 1000.0 / f64::from(RATE);
                    r.win.latency.push(ms);
                }
                if let Some(p) = out.iter().map(|s| i32::from(*s).abs()).max() {
                    r.win.peak = r.win.peak.max(p);
                }
                off = 0;
                match write_rest(&mut *sink, &out, &mut off) {
                    Ok(n) => queued += n,
                    Err(SinkError::Xrun) => {
                        r.st().xruns += 1;
                        off = out.len();
                        break;
                    }
                    Err(SinkError::Gone(e)) => break 'stream Some(e),
                }
            }
            last_queued = queued;
            r.publish_counts();
            if last_log.elapsed() >= LOG_EVERY {
                r.window(&device, counts_at_log);
                counts_at_log = r.play.counts;
                last_log = Instant::now();
            }
            // After a second without packets whatever was waiting has been played (the
            // target is well below that); a rest below the prebuffer target is dropped.
            if last_packet.elapsed() >= IDLE {
                break 'stream None;
            }
            // Sleep until the device has room for a period, or a packet comes.
            let wait_frames = (queued + period)
                .saturating_sub(device_target)
                .max(period / 4);
            let wait = Duration::from_micros(wait_frames as u64 * 1_000_000 / u64::from(RATE));
            match rx.recv_timeout(wait) {
                Ok(Msg::Packet(p)) => {
                    if dry_since.take().is_some() && last_packet.elapsed() < STREAM_PAUSE {
                        r.play.counts.underruns += 1;
                    }
                    r.packet(p);
                    last_packet = Instant::now();
                    while let Ok(Msg::Packet(p)) = rx.try_recv() {
                        if stop.load(Ordering::Acquire) {
                            return;
                        }
                        r.packet(p);
                    }
                }
                Err(RecvTimeoutError::Disconnected) => return,
                Err(RecvTimeoutError::Timeout) => {}
            }
        };
        r.window(&device, counts_at_log);
        drop(sink);
        let mut s = r.st();
        match why {
            Some(e) => {
                tracing::warn!("mic: playback device failed: {e}");
                s.state = "error".into();
                s.error = Some(e);
            }
            None => {
                tracing::info!("mic: stream ended; device closed");
                s.state = "idle".into();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Opus loopback: a -20 dBFS 1 kHz tone, encoded in 20 ms packets as a browser sends
    /// them, in real time with up to 15 ms of jitter, one packet lost and one duplicated,
    /// into the player with a null card whose clock runs 300 ppm slow.
    #[test]
    fn opus_loopback_plays_with_bounded_latency() {
        let open: Opener = Box::new(|| Ok(Box::new(NullSink::new(-300.0)) as Box<dyn PcmSink>));
        let pl = Player::start(open, 50).unwrap();
        let mut enc = crate::audio::opus::Encoder::new(1, 48, 5).unwrap();
        let mut buf = vec![0u8; 1500];
        let t0 = Instant::now();
        let n = 150u32; // 3 s
        for i in 0..n {
            let pcm: Vec<i16> = (0..960)
                .map(|k| {
                    let t = f64::from(i * 960 + k) / 48_000.0;
                    (3277.0 * (2.0 * std::f64::consts::PI * 1000.0 * t).sin()) as i16
                })
                .collect();
            let len = enc.encode(&pcm, &mut buf).unwrap();
            // Due at i * 20 ms plus a pseudo-random 0..15 ms.
            let due = Duration::from_millis(u64::from(i) * 20 + u64::from((i * 7919) % 16));
            if let Some(d) = due.checked_sub(t0.elapsed()) {
                std::thread::sleep(d);
            }
            let p = MicPacket {
                seq: i as u16,
                ts: 1_000_000 + i * 960,
                data: buf[..len].to_vec(),
            };
            if i == 70 {
                continue; // lost
            }
            if i == 90 {
                pl.push(p.clone()); // duplicated: the second is late
            }
            pl.push(p);
        }
        // The stream ends: the device closes after IDLE and the last window is published.
        std::thread::sleep(IDLE + Duration::from_millis(300));
        let s = pl.status();
        println!("{s:?}");
        assert_eq!(s.state, "idle");
        assert_eq!(s.packets, u64::from(n));
        assert_eq!((s.concealed, s.late, s.restarts), (1, 1, 0));
        // The lost packet may leave the 30 ms jitter buffer dry once (a 40 ms hole plus
        // jitter); nothing else may.
        assert!(s.underruns <= 1, "{} underruns", s.underruns);
        assert_eq!((s.xruns, s.queue_full), (0, 0));
        assert_eq!(s.overflow_ms, 0.0);
        let p50 = s.latency_ms_p50.unwrap();
        let max = s.latency_ms_max.unwrap();
        assert!((35.0..=65.0).contains(&p50), "median latency {p50} ms");
        assert!(max <= 80.0, "max latency {max} ms");
        let peak = s.peak_dbfs.unwrap();
        assert!((-23.0..=-17.0).contains(&peak), "peak {peak} dBFS");
    }

    /// A sink that takes at most `cap` frames per write (as a non-blocking ALSA device near
    /// full does), and nothing every third call.
    struct ShortSink {
        inner: NullSink,
        cap: usize,
        calls: u64,
    }

    impl PcmSink for ShortSink {
        fn describe(&self) -> String {
            "short writes".into()
        }
        fn period(&self) -> usize {
            self.inner.period()
        }
        fn queued(&mut self) -> Result<usize, SinkError> {
            self.inner.queued()
        }
        fn write(&mut self, mono: &[i16]) -> Result<usize, SinkError> {
            self.calls += 1;
            if self.calls.is_multiple_of(3) {
                return Ok(0);
            }
            let n = mono.len().min(self.cap);
            self.inner.write(&mono[..n])
        }
    }

    #[test]
    fn write_rest_keeps_what_the_device_did_not_take() {
        let mut sink = ShortSink {
            inner: NullSink::new(0.0),
            cap: 100,
            calls: 0,
        };
        let buf = vec![1i16; 480];
        let mut off = 0;
        // 100 + 100, then the device takes nothing: the rest waits.
        assert_eq!(write_rest(&mut sink, &buf, &mut off).unwrap(), 200);
        assert_eq!(off, 200);
        assert_eq!(write_rest(&mut sink, &buf, &mut off).unwrap(), 200);
        assert_eq!(write_rest(&mut sink, &buf, &mut off).unwrap(), 80);
        assert_eq!(off, 480);
        assert_eq!(write_rest(&mut sink, &buf, &mut off).unwrap(), 0);
    }

    /// Short writes lose nothing: a device that takes at most 100 frames per write (of 480 a
    /// period) still gets every sample in time, so it never runs dry.
    #[test]
    fn short_writes_do_not_drop_the_rest_of_the_period() {
        let open: Opener = Box::new(|| {
            Ok(Box::new(ShortSink {
                inner: NullSink::new(0.0),
                cap: 100,
                calls: 0,
            }) as Box<dyn PcmSink>)
        });
        let pl = Player::start(open, 50).unwrap();
        let mut enc = crate::audio::opus::Encoder::new(1, 48, 5).unwrap();
        let mut buf = vec![0u8; 1500];
        let t0 = Instant::now();
        for i in 0..75u32 {
            let pcm: Vec<i16> = (0..960)
                .map(|k| {
                    let t = f64::from(i * 960 + k) / 48_000.0;
                    (3277.0 * (2.0 * std::f64::consts::PI * 1000.0 * t).sin()) as i16
                })
                .collect();
            let len = enc.encode(&pcm, &mut buf).unwrap();
            if let Some(d) = Duration::from_millis(u64::from(i) * 20).checked_sub(t0.elapsed()) {
                std::thread::sleep(d);
            }
            pl.push(MicPacket {
                seq: i as u16,
                ts: i * 960,
                data: buf[..len].to_vec(),
            });
        }
        std::thread::sleep(Duration::from_millis(100));
        let s = pl.status();
        println!("{s:?}");
        assert_eq!(s.packets, 75);
        assert_eq!((s.xruns, s.underruns), (0, 0), "{s:?}");
    }

    /// Dropping the player ends its thread even with the packet queue full (a `Stop` message
    /// would not fit).
    #[test]
    fn drop_with_a_full_queue_does_not_hang() {
        // The device takes a while to open: meanwhile the queue fills.
        let open: Opener = Box::new(|| {
            std::thread::sleep(Duration::from_millis(300));
            Ok(Box::new(NullSink::new(0.0)) as Box<dyn PcmSink>)
        });
        let pl = Player::start(open, 50).unwrap();
        let p = MicPacket {
            seq: 0,
            ts: 0,
            data: vec![0xF8, 0xFF, 0xFE],
        };
        for _ in 0..QUEUE + 20 {
            pl.push(p.clone());
        }
        assert!(pl.status().queue_full > 0, "the queue is full");
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            drop(pl);
            let _ = tx.send(());
        });
        assert!(
            rx.recv_timeout(Duration::from_secs(3)).is_ok(),
            "drop did not return"
        );
    }

    #[test]
    fn finds_the_gadget_card_and_explicit_devices() {
        let d = tempfile::tempdir().unwrap();
        let root = d.path();
        let s = root.join("sys/class/sound");
        for (dir, id) in [("card0", "Headphones"), ("card2", "UAC2Gadget")] {
            std::fs::create_dir_all(s.join(dir)).unwrap();
            std::fs::write(s.join(dir).join("id"), format!("{id}\n")).unwrap();
        }
        for n in ["pcmC0D0p", "pcmC2D0c", "pcmC2D0p"] {
            std::fs::create_dir_all(s.join(n)).unwrap();
        }
        assert_eq!(
            find_device("auto", root).unwrap(),
            Path::new("/dev/snd/pcmC2D0p")
        );
        assert_eq!(
            find_device("headphones", root).unwrap(),
            Path::new("/dev/snd/pcmC0D0p")
        );
        assert_eq!(
            find_device("hw:0", root).unwrap(),
            Path::new("/dev/snd/pcmC0D0p")
        );
        assert_eq!(
            find_device("hw:3,1", root).unwrap(),
            Path::new("/dev/snd/pcmC3D1p")
        );
        assert_eq!(
            find_device("/dev/snd/pcmC9D0p", root).unwrap(),
            Path::new("/dev/snd/pcmC9D0p")
        );
        assert!(find_device("nope", root).is_err());
        std::fs::remove_dir_all(s.join("card2")).unwrap();
        let e = find_device("auto", root).unwrap_err();
        assert!(e.contains("UAC2Gadget"), "{e}");
    }
}
