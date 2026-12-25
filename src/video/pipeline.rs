// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Ahmet OZER

//! Source thread -> single-frame slot -> encoder thread -> broadcast channel.
//!
//! The slot holds at most one raw frame; a newer frame replaces an older one
//! that the encoder has not picked up yet (counted as dropped). Threads run
//! only while at least one [`Subscription`] or [`JpegSubscription`] exists.
//!
//! MJPEG passthrough: a source with JPEG frames publishes them to a
//! [`JpegTap`] before decoding. While only [`JpegSubscription`]s exist the
//! source does not decode and no frame reaches the encoder (H.264 viewers
//! are what `want_raw` counts).
//!
//! An encoder error does not stop the pipeline: it is logged (ERROR, once per
//! failure), shown in [`Stats::encoder_error`] (and so in the control "video"
//! message), and the encoder is tried again after a back-off
//! ([`PipelineConfig::encoder_backoff_ms`]: 1 s, 2 s, 5 s, 10 s, then every
//! 30 s). Capture keeps running meanwhile, so the signal state and MJPEG
//! viewers are unaffected, and frames that arrive during the wait are
//! discarded. Until 4dcf9de an encoder error stopped both threads for good
//! while the viewers stayed subscribed: sessions with no frames and no
//! reason given.

use super::capture::CaptureControl;
use super::jpeg_tap::{Availability, JpegFrame, JpegTap};
use super::quality::QualityControl;
use super::types::*;
use bytes::Bytes;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};
use tokio::sync::broadcast;

const WINDOW: Duration = Duration::from_secs(1);
const POLL: Duration = Duration::from_millis(50);
/// With `drop_same_frames`, an unchanged picture is still encoded this often,
/// so a browser sees the stream is alive (and its jitter buffer keeps going).
pub const KEEPALIVE: Duration = Duration::from_secs(1);

#[derive(Debug, Clone, Copy)]
pub struct PipelineConfig {
    pub bitrate_kbps: u32,
    /// 0 = unlimited.
    pub fps_limit: u32,
    /// Keyframe interval in frames, 0 = only on request.
    pub gop: u32,
    /// Capacity of the broadcast channel (frames a slow subscriber may lag).
    pub channel_capacity: usize,
    /// Skip raw frames byte-identical to the last encoded one (but encode
    /// one per [`KEEPALIVE`], and whenever a keyframe is wanted).
    pub drop_same_frames: bool,
    /// Waits before retrying a failed encoder, ms; the last repeats.
    pub encoder_backoff_ms: [u64; 5],
}

/// 1 s, 2 s, 5 s, 10 s, then every 30 s.
pub const ENCODER_BACKOFF_MS: [u64; 5] = [1_000, 2_000, 5_000, 10_000, 30_000];

/// The wait after the `n`th failure in a row (1-based).
pub fn encoder_backoff(steps: &[u64; 5], n: u64) -> Duration {
    let i = usize::try_from(n.saturating_sub(1)).unwrap_or(usize::MAX);
    Duration::from_millis(steps[i.min(steps.len() - 1)])
}

impl Default for PipelineConfig {
    fn default() -> Self {
        Self {
            bitrate_kbps: 4000,
            fps_limit: 0,
            gop: 60,
            channel_capacity: 8,
            drop_same_frames: false,
            encoder_backoff_ms: ENCODER_BACKOFF_MS,
        }
    }
}

/// Snapshot of the counters. Rates are over the last second.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Stats {
    pub fps_in: f32,
    pub fps_out: f32,
    /// Raw frames replaced in the slot before the encoder took them.
    pub dropped: u64,
    /// Raw frames skipped by the fps limit (not counted as dropped).
    pub limited: u64,
    /// Raw frames not encoded because they equal the previous one.
    pub same_skipped: u64,
    pub frames_in: u64,
    pub frames_out: u64,
    pub bitrate_kbps: f32,
    /// Time of the most recent encode call, ms (kept while idle: an old value, see
    /// `last_encode_age_ms`).
    pub encode_ms_last: f32,
    /// Mean encode time over the last [`ENCODE_WINDOW`] (10 s); 0 when the encoder did
    /// not run in that window. Not a lifetime average: it follows the current resolution.
    pub encode_ms_avg: f32,
    /// The encoder is encoding now: H.264 viewers are connected, the pipeline runs and a
    /// frame was encoded within [`ACTIVE_WITHIN`]. False in MJPEG passthrough.
    pub encoder_active: bool,
    /// Milliseconds since the encoder last produced a frame, `None` if it never did in
    /// this process. The `encoder`, level and size figures are the ones of that time.
    pub last_encode_age_ms: Option<u64>,
    /// Capture to encoded frame (source wait, MJPEG decode, slot, encode),
    /// median and maximum over the last second, ms.
    pub capture_to_encoded_ms_median: Option<f32>,
    pub capture_to_encoded_ms_max: Option<f32>,
    pub signal: Option<Signal>,
    pub running: bool,
    /// Holders of a [`Subscription`] (H.264) and of a [`JpegSubscription`].
    pub h264_viewers: usize,
    pub mjpeg_viewers: usize,
    pub last_error: Option<String>,
    /// Why the encoder is not producing frames (it failed to start or
    /// failed while running and is waiting to be retried); `None` once it
    /// produces frames again. Kept across pipeline restarts until then.
    pub encoder_error: Option<String>,
    /// Encoder failures since the process started.
    pub encoder_failures: u64,
    /// Time until the next encoder attempt, while one is pending.
    pub encoder_retry_in_ms: Option<u64>,
    /// [`Encoder::note`] (e.g. a hardware level fallback).
    pub encoder_note: Option<String>,
    /// [`Encoder::describe`]: which encoder runs, e.g. "hardware (/dev/video11)".
    pub encoder: Option<String>,
    /// How long the captured picture has been byte-identical, ms, while raw
    /// frames reach the encoder (H.264 viewers); `None` otherwise. Counted
    /// from the first frame of this capture run at most.
    pub picture_unchanged_ms: Option<u64>,
}

/// Frames older than this mean the source is not delivering: no
/// "unchanged for" figure then (the signal state says what is wrong).
const FRESH_US: u64 = 2_000_000;

/// Window of the encode time figure, like the capture lines of the log.
pub const ENCODE_WINDOW: Duration = Duration::from_secs(10);

/// An encoder that produced a frame this recently is "active" (the keepalive frame of a
/// still picture comes every [`KEEPALIVE`]).
pub const ACTIVE_WITHIN: Duration = Duration::from_secs(3);

#[derive(Default)]
struct StatsInner {
    s: Stats,
    in_times: VecDeque<Instant>,
    /// Encoded frames: when, size, capture-to-encoded delay in ms.
    out: VecDeque<(Instant, usize, f32)>,
    /// Encode calls of the last [`ENCODE_WINDOW`]: when, ms.
    enc_times: VecDeque<(Instant, f32)>,
    last_encode_at: Option<Instant>,
    /// Capture time of the first frame of the current picture, and of the
    /// newest frame the encoder thread took (see [`now_us`]).
    last_change_us: Option<u64>,
    last_frame_us: u64,
    encoder_retry_at: Option<Instant>,
}

struct Control {
    bitrate_kbps: AtomicU32,
    fps_limit: AtomicU32,
    gop: AtomicU32,
    /// The capture mode's frame rate, 0 = not known (see `Encoder::set_source_fps`).
    source_fps: AtomicU32,
    /// Bumped whenever bitrate or gop change.
    settings_gen: AtomicU32,
    keyframe_req: AtomicBool,
    drop_same: AtomicBool,
    stats: Mutex<StatsInner>,
    latest_key: Mutex<Option<EncodedFrame>>,
    /// Set by [`Pipeline::grab`]: the encode loop copies the next frame into `grabbed`.
    grab_req: AtomicBool,
    grabbed: Mutex<Option<RawFrame>>,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// Cheap, cloneable control and statistics handle.
#[derive(Clone)]
pub struct PipelineHandle {
    c: Arc<Control>,
    tap: Option<Arc<JpegTap>>,
    capture: Option<Arc<CaptureControl>>,
    quality: Option<Arc<QualityControl>>,
}

impl PipelineHandle {
    pub fn set_bitrate(&self, kbps: u32) {
        self.c.bitrate_kbps.store(kbps.max(1), Ordering::SeqCst);
        self.c.settings_gen.fetch_add(1, Ordering::SeqCst);
    }
    /// 0 removes the limit.
    pub fn set_fps_limit(&self, fps: u32) {
        self.c.fps_limit.store(fps, Ordering::SeqCst);
    }
    pub fn set_gop(&self, frames: u32) {
        self.c.gop.store(frames, Ordering::SeqCst);
        self.c.settings_gen.fetch_add(1, Ordering::SeqCst);
    }
    /// The capture mode's frame rate changed: the encoder follows.
    pub fn set_source_fps(&self, fps: u32) {
        self.c.source_fps.store(fps, Ordering::SeqCst);
        self.c.settings_gen.fetch_add(1, Ordering::SeqCst);
    }
    /// Capture mode choice (resolution, frame rate), if the source has it.
    pub fn capture(&self) -> Option<&Arc<CaptureControl>> {
        self.capture.as_ref()
    }
    /// The capture device's JPEG quality, if the source can have it.
    pub fn quality(&self) -> Option<&Arc<QualityControl>> {
        self.quality.as_ref()
    }
    pub fn set_drop_same_frames(&self, on: bool) {
        self.c.drop_same.store(on, Ordering::SeqCst);
    }
    pub fn request_keyframe(&self) {
        self.c.keyframe_req.store(true, Ordering::SeqCst);
    }
    /// Capture time of the first frame of the current picture, as the
    /// encoder side has seen it; `None` when not running or frames are stale.
    pub fn still_since_us(&self) -> Option<u64> {
        let g = lock(&self.c.stats);
        g.last_change_us
            .filter(|_| g.s.running && now_us().saturating_sub(g.last_frame_us) <= FRESH_US)
    }
    pub fn stats(&self) -> Stats {
        let mut g = lock(&self.c.stats);
        prune(&mut g, Instant::now());
        g.s.clone()
    }
    /// The most recent keyframe published, if any.
    pub fn latest_keyframe(&self) -> Option<EncodedFrame> {
        lock(&self.c.latest_key).clone()
    }
    /// Whether the source gives JPEG frames for MJPEG passthrough.
    pub fn jpeg_availability(&self) -> Availability {
        match &self.tap {
            Some(t) => t.availability(),
            None => Availability::No("the source has no JPEG frames (HDMI-CSI bridge)".into()),
        }
    }
    /// The JPEG tap, if the source has one (counters, newest picture).
    pub fn jpeg_tap(&self) -> Option<&Arc<JpegTap>> {
        self.tap.as_ref()
    }
}

fn prune(g: &mut StatsInner, now: Instant) {
    while g.in_times.front().is_some_and(|t| now - *t > WINDOW) {
        g.in_times.pop_front();
    }
    while g.out.front().is_some_and(|(t, _, _)| now - *t > WINDOW) {
        g.out.pop_front();
    }
    g.s.fps_in = g.in_times.len() as f32;
    g.s.fps_out = g.out.len() as f32;
    let bytes: usize = g.out.iter().map(|(_, n, _)| *n).sum();
    g.s.bitrate_kbps = bytes as f32 * 8.0 / 1000.0;
    let now_us = now_us();
    g.s.picture_unchanged_ms = g
        .last_change_us
        .filter(|_| g.s.running && now_us.saturating_sub(g.last_frame_us) <= FRESH_US)
        .map(|c| now_us.saturating_sub(c) / 1000);
    while g
        .enc_times
        .front()
        .is_some_and(|(t, _)| now.saturating_duration_since(*t) > ENCODE_WINDOW)
    {
        g.enc_times.pop_front();
    }
    g.s.encode_ms_avg = if g.enc_times.is_empty() {
        0.0
    } else {
        g.enc_times.iter().map(|(_, ms)| *ms).sum::<f32>() / g.enc_times.len() as f32
    };
    let since = g.last_encode_at.map(|t| now.saturating_duration_since(t));
    g.s.last_encode_age_ms = since.map(|d| d.as_millis() as u64);
    g.s.encoder_active =
        g.s.running && g.s.h264_viewers > 0 && since.is_some_and(|d| d <= ACTIVE_WITHIN);
    let mut d: Vec<f32> = g.out.iter().map(|(_, _, ms)| *ms).collect();
    d.sort_by(f32::total_cmp);
    g.s.capture_to_encoded_ms_median = d.get(d.len() / 2).copied();
    g.s.capture_to_encoded_ms_max = d.last().copied();
    g.s.encoder_retry_in_ms = g
        .encoder_retry_at
        .filter(|_| g.s.running)
        .map(|t| t.saturating_duration_since(now).as_millis() as u64);
}

#[derive(Default)]
struct SlotState {
    frame: Option<RawFrame>,
    closed: bool,
}

#[derive(Default)]
struct Slot {
    m: Mutex<SlotState>,
    cv: Condvar,
}

struct Running {
    cap: JoinHandle<Box<dyn VideoSource>>,
    enc: JoinHandle<Box<dyn Encoder>>,
}

struct State {
    /// H.264 subscribers.
    subscribers: usize,
    jpeg_subscribers: usize,
    stop: Arc<AtomicBool>,
    parts: Option<(Box<dyn VideoSource>, Box<dyn Encoder>)>,
    running: Option<Running>,
}

struct Inner {
    c: Arc<Control>,
    backoff: [u64; 5],
    tap: Option<Arc<JpegTap>>,
    capture: Option<Arc<CaptureControl>>,
    quality: Option<Arc<QualityControl>>,
    tx: broadcast::Sender<EncodedFrame>,
    state: Mutex<State>,
}

/// Owns one source and one encoder. Cloning shares the same pipeline.
#[derive(Clone)]
pub struct Pipeline {
    inner: Arc<Inner>,
}

impl Pipeline {
    pub fn new(
        mut source: Box<dyn VideoSource>,
        mut encoder: Box<dyn Encoder>,
        cfg: PipelineConfig,
    ) -> Self {
        let tap = JpegTap::new();
        tap.set_want_raw(false);
        let tap = source.attach_jpeg_tap(tap.clone()).then_some(tap);
        let capture = source.capture_control();
        let quality = source.quality_control();
        encoder.set_bitrate_kbps(cfg.bitrate_kbps);
        encoder.set_gop(cfg.gop);
        let (tx, _) = broadcast::channel(cfg.channel_capacity.max(2));
        let c = Arc::new(Control {
            bitrate_kbps: AtomicU32::new(cfg.bitrate_kbps.max(1)),
            fps_limit: AtomicU32::new(cfg.fps_limit),
            gop: AtomicU32::new(cfg.gop),
            source_fps: AtomicU32::new(0),
            settings_gen: AtomicU32::new(0),
            keyframe_req: AtomicBool::new(false),
            drop_same: AtomicBool::new(cfg.drop_same_frames),
            stats: Mutex::default(),
            latest_key: Mutex::new(None),
            grab_req: AtomicBool::new(false),
            grabbed: Mutex::new(None),
        });
        Self {
            inner: Arc::new(Inner {
                c,
                backoff: cfg.encoder_backoff_ms,
                tap,
                capture,
                quality,
                tx,
                state: Mutex::new(State {
                    subscribers: 0,
                    jpeg_subscribers: 0,
                    stop: Arc::new(AtomicBool::new(true)),
                    parts: Some((source, encoder)),
                    running: None,
                }),
            }),
        }
    }

    pub fn handle(&self) -> PipelineHandle {
        PipelineHandle {
            c: self.inner.c.clone(),
            tap: self.inner.tap.clone(),
            capture: self.inner.capture.clone(),
            quality: self.inner.quality.clone(),
        }
    }

    /// Subscribe to encoded frames. The first subscriber starts the threads;
    /// dropping the last [`Subscription`] stops them. The subscriber gets a
    /// keyframe as soon as possible.
    pub fn subscribe(&self) -> anyhow::Result<Subscription> {
        let mut st = lock(&self.inner.state);
        let rx = self.inner.tx.subscribe();
        self.inner.c.keyframe_req.store(true, Ordering::SeqCst);
        st.subscribers += 1;
        if let Some(t) = &self.inner.tap {
            t.set_want_raw(true);
        }
        if let Err(e) = self.ensure_running(&mut st) {
            st.subscribers -= 1;
            if st.subscribers == 0 {
                if let Some(t) = &self.inner.tap {
                    t.set_want_raw(false);
                }
            }
            return Err(e);
        }
        Ok(Subscription {
            rx,
            inner: self.inner.clone(),
        })
    }

    /// Subscribe to the source's JPEG frames (MJPEG passthrough). Starts
    /// the source like [`Self::subscribe`], but nothing is decoded or
    /// encoded for it. Fails when the source has no JPEG frames.
    pub fn subscribe_jpeg(&self) -> anyhow::Result<JpegSubscription> {
        let tap = self
            .inner
            .tap
            .clone()
            .ok_or_else(|| anyhow::anyhow!("the source has no JPEG frames"))?;
        let mut st = lock(&self.inner.state);
        // Capture running for others: what the encoder side knows of the
        // picture carries over (a fresh run starts over in `start`).
        let seed = (st.running.is_some() && !st.stop.load(Ordering::SeqCst))
            .then(|| self.handle().still_since_us())
            .flatten();
        tap.begin_viewing(seed);
        let rx = tap.subscribe();
        st.jpeg_subscribers += 1;
        if let Err(e) = self.ensure_running(&mut st) {
            st.jpeg_subscribers -= 1;
            return Err(e);
        }
        Ok(JpegSubscription {
            rx,
            tap,
            inner: self.inner.clone(),
        })
    }

    /// One picture of the screen as a JPEG (a screenshot): the source's own JPEG when it has
    /// them (a USB dongle in MJPEG mode, the test pattern), else the next raw frame, encoded.
    /// Starts capture for the time it takes, as a viewer would. Fails when no frame arrives
    /// within `within`.
    pub async fn grab(&self, within: Duration) -> anyhow::Result<JpegFrame> {
        let end = tokio::time::Instant::now() + within;
        let tap_may = self
            .inner
            .tap
            .as_ref()
            .is_some_and(|t| !matches!(t.availability(), Availability::No(_)));
        if tap_may {
            let mut sub = self.subscribe_jpeg()?;
            // Half the time for the source's JPEG; the rest for a raw frame.
            let half = tokio::time::Instant::now() + within / 2;
            loop {
                if let Some(f) = sub.rx().borrow_and_update().clone() {
                    return Ok(JpegFrame {
                        seq: f.seq,
                        captured_us: f.captured_us,
                        width: f.width,
                        height: f.height,
                        data: f.data.clone(),
                    });
                }
                if matches!(sub.tap().availability(), Availability::No(_)) {
                    break;
                }
                match tokio::time::timeout_at(half, sub.rx().changed()).await {
                    Ok(Ok(())) => {}
                    _ => break,
                }
            }
        }
        let c = self.inner.c.clone();
        *lock(&c.grabbed) = None;
        c.grab_req.store(true, Ordering::SeqCst);
        let sub = self.subscribe()?;
        let frame = loop {
            if let Some(f) = lock(&c.grabbed).take() {
                break f;
            }
            if tokio::time::Instant::now() >= end {
                c.grab_req.store(false, Ordering::SeqCst);
                drop(sub);
                let st = self.handle().stats();
                anyhow::bail!(
                    "no picture from the video source within {:.0} s{}",
                    within.as_secs_f64(),
                    st.last_error.map(|e| format!(" ({e})")).unwrap_or_default()
                );
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        };
        drop(sub);
        let (w, h, at) = (frame.width, frame.height, frame.captured_us);
        let data = tokio::task::spawn_blocking(move || {
            let i420 = super::types::to_i420(&frame);
            super::jpeg_enc::JpegEncoder::new(85).encode_i420(&i420, frame.width, frame.height)
        })
        .await?
        .ok_or_else(|| anyhow::anyhow!("cannot encode a {w}x{h} frame as JPEG"))?;
        Ok(JpegFrame {
            seq: 0,
            captured_us: at,
            width: w,
            height: h,
            data: Bytes::from(data),
        })
    }

    fn ensure_running(&self, st: &mut State) -> anyhow::Result<()> {
        {
            let mut g = lock(&self.inner.c.stats);
            g.s.h264_viewers = st.subscribers;
            g.s.mjpeg_viewers = st.jpeg_subscribers;
        }
        if st.running.is_none() || st.stop.load(Ordering::SeqCst) {
            self.start(st)?;
        }
        Ok(())
    }

    fn start(&self, st: &mut State) -> anyhow::Result<()> {
        // Reclaim the parts from the previous run (its threads have been told to stop).
        if let Some(r) = st.running.take() {
            let src = r.cap.join();
            let enc = r.enc.join();
            match (src, enc) {
                (Ok(s), Ok(e)) => st.parts = Some((s, e)),
                _ => anyhow::bail!("video pipeline thread panicked; pipeline is unusable"),
            }
        }
        let (mut source, mut encoder) = st
            .parts
            .take()
            .ok_or_else(|| anyhow::anyhow!("pipeline parts missing"))?;
        let stop = Arc::new(AtomicBool::new(false));
        st.stop = stop.clone();
        let slot = Arc::new(Slot::default());
        {
            let mut g = lock(&self.inner.c.stats);
            g.s.running = true;
            g.s.last_error = None;
            g.last_change_us = None;
            if let Some(t) = &self.inner.tap {
                t.reset_run();
            }
            // encoder_error stays until the encoder produces a frame; the
            // new run tries it at once.
            g.encoder_retry_at = None;
        }

        let (c, slot2, stop2) = (self.inner.c.clone(), slot.clone(), stop.clone());
        let tap = self.inner.tap.clone();
        let capture = self.inner.capture.clone();
        let cap = std::thread::Builder::new()
            .name("video-source".into())
            .spawn(move || {
                capture_loop(&mut *source, &c, &slot2, &stop2, tap.as_deref());
                if let Some(cc) = &capture {
                    cc.idle();
                }
                source
            })?;

        let (c, tx) = (self.inner.c.clone(), self.inner.tx.clone());
        let backoff = self.inner.backoff;
        let enc = std::thread::Builder::new()
            .name("video-encode".into())
            .spawn(move || {
                encode_loop(&mut *encoder, &c, &slot, &stop, &tx, &backoff);
                encoder
            });
        match enc {
            Ok(enc) => {
                st.running = Some(Running { cap, enc });
                Ok(())
            }
            Err(e) => {
                st.stop.store(true, Ordering::SeqCst);
                // The source thread exits on its own; its source is lost.
                Err(e.into())
            }
        }
    }
}

fn fail(c: &Control, stop: &AtomicBool, what: &str, e: anyhow::Error) {
    tracing::error!("video {what}: {e:#}");
    lock(&c.stats).s.last_error = Some(format!("{what}: {e:#}"));
    stop.store(true, Ordering::SeqCst);
}

fn capture_loop(
    src: &mut dyn VideoSource,
    c: &Control,
    slot: &Slot,
    stop: &AtomicBool,
    tap: Option<&JpegTap>,
) {
    let mut last_taken: Option<Instant> = None;
    while !stop.load(Ordering::SeqCst) {
        match src.next_frame() {
            // Only MJPEG viewers: nothing goes to the encoder.
            Ok(SourceEvent::Frame(_)) if tap.is_some_and(|t| !t.want_raw()) => {}
            Ok(SourceEvent::Frame(f)) => {
                let now = Instant::now();
                let limit = c.fps_limit.load(Ordering::SeqCst);
                if limit > 0 {
                    let min = Duration::from_secs_f64(0.9 / f64::from(limit));
                    if last_taken.is_some_and(|t| now - t < min) {
                        lock(&c.stats).s.limited += 1;
                        continue;
                    }
                }
                last_taken = Some(now);
                let replaced = {
                    let mut g = lock(&slot.m);
                    g.frame.replace(f).is_some()
                };
                slot.cv.notify_one();
                let mut st = lock(&c.stats);
                st.s.frames_in += 1;
                st.in_times.push_back(now);
                if replaced {
                    st.s.dropped += 1;
                }
            }
            Ok(SourceEvent::Signal(s)) => lock(&c.stats).s.signal = Some(s),
            Ok(SourceEvent::Idle) => {}
            Err(e) => {
                fail(c, stop, "source", e);
                break;
            }
        }
    }
    lock(&slot.m).closed = true;
    slot.cv.notify_all();
}

fn encode_loop(
    enc: &mut dyn Encoder,
    c: &Control,
    slot: &Slot,
    stop: &AtomicBool,
    tx: &broadcast::Sender<EncodedFrame>,
    backoff: &[u64; 5],
) {
    let mut applied = c.settings_gen.load(Ordering::SeqCst);
    let mut applied_fps = 0u32;
    let mut seq: u64 = 0;
    // The last frame given to the encoder and when (for drop_same_frames).
    let mut last: Option<(RawFrame, Instant)> = None;
    // Failures in a row, and when the encoder may be tried again.
    let mut failures: u64 = 0;
    let mut retry_at: Option<Instant> = None;
    loop {
        let frame = {
            let mut g = lock(&slot.m);
            loop {
                if stop.load(Ordering::SeqCst) {
                    return;
                }
                if let Some(f) = g.frame.take() {
                    break f;
                }
                if g.closed {
                    return;
                }
                g = slot
                    .cv
                    .wait_timeout(g, POLL)
                    .unwrap_or_else(|e| e.into_inner())
                    .0;
            }
        };
        if c.grab_req.swap(false, Ordering::SeqCst) {
            // A copy: the source may reuse the frame's buffer.
            *lock(&c.grabbed) = Some(RawFrame {
                data: Bytes::copy_from_slice(&frame.data),
                ..frame.clone()
            });
        }
        if let Some(t) = retry_at {
            if Instant::now() < t {
                continue; // waiting to retry the encoder: discard
            }
            retry_at = None;
            // Whatever the encoder produces first must be decodable.
            c.keyframe_req.store(true, Ordering::SeqCst);
            last = None;
        }
        let generation = c.settings_gen.load(Ordering::SeqCst);
        let same = last
            .as_ref()
            .is_some_and(|(prev, _)| same_picture(prev, &frame));
        {
            let mut st = lock(&c.stats);
            st.last_frame_us = st.last_frame_us.max(frame.captured_us);
            if !same || st.last_change_us.is_none() {
                st.last_change_us = Some(frame.captured_us);
            }
        }
        if same
            && c.drop_same.load(Ordering::SeqCst)
            && generation == applied
            && !c.keyframe_req.load(Ordering::SeqCst)
            && last
                .as_ref()
                .is_some_and(|(_, at)| at.elapsed() < KEEPALIVE)
        {
            lock(&c.stats).s.same_skipped += 1;
            continue;
        }
        last = Some((frame.clone(), Instant::now()));
        if generation != applied {
            applied = generation;
            enc.set_bitrate_kbps(c.bitrate_kbps.load(Ordering::SeqCst));
            enc.set_gop(c.gop.load(Ordering::SeqCst));
            let fps = c.source_fps.load(Ordering::SeqCst);
            if fps != 0 && fps != applied_fps {
                applied_fps = fps;
                enc.set_source_fps(fps);
            }
        }
        if c.keyframe_req.swap(false, Ordering::SeqCst) {
            enc.force_keyframe();
        }
        let t = Instant::now();
        let res = enc.encode(&frame);
        let ms = t.elapsed().as_secs_f32() * 1000.0;
        match res {
            Ok(out) => {
                let mut st = lock(&c.stats);
                if out.is_some() && failures > 0 {
                    tracing::info!(
                        "video encoder: producing frames again after {failures} failure(s)"
                    );
                    failures = 0;
                }
                if out.is_some() && st.s.encoder_error.is_some() {
                    st.s.encoder_error = None;
                    st.encoder_retry_at = None;
                }
                if out.as_ref().is_some_and(|f| f.key) || st.s.frames_out == 0 {
                    st.s.encoder_note = enc.note();
                    st.s.encoder = enc.describe();
                }
                st.s.encode_ms_last = ms;
                let at = Instant::now();
                st.enc_times.push_back((at, ms));
                if let Some(mut ef) = out {
                    ef.sequence = seq;
                    seq += 1;
                    let now = Instant::now();
                    st.s.frames_out += 1;
                    st.last_encode_at = Some(now);
                    let delay_ms = now_us().saturating_sub(ef.captured_us) as f32 / 1000.0;
                    st.out.push_back((now, ef.data.len(), delay_ms));
                    prune(&mut st, now);
                    drop(st);
                    if ef.key {
                        *lock(&c.latest_key) = Some(ef.clone());
                    }
                    let _ = tx.send(ef);
                }
            }
            Err(e) => {
                failures += 1;
                let wait = encoder_backoff(backoff, failures);
                let at = Instant::now() + wait;
                retry_at = Some(at);
                tracing::error!(
                    "video encoder: {e:#}; retrying in {} s (failure {failures} in a row)",
                    wait.as_secs_f32()
                );
                let mut st = lock(&c.stats);
                st.s.last_error = Some(format!("encoder: {e:#}"));
                st.s.encoder_error = Some(format!("{e:#}"));
                st.s.encoder_failures += 1;
                st.s.encoder_note = enc.note();
                st.s.encoder = enc.describe();
                st.encoder_retry_at = Some(at);
            }
        }
    }
}

/// Same size, format and bytes. `Bytes` comparison is a memcmp that stops at
/// the first difference, so a changed picture costs little.
fn same_picture(a: &RawFrame, b: &RawFrame) -> bool {
    a.width == b.width
        && a.height == b.height
        && a.format == b.format
        // The same buffer (a dongle's repeated JPEG reuses its picture): no compare.
        && ((a.data.as_ptr() == b.data.as_ptr() && a.data.len() == b.data.len()) || a.data == b.data)
}

/// A live subscription. Dropping the last one stops the pipeline threads.
pub struct Subscription {
    rx: broadcast::Receiver<EncodedFrame>,
    inner: Arc<Inner>,
}

impl Subscription {
    /// Next frame. On `Lagged` a keyframe has been requested; keep calling
    /// `recv` and discard frames until a keyframe arrives.
    pub async fn recv(&mut self) -> Result<EncodedFrame, broadcast::error::RecvError> {
        let r = self.rx.recv().await;
        self.on_lag(&r);
        r
    }

    pub fn try_recv(&mut self) -> Result<EncodedFrame, broadcast::error::TryRecvError> {
        let r = self.rx.try_recv();
        if matches!(r, Err(broadcast::error::TryRecvError::Lagged(_))) {
            self.inner.c.keyframe_req.store(true, Ordering::SeqCst);
        }
        r
    }

    /// For use from plain threads (panics inside an async context).
    pub fn blocking_recv(&mut self) -> Result<EncodedFrame, broadcast::error::RecvError> {
        let r = self.rx.blocking_recv();
        self.on_lag(&r);
        r
    }

    fn on_lag(&self, r: &Result<EncodedFrame, broadcast::error::RecvError>) {
        if matches!(r, Err(broadcast::error::RecvError::Lagged(_))) {
            self.inner.c.keyframe_req.store(true, Ordering::SeqCst);
        }
    }
}

impl Drop for Subscription {
    fn drop(&mut self) {
        let mut st = lock(&self.inner.state);
        st.subscribers -= 1;
        if st.subscribers == 0 {
            if let Some(t) = &self.inner.tap {
                t.set_want_raw(false);
            }
        }
        released(&self.inner, &st);
    }
}

/// After a subscriber left: update the counts, stop the threads with the last one.
fn released(inner: &Inner, st: &State) {
    let mut g = lock(&inner.c.stats);
    g.s.h264_viewers = st.subscribers;
    g.s.mjpeg_viewers = st.jpeg_subscribers;
    if st.subscribers + st.jpeg_subscribers == 0 {
        st.stop.store(true, Ordering::SeqCst);
        g.s.running = false;
    }
}

/// A live MJPEG passthrough subscription: the newest JPEG of the source.
/// Dropping the last subscription of either kind stops the pipeline threads.
pub struct JpegSubscription {
    rx: tokio::sync::watch::Receiver<Option<Arc<JpegFrame>>>,
    tap: Arc<JpegTap>,
    inner: Arc<Inner>,
}

impl JpegSubscription {
    /// The receiver: `changed()` wakes on a new picture (never on a repeat).
    pub fn rx(&mut self) -> &mut tokio::sync::watch::Receiver<Option<Arc<JpegFrame>>> {
        &mut self.rx
    }
    pub fn tap(&self) -> &JpegTap {
        &self.tap
    }
}

impl Drop for JpegSubscription {
    fn drop(&mut self) {
        let mut st = lock(&self.inner.state);
        st.jpeg_subscribers -= 1;
        released(&self.inner, &st);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::video::TestPatternSource;
    use bytes::Bytes;

    /// Encoder that takes a fixed time per frame and emits a tiny frame.
    struct SlowEncoder {
        delay: Duration,
        n: u32,
        key: bool,
    }

    impl Encoder for SlowEncoder {
        fn encode(&mut self, f: &RawFrame) -> anyhow::Result<Option<EncodedFrame>> {
            std::thread::sleep(self.delay);
            self.n += 1;
            let key = std::mem::take(&mut self.key) || self.n == 1;
            Ok(Some(EncodedFrame {
                codec: Codec::H264,
                key,
                width: f.width,
                height: f.height,
                captured_us: f.captured_us,
                sequence: 0,
                data: Bytes::from_static(&[0, 0, 0, 1, 9]),
            }))
        }
        fn set_bitrate_kbps(&mut self, _: u32) {}
        fn set_gop(&mut self, _: u32) {}
        fn force_keyframe(&mut self) {
            self.key = true;
        }
    }

    /// Statistics in a given state, for the fake-clock tests (`now` is passed to `prune`).
    fn stats_with(h264: usize, mjpeg: usize, frames: &[(Instant, f32)]) -> StatsInner {
        let mut g = StatsInner::default();
        g.s.running = h264 + mjpeg > 0;
        g.s.h264_viewers = h264;
        g.s.mjpeg_viewers = mjpeg;
        for &(t, ms) in frames {
            g.enc_times.push_back((t, ms));
            g.last_encode_at = Some(t);
            g.s.encode_ms_last = ms;
        }
        g
    }

    #[test]
    fn encoder_is_active_only_with_h264_viewers_and_recent_frames() {
        let t0 = Instant::now();
        let frames: Vec<_> = (0..10)
            .map(|i| (t0 + Duration::from_millis(100 * i), 17.0))
            .collect();
        let mut g = stats_with(1, 0, &frames);
        prune(&mut g, t0 + Duration::from_secs(1));
        assert!(g.s.encoder_active);
        assert_eq!(g.s.last_encode_age_ms, Some(100));
        assert!((g.s.encode_ms_avg - 17.0).abs() < 0.01);
        // WebRTC -> LAN: the H.264 viewer is gone, an MJPEG viewer stays. Nothing was
        // encoded for less than a second, yet the encoder is not active any more, and
        // the last figures are kept with their age.
        g.s.h264_viewers = 0;
        g.s.mjpeg_viewers = 1;
        prune(&mut g, t0 + Duration::from_millis(1001));
        assert!(!g.s.encoder_active);
        assert_eq!(g.s.last_encode_age_ms, Some(101));
        assert_eq!(g.s.encode_ms_last, 17.0);
        // Back to H.264: active as soon as frames flow again, not before.
        g.s.h264_viewers = 1;
        prune(&mut g, t0 + Duration::from_secs(2));
        assert!(g.s.encoder_active, "a frame within {ACTIVE_WITHIN:?}");
        prune(&mut g, t0 + Duration::from_secs(5));
        assert!(
            !g.s.encoder_active,
            "no frame for more than {ACTIVE_WITHIN:?}"
        );
        assert_eq!(g.s.last_encode_age_ms, Some(4100));
    }

    #[test]
    fn encode_time_is_a_ten_second_window_not_a_lifetime_average() {
        let t0 = Instant::now();
        // 1080p era: slow frames, then 720p: fast frames.
        let mut frames: Vec<_> = (0..20)
            .map(|i| (t0 + Duration::from_millis(100 * i), 30.0))
            .collect();
        frames.extend((0..20).map(|i| {
            (
                t0 + Duration::from_secs(20) + Duration::from_millis(100 * i),
                10.0,
            )
        }));
        let mut g = stats_with(1, 0, &frames);
        prune(&mut g, t0 + Duration::from_secs(22));
        assert!(
            (g.s.encode_ms_avg - 10.0).abs() < 0.01,
            "{}",
            g.s.encode_ms_avg
        );
        assert_eq!(g.enc_times.len(), 20, "old frames left the window");
        // Nothing in the window: no figure (0), the last frame's time stays.
        prune(&mut g, t0 + Duration::from_secs(60));
        assert_eq!(g.s.encode_ms_avg, 0.0);
        assert_eq!(g.s.encode_ms_last, 10.0);
        assert!(!g.s.encoder_active);
    }

    #[test]
    fn stopped_pipeline_is_not_active() {
        let t0 = Instant::now();
        let mut g = stats_with(1, 0, &[(t0, 5.0)]);
        g.s.running = false;
        prune(&mut g, t0 + Duration::from_millis(10));
        assert!(!g.s.encoder_active);
    }

    #[test]
    fn real_pipeline_reports_activity_and_drops_it_with_the_viewer() {
        let p = slow_pipeline(2, 50);
        let h = p.handle();
        assert!(!h.stats().encoder_active);
        assert_eq!(h.stats().last_encode_age_ms, None);
        let sub = p.subscribe().unwrap();
        std::thread::sleep(Duration::from_millis(400));
        let s = h.stats();
        assert!(s.encoder_active && s.encode_ms_avg > 0.0, "{s:?}");
        drop(sub);
        let s = h.stats();
        assert!(!s.encoder_active, "at once, not after a timeout");
        assert!(s.last_encode_age_ms.is_some());
    }

    fn slow_pipeline(delay_ms: u64, fps: u32) -> Pipeline {
        Pipeline::new(
            Box::new(TestPatternSource::new(64, 64, fps).unwrap()),
            Box::new(SlowEncoder {
                delay: Duration::from_millis(delay_ms),
                n: 0,
                key: false,
            }),
            PipelineConfig::default(),
        )
    }

    /// The test pattern without its JPEG frames (as an HDMI-CSI bridge: raw frames only).
    struct RawOnly(TestPatternSource);

    impl VideoSource for RawOnly {
        fn next_frame(&mut self) -> anyhow::Result<SourceEvent> {
            self.0.next_frame()
        }
    }

    fn is_jpeg(d: &[u8], w: u32, h: u32) {
        assert_eq!(&d[..2], &[0xff, 0xd8]);
        assert!(crate::video::jpeg::is_complete(d));
        assert_eq!(crate::video::jpeg::dimensions(d), Some((w, h)));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn grab_takes_the_sources_jpeg_and_stops_capture_after() {
        let p = slow_pipeline(1, 30);
        let f = p.grab(Duration::from_secs(5)).await.unwrap();
        assert_eq!((f.width, f.height), (64, 64));
        is_jpeg(&f.data, 64, 64);
        let end = Instant::now() + Duration::from_secs(3);
        while p.handle().stats().running && Instant::now() < end {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let st = p.handle().stats();
        assert_eq!((st.h264_viewers, st.mjpeg_viewers), (0, 0));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn grab_encodes_a_raw_frame_when_the_source_has_no_jpeg() {
        let p = Pipeline::new(
            Box::new(RawOnly(TestPatternSource::new(96, 64, 30).unwrap())),
            Box::new(SlowEncoder {
                delay: Duration::from_millis(1),
                n: 0,
                key: false,
            }),
            PipelineConfig::default(),
        );
        assert!(p.handle().jpeg_tap().is_none());
        let f = p.grab(Duration::from_secs(5)).await.unwrap();
        assert_eq!((f.width, f.height), (96, 64));
        is_jpeg(&f.data, 96, 64);
    }

    #[test]
    fn packed_frames_convert_to_i420() {
        // Two pixels of UYVY: U Y0 V Y1, on two rows.
        let f = RawFrame {
            format: PixelFormat::Uyvy,
            width: 2,
            height: 2,
            captured_us: 0,
            data: Bytes::from_static(&[10, 20, 30, 40, 11, 21, 31, 41]),
        };
        assert_eq!(&*to_i420(&f), &[20, 40, 21, 41, 10, 30]);
    }

    #[test]
    fn slow_encoder_drops_frames_and_latency_stays_bounded() {
        let p = slow_pipeline(50, 100); // source 100 fps, encoder at most 20 fps
        let mut sub = p.subscribe().unwrap();
        let start = Instant::now();
        let mut worst_us = 0u64;
        let mut got = 0u32;
        while start.elapsed() < Duration::from_millis(1500) {
            if let Ok(f) = sub.try_recv() {
                worst_us = worst_us.max(now_us() - f.captured_us);
                got += 1;
            } else {
                std::thread::sleep(Duration::from_millis(1));
            }
        }
        let s = p.handle().stats();
        println!(
            "SLOW_ENCODER stats={s:?} worst_latency_ms={}",
            worst_us / 1000
        );
        assert!((15..=35).contains(&got), "got {got}");
        assert!(s.frames_in > 100, "{s:?}");
        assert!(s.dropped > 50, "frames must be dropped, not queued: {s:?}");
        // Encode time (50) + at most one source interval (10) + scheduling slack.
        assert!(worst_us < 100_000, "latency {worst_us} us");
        // The same delay, as the pipeline reports it.
        let med = s
            .capture_to_encoded_ms_median
            .expect("median over the last second");
        let max = s
            .capture_to_encoded_ms_max
            .expect("max over the last second");
        assert!((45.0..100.0).contains(&med), "median {med} ms");
        assert!(med <= max && max < 100.0, "max {max} ms");
        // Everything that came in was either encoded or dropped (at most 2 in flight).
        assert!(s.frames_in <= s.frames_out + s.dropped + 2, "{s:?}");
    }

    #[test]
    fn starts_with_first_subscriber_and_stops_with_last() {
        let p = slow_pipeline(1, 100);
        let h = p.handle();
        assert!(!h.stats().running);
        let a = p.subscribe().unwrap();
        let mut b = p.subscribe().unwrap();
        assert!(h.stats().running);
        assert!(b.blocking_recv().unwrap().key);
        drop(a);
        assert!(h.stats().running, "one subscriber left");
        drop(b);
        assert!(!h.stats().running);
        std::thread::sleep(Duration::from_millis(300));
        let n = h.stats().frames_in;
        std::thread::sleep(Duration::from_millis(300));
        assert_eq!(h.stats().frames_in, n, "threads must have stopped");
        // And it restarts with the same source and encoder.
        let mut c = p.subscribe().unwrap();
        assert!(c.blocking_recv().unwrap().key);
        assert!(h.stats().frames_in > n);
    }

    #[test]
    fn unchanged_picture_time_counts_while_still_and_resets_on_change() {
        let p = Pipeline::new(
            Box::new(TestPatternSource::still(64, 64, 50).unwrap()),
            Box::new(SlowEncoder {
                delay: Duration::from_millis(1),
                n: 0,
                key: false,
            }),
            PipelineConfig {
                drop_same_frames: true,
                ..Default::default()
            },
        );
        let h = p.handle();
        assert_eq!(h.stats().picture_unchanged_ms, None, "not running");
        let _sub = p.subscribe().unwrap();
        std::thread::sleep(Duration::from_millis(600));
        let a = h.stats().picture_unchanged_ms.expect("frames flow");
        std::thread::sleep(Duration::from_millis(400));
        let b = h.stats().picture_unchanged_ms.unwrap();
        assert!((450..=700).contains(&a), "{a}");
        assert!(b >= a + 300, "{a} -> {b}");
        assert!(h.stats().same_skipped > 20);
        // A moving picture: the figure stays near one frame interval.
        let q = slow_pipeline(1, 50);
        let _s = q.subscribe().unwrap();
        std::thread::sleep(Duration::from_millis(400));
        let m = q.handle().stats().picture_unchanged_ms.unwrap();
        assert!(m < 100, "moving picture unchanged for {m} ms");
    }

    #[test]
    fn fps_limit_applies() {
        let p = slow_pipeline(1, 100);
        let h = p.handle();
        h.set_fps_limit(20);
        let mut sub = p.subscribe().unwrap();
        let t = Instant::now();
        let mut n = 0;
        while t.elapsed() < Duration::from_secs(1) {
            if sub.try_recv().is_ok() {
                n += 1;
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        assert!((14..=24).contains(&n), "got {n}");
        assert!(h.stats().limited > 50);
    }

    /// Fails while `fail_left` > 0 (or always), records when it was tried.
    struct FailingEncoder {
        fail_left: u32,
        always: bool,
        tries: Arc<Mutex<Vec<Instant>>>,
        key: bool,
    }

    impl Encoder for FailingEncoder {
        fn encode(&mut self, f: &RawFrame) -> anyhow::Result<Option<EncodedFrame>> {
            lock(&self.tries).push(Instant::now());
            if self.always || self.fail_left > 0 {
                self.fail_left = self.fail_left.saturating_sub(1);
                anyhow::bail!(
                    "H.264 encoder /dev/video11: start streaming: No such process (os error 3)"
                );
            }
            let key = std::mem::take(&mut self.key);
            Ok(Some(EncodedFrame {
                codec: Codec::H264,
                key,
                width: f.width,
                height: f.height,
                captured_us: f.captured_us,
                sequence: 0,
                data: Bytes::from_static(&[0, 0, 0, 1, 9]),
            }))
        }
        fn set_bitrate_kbps(&mut self, _: u32) {}
        fn set_gop(&mut self, _: u32) {}
        fn force_keyframe(&mut self) {
            self.key = true;
        }
        fn note(&self) -> Option<String> {
            Some("fake note".into())
        }
        fn describe(&self) -> Option<String> {
            Some("fake encoder".into())
        }
    }

    fn failing_pipeline(fail_left: u32, always: bool) -> (Pipeline, Arc<Mutex<Vec<Instant>>>) {
        let tries = Arc::new(Mutex::new(Vec::new()));
        let p = Pipeline::new(
            Box::new(TestPatternSource::new(64, 64, 100).unwrap()),
            Box::new(FailingEncoder {
                fail_left,
                always,
                tries: tries.clone(),
                key: false,
            }),
            PipelineConfig {
                encoder_backoff_ms: [100, 200, 300, 300, 300],
                ..Default::default()
            },
        );
        (p, tries)
    }

    #[test]
    fn backoff_steps() {
        let s = ENCODER_BACKOFF_MS;
        let secs: Vec<u64> = (1..=7).map(|n| encoder_backoff(&s, n).as_secs()).collect();
        assert_eq!(secs, vec![1, 2, 5, 10, 30, 30, 30]);
    }

    #[test]
    fn failed_encoder_is_reported_and_retried_with_backoff_then_recovers() {
        let (p, tries) = failing_pipeline(2, false);
        let h = p.handle();
        let mut sub = p.subscribe().unwrap();
        std::thread::sleep(Duration::from_millis(50));
        let s = h.stats();
        assert!(s.running, "an encoder failure does not stop the pipeline");
        assert!(
            s.encoder_error.as_deref().unwrap().contains("os error 3"),
            "{s:?}"
        );
        assert_eq!(s.encoder_failures, 1);
        assert!(s.encoder_retry_in_ms.is_some_and(|ms| ms <= 100), "{s:?}");
        assert_eq!(s.encoder_note.as_deref(), Some("fake note"));
        assert_eq!(s.encoder.as_deref(), Some("fake encoder"));
        // Capture keeps going while the encoder waits.
        let n = s.frames_in;
        // Failure 2 after 100 ms, success after another 200 ms.
        let f = sub.blocking_recv().unwrap();
        assert!(f.key, "the first frame after a failure is a keyframe");
        let t = lock(&tries).clone();
        assert_eq!(t.len(), 3, "two failures, one success");
        assert!(
            t[1] - t[0] >= Duration::from_millis(100),
            "{:?}",
            t[1] - t[0]
        );
        assert!(
            t[2] - t[1] >= Duration::from_millis(200),
            "{:?}",
            t[2] - t[1]
        );
        let s = h.stats();
        assert!(
            s.frames_in > n + 10,
            "capture went on: {} -> {}",
            n,
            s.frames_in
        );
        assert_eq!(s.encoder_error, None);
        assert_eq!(s.encoder_retry_in_ms, None);
        assert_eq!(s.encoder_failures, 2);
        assert!(s.last_error.unwrap().starts_with("encoder: "));
    }

    #[test]
    fn an_encoder_that_never_starts_is_retried_with_backoff_not_in_a_loop() {
        let (p, tries) = failing_pipeline(0, true);
        let h = p.handle();
        let sub = p.subscribe().unwrap();
        std::thread::sleep(Duration::from_millis(1000));
        // 0, 100, 300, 600, 900 ms: 5 attempts, not one per frame (100 fps).
        let n = lock(&tries).len();
        assert!((4..=6).contains(&n), "{n} attempts");
        let s = h.stats();
        assert!(s.running && s.encoder_error.is_some());
        assert_eq!(s.encoder_failures, n as u64);
        drop(sub);
        // Stopped: the error stays (shown until the encoder works) and a new
        // viewer tries again at once.
        assert!(h.stats().encoder_error.is_some());
        std::thread::sleep(Duration::from_millis(100));
        let _sub = p.subscribe().unwrap();
        std::thread::sleep(Duration::from_millis(50));
        assert_eq!(lock(&tries).len(), n + 1);
    }

    #[cfg(feature = "sw-encoder")]
    #[test]
    fn test_pattern_to_software_encoder_720p30() {
        use crate::video::Vp8Encoder;
        let p = Pipeline::new(
            Box::new(TestPatternSource::new(1280, 720, 30).unwrap()),
            Box::new(Vp8Encoder::new(2000, 30, 0).unwrap()),
            PipelineConfig {
                bitrate_kbps: 2000,
                gop: 0,
                ..Default::default()
            },
        );
        let h = p.handle();
        let mut sub = p.subscribe().unwrap();

        // 1. first frame is a keyframe, and the following ones (about 1 s) are not.
        let first = sub.blocking_recv().unwrap();
        assert!(first.key && first.sequence == 0);
        let t = Instant::now();
        let mut deltas = 0;
        while t.elapsed() < Duration::from_millis(900) {
            if let Ok(f) = sub.try_recv() {
                assert!(!f.key, "unexpected keyframe at seq {}", f.sequence);
                deltas += 1;
            } else {
                std::thread::sleep(Duration::from_millis(2));
            }
        }
        assert!(deltas > 10, "only {deltas} frames");

        // 2. forced keyframe within 2 frames.
        while sub.try_recv().is_ok() {}
        h.request_keyframe();
        let (a, b) = (sub.blocking_recv().unwrap(), sub.blocking_recv().unwrap());
        assert!(a.key || b.key, "no keyframe within 2 frames");
        println!("KEYFRAME forced: first={} second={}", a.key, b.key);

        // 3. bitrate 500 kbps measured over one second (by capture timestamps).
        h.set_bitrate(500);
        let settle = Instant::now();
        while settle.elapsed() < Duration::from_millis(1200) {
            let _ = sub.try_recv();
            std::thread::sleep(Duration::from_millis(5));
        }
        while sub.try_recv().is_ok() {}
        let mut bytes = 0usize;
        let mut frames = 0u32;
        let mut t0 = None;
        loop {
            let f = sub.blocking_recv().unwrap();
            let t0 = *t0.get_or_insert(f.captured_us);
            if f.captured_us - t0 >= 1_000_000 {
                break;
            }
            bytes += f.data.len();
            frames += 1;
        }
        let kbps = bytes as f64 * 8.0 / 1000.0;
        println!("BITRATE target 500 kbps, measured {kbps:.0} kbps over 1 s ({frames} frames)");
        assert!((300.0..=700.0).contains(&kbps), "measured {kbps} kbps");
        let s = h.stats();
        println!("STATS {s:?}");
        assert!(s.encode_ms_avg > 0.0);
    }
}
