// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Ahmet OZER

//! The UVC function's userspace side (docs/camera.md "USB gadget"): one thread per gadget that
//! holds the video node open for as long as the gadget exists, answers the host's class
//! requests ([`super::controls`]) and, while the host streams, hands it MJPEG frames at the
//! committed rate: the newest browser frame of the committed size, the same one again when no
//! newer came (a camera repeats), or a "no camera" picture after [`STALE`] without one.
//!
//! The node must stay open: with `f_uvc` in the composite the whole gadget (keyboard included)
//! stays off the bus until userspace subscribes to the UVC events, and drops off when the
//! handle closes. So the thread never closes it on an error; it logs, and keeps answering.
//!
//! The device is behind [`UvcIo`]: [`V4l2Uvc`] on a gadget, [`NullHost`] for `camera.device =
//! "null"` (an emulated host that probes, commits and streams, for tests and trying the path
//! without a gadget).

use super::controls::{Committed, Controls, CtrlRequest, FrameSpec, Reply};
use super::{CameraDrop, Frame, HostState};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, VecDeque};
use std::io;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};
use tokio::sync::watch;

/// A browser frame older than this is not repeated: the host gets the "no camera" picture.
pub const STALE: Duration = Duration::from_secs(1);
/// Buffers handed to the kernel.
pub const BUFFERS: usize = 3;
/// At most this many buffers wait in the kernel (one being sent, one next): a newer frame never
/// waits behind more than one older one.
pub const MAX_QUEUED: usize = 2;
/// Figures are logged this often while the host streams.
const LOG_EVERY: Duration = Duration::from_secs(10);
/// With nothing to send, the loop wakes this often (to see `stop`).
const IDLE_WAKE: Duration = Duration::from_millis(250);

/// An event of the UVC function.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Event {
    Connect,
    Disconnect,
    StreamOn,
    StreamOff,
    Setup(CtrlRequest),
    Data(Vec<u8>),
}

/// The video node of a UVC function (or a stand-in).
pub trait UvcIo: Send {
    /// What it is, for the status and log lines.
    fn describe(&self) -> String;
    /// Wait until an event may be pending or a sent buffer may be back, at most `timeout`.
    fn wait(&mut self, timeout: Duration) -> io::Result<()>;
    /// The next event, if any (never blocks).
    fn event(&mut self) -> io::Result<Option<Event>>;
    /// The answer to the last SETUP event.
    fn respond(&mut self, r: &Reply) -> io::Result<()>;
    /// Format and buffers for a stream; returns the number of buffers.
    fn start(&mut self, c: &Committed, buffers: usize) -> io::Result<usize>;
    /// Start sending (completes the host's alternate setting request).
    fn stream_on(&mut self) -> io::Result<()>;
    /// Stop sending and free the buffers.
    fn stop(&mut self) -> io::Result<()>;
    /// Shutdown while the host streams: let go of the buffers without stopping the stream.
    /// Closing the node then deactivates the function first (dwc2 completes its requests) and
    /// stops the stream after. A STREAMOFF first frees f_uvc's requests while dwc2 may still
    /// hold one (Linux 6.6), and the close then oopses in `dwc2_hsotg_complete_request` and
    /// leaves the UDC hung (seen on a Zero 2 W).
    fn shutdown(&mut self);
    /// A buffer back from the host, if any (never blocks), and whether it was aborted: the USB
    /// controller missed an isochronous transfer and the kernel gave back every queued buffer
    /// unsent (f_uvc's "VS request completed with status -61").
    fn dequeue(&mut self) -> io::Result<Option<(usize, bool)>>;
    /// Copy a frame into buffer `i`.
    fn fill(&mut self, i: usize, data: &[u8]) -> io::Result<()>;
    /// Hand buffer `i` with `len` bytes to the host.
    fn queue(&mut self, i: usize, len: usize) -> io::Result<()>;
}

/// The figures of the sink (`host` in `GET /api/camera`, the helper's `health`).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct HostStatus {
    /// `waiting` (no host has opened the camera), `streaming`, `error`.
    pub state: String,
    pub device: String,
    pub error: Option<String>,
    /// The host has the camera open, at this size and rate.
    pub streaming: bool,
    pub width: Option<u16>,
    pub height: Option<u16>,
    pub fps: Option<f32>,
    /// Frames handed to the host since start: new browser frames, a browser frame again (no
    /// newer one yet), the "no camera" picture.
    pub frames_sent: u64,
    pub repeats: u64,
    pub placeholder: u64,
    /// Buffers the kernel gave back unsent (a missed USB transfer), and pictures queued again
    /// at once for them.
    pub aborted: u64,
    pub resent: u64,
    /// Bytes of the new browser frames handed over.
    pub frame_bytes: u64,
    /// Browser frames not of the size the host asked for (dropped).
    pub wrong_size: u64,
    /// Times the host started streaming.
    pub streams: u64,
    /// Class requests answered.
    pub requests: u64,
    /// Last 10 s: browser capture to handed to the host (the browser's and this host's clocks:
    /// only meaningful when they agree), and arrival here to handed to the host.
    pub latency_ms_p50: Option<f32>,
    pub latency_ms_max: Option<f32>,
    pub queue_ms_p50: Option<f32>,
}

#[derive(Default)]
struct Window {
    latency: VecDeque<(Instant, f32)>,
    queue: VecDeque<(Instant, f32)>,
}

impl Window {
    fn prune(&mut self, now: Instant) {
        for q in [&mut self.latency, &mut self.queue] {
            while q.front().is_some_and(|x| now - x.0 > LOG_EVERY) {
                q.pop_front();
            }
        }
    }
}

fn median_max(v: &VecDeque<(Instant, f32)>) -> (Option<f32>, Option<f32>) {
    if v.is_empty() {
        return (None, None);
    }
    let mut s: Vec<f32> = v.iter().map(|x| x.1).collect();
    s.sort_by(f32::total_cmp);
    let r = |x: f32| (x * 10.0).round() / 10.0;
    (Some(r(s[s.len() / 2])), s.last().copied().map(r))
}

/// The newest browser frame, numbered as it came.
struct Slot {
    gen: u64,
    frame: Option<Arc<Frame>>,
}

struct Shared {
    slot: Mutex<Slot>,
    stop: AtomicBool,
    state: watch::Sender<HostState>,
    status: Mutex<HostStatus>,
    window: Mutex<Window>,
}

/// The camera the target sees (cheap to share).
pub struct Sink {
    sh: Arc<Shared>,
    thread: Mutex<Option<JoinHandle<()>>>,
    /// For [`Sink::resume`]: the frames in `bFrameIndex` order and the endpoint's maxpacket.
    frames: Vec<FrameSpec>,
    maxpacket: u32,
}

impl Sink {
    /// Start the thread on an opened device. `frames` in `bFrameIndex` order.
    pub fn start(io: Box<dyn UvcIo>, frames: Vec<FrameSpec>, maxpacket: u32) -> Arc<Self> {
        let device = io.describe();
        let sh = Arc::new(Shared {
            slot: Mutex::new(Slot {
                gen: 0,
                frame: None,
            }),
            stop: AtomicBool::new(false),
            state: watch::channel(HostState::default()).0,
            status: Mutex::new(HostStatus {
                state: "waiting".into(),
                device,
                ..Default::default()
            }),
            window: Mutex::new(Window::default()),
        });
        let me = Arc::new(Self {
            sh,
            thread: Mutex::new(None),
            frames,
            maxpacket,
        });
        me.spawn(io);
        me
    }

    fn spawn(&self, io: Box<dyn UvcIo>) {
        let s2 = self.sh.clone();
        let controls = Controls::new(self.frames.clone(), self.maxpacket);
        let thread = std::thread::Builder::new()
            .name("uvc".into())
            .spawn(move || Loop::new(io, controls, s2).run())
            .expect("spawn the UVC thread");
        *lock(&self.thread) = Some(thread);
    }

    /// Stop the thread and close the device, as at shutdown (no STREAMOFF while the host
    /// streams), before the gadget is unbound for a re-plug; [`Sink::resume`] starts it again
    /// on the new node. The same `Sink` stays with whoever holds it.
    pub fn pause(&self) {
        self.stop();
        self.sh.state.send_replace(HostState::default());
        let mut st = lock(&self.sh.status);
        st.streaming = false;
        st.state = "waiting".into();
    }

    /// Serve the camera again on `io` (the node of the function bound again).
    pub fn resume(&self, io: Box<dyn UvcIo>) {
        self.stop();
        self.sh.stop.store(false, Ordering::Release);
        {
            let mut st = lock(&self.sh.status);
            st.device = io.describe();
            st.error = None;
        }
        self.spawn(io);
    }

    /// The camera could not be served again: say why (`GET /api/camera`, the helper's health).
    pub fn fail(&self, why: String) {
        let mut st = lock(&self.sh.status);
        st.state = "error".into();
        st.error = Some(why);
    }

    /// The newest frame from the browser; the thread sends it at the next tick. Refused when
    /// the host streams another size.
    pub fn put(&self, f: Arc<Frame>) -> Result<(), CameraDrop> {
        let st = self.sh.state.borrow().clone();
        if st.streaming && (Some(f.width), Some(f.height)) != (st.width, st.height) {
            lock(&self.sh.status).wrong_size += 1;
            return Err(CameraDrop::WrongSize);
        }
        let mut s = lock(&self.sh.slot);
        s.gen += 1;
        s.frame = Some(f);
        Ok(())
    }

    /// What the host does (streaming, size, rate), on every change.
    pub fn host(&self) -> watch::Receiver<HostState> {
        self.sh.state.subscribe()
    }

    pub fn status(&self) -> HostStatus {
        let now = Instant::now();
        let mut s = lock(&self.sh.status).clone();
        let mut w = lock(&self.sh.window);
        w.prune(now);
        (s.latency_ms_p50, s.latency_ms_max) = median_max(&w.latency);
        s.queue_ms_p50 = median_max(&w.queue).0;
        s
    }

    /// Stop the thread; the device closes with it (the gadget then drops off the bus: only at
    /// shutdown).
    pub fn stop(&self) {
        self.sh.stop.store(true, Ordering::Release);
        if let Some(t) = lock(&self.thread).take() {
            let _ = t.join();
        }
    }
}

impl Drop for Sink {
    fn drop(&mut self) {
        self.stop();
    }
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// What a kernel buffer holds: a browser frame (by its slot number) or the placeholder.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Content {
    Empty,
    Frame(u64),
    Placeholder,
}

struct Stream {
    c: Committed,
    interval: Duration,
    next: Instant,
    free: Vec<usize>,
    queued: usize,
    /// Aborted buffers not sent again yet.
    resend: usize,
    held: Vec<(Content, usize)>,
    placeholder: Arc<Vec<u8>>,
    /// Slot number of the last browser frame handed over.
    last_gen: u64,
}

struct Loop {
    io: Box<dyn UvcIo>,
    controls: Controls,
    sh: Arc<Shared>,
    stream: Option<Stream>,
    placeholders: HashMap<(u16, u16), Arc<Vec<u8>>>,
    /// Counters at the last log line: new, repeated, placeholder, aborted, resent, new bytes.
    logged: [u64; 6],
    log_at: Instant,
    /// Errors already logged (each once).
    said: Vec<String>,
}

impl Loop {
    fn new(io: Box<dyn UvcIo>, controls: Controls, sh: Arc<Shared>) -> Self {
        Self {
            io,
            controls,
            sh,
            stream: None,
            placeholders: HashMap::new(),
            logged: [0; 6],
            log_at: Instant::now(),
            said: Vec::new(),
        }
    }

    fn warn(&mut self, what: String) {
        if !self.said.contains(&what) {
            tracing::warn!("camera: {what}");
            self.said.push(what.clone());
        }
        let mut s = lock(&self.sh.status);
        s.error = Some(what);
    }

    fn run(mut self) {
        tracing::info!(
            "camera: UVC function ready on {}; waiting for the host to open the camera",
            self.io.describe()
        );
        while !self.sh.stop.load(Ordering::Acquire) {
            let now = Instant::now();
            let timeout = match &self.stream {
                // Wake for the next frame, and soon after one was queued to take it back.
                Some(s) => {
                    let t = s.next.saturating_duration_since(now);
                    if s.queued > 0 {
                        t.min(Duration::from_millis(4))
                    } else {
                        t
                    }
                }
                None => IDLE_WAKE,
            };
            if let Err(e) = self.io.wait(timeout) {
                self.warn(format!("waiting on the device: {e}"));
                std::thread::sleep(Duration::from_millis(100));
            }
            for _ in 0..32 {
                match self.io.event() {
                    Ok(Some(ev)) => self.on_event(ev),
                    Ok(None) => break,
                    Err(e) => {
                        self.warn(format!("reading an event: {e}"));
                        break;
                    }
                }
            }
            if self.stream.is_some() {
                self.reclaim();
                self.tick(Instant::now());
            }
            self.log_figures();
        }
        if self.stream.is_some() {
            self.io.shutdown();
        }
        tracing::info!("camera: UVC function closed");
    }

    fn on_event(&mut self, ev: Event) {
        match ev {
            Event::Setup(r) => {
                let rep = self.controls.setup(&r);
                lock(&self.sh.status).requests += 1;
                tracing::trace!("camera: setup {r:?} -> {rep:?}");
                if let Err(e) = self.io.respond(&rep) {
                    self.warn(format!("answering a request: {e}"));
                }
            }
            Event::Data(d) => {
                if let Some(c) = self.controls.data_stage(&d) {
                    tracing::info!(
                        "camera: the host chose {}x{} at {:.1} fps",
                        c.width,
                        c.height,
                        c.fps()
                    );
                }
            }
            Event::StreamOn => self.stream_on(),
            Event::StreamOff => {
                tracing::info!("camera: the host stopped the stream");
                self.stream_off();
            }
            Event::Connect => tracing::info!("camera: host connected"),
            Event::Disconnect => {
                tracing::info!("camera: host disconnected");
                self.stream_off();
                self.controls.reset();
            }
        }
    }

    fn placeholder(&mut self, w: u16, h: u16) -> Arc<Vec<u8>> {
        self.placeholders
            .entry((w, h))
            .or_insert_with(|| Arc::new(placeholder_jpeg(w, h)))
            .clone()
    }

    fn stream_on(&mut self) {
        if self.stream.is_some() {
            self.stream_off();
        }
        let c = self.controls.stream();
        let placeholder = self.placeholder(c.width, c.height);
        let n = match self.io.start(&c, BUFFERS) {
            Ok(n) => n,
            Err(e) => {
                self.warn(format!("preparing {}x{}: {e}", c.width, c.height));
                0
            }
        };
        let interval = Duration::from_nanos(u64::from(c.interval.max(1)) * 100);
        let mut s = Stream {
            c,
            interval,
            next: Instant::now(),
            free: (0..n).rev().collect(),
            queued: 0,
            resend: 0,
            held: vec![(Content::Empty, 0); n],
            placeholder,
            last_gen: 0,
        };
        // A first frame before the stream starts, so the host gets a picture at once.
        self.send_one(&mut s, false);
        s.next = Instant::now() + interval;
        // Completes the host's SET_INTERFACE: always, even without buffers.
        if let Err(e) = self.io.stream_on() {
            self.warn(format!("starting the stream: {e}"));
        }
        tracing::info!(
            "camera: the host opened the camera: {}x{} at {:.1} fps",
            c.width,
            c.height,
            c.fps()
        );
        {
            let mut st = lock(&self.sh.status);
            st.streams += 1;
            st.state = "streaming".into();
            st.streaming = true;
            st.width = Some(c.width);
            st.height = Some(c.height);
            st.fps = Some(c.fps());
        }
        self.sh.state.send_replace(HostState {
            streaming: true,
            width: Some(c.width),
            height: Some(c.height),
            fps: Some((c.fps() * 100.0).round() / 100.0),
        });
        self.stream = Some(s);
        self.log_at = Instant::now();
    }

    fn stream_off(&mut self) {
        if self.stream.take().is_none() {
            return;
        }
        if let Err(e) = self.io.stop() {
            self.warn(format!("stopping the stream: {e}"));
        }
        {
            let mut st = lock(&self.sh.status);
            st.state = "waiting".into();
            st.streaming = false;
        }
        self.sh.state.send_replace(HostState::default());
    }

    fn reclaim(&mut self) {
        let Some(s) = self.stream.as_mut() else {
            return;
        };
        loop {
            match self.io.dequeue() {
                Ok(Some((i, aborted))) => {
                    if i < s.held.len() && !s.free.contains(&i) {
                        s.free.push(i);
                        s.queued = s.queued.saturating_sub(1);
                        if aborted {
                            // The host got none or part of it: send it again now rather than a
                            // frame period later.
                            s.resend += 1;
                            lock(&self.sh.status).aborted += 1;
                        }
                    }
                }
                Ok(None) => break,
                Err(e) => {
                    let w = format!("taking back a buffer: {e}");
                    if !self.said.contains(&w) {
                        tracing::warn!("camera: {w}");
                        self.said.push(w);
                    }
                    break;
                }
            }
        }
    }

    fn tick(&mut self, now: Instant) {
        let Some(mut s) = self.stream.take() else {
            return;
        };
        while s.resend > 0 {
            s.resend -= 1;
            if s.queued < MAX_QUEUED {
                self.send_one(&mut s, true);
            }
        }
        if now >= s.next {
            if s.queued < MAX_QUEUED {
                self.send_one(&mut s, false);
            }
            s.next += s.interval;
            if s.next < now {
                s.next = now + s.interval; // no burst to catch up
            }
        }
        self.stream = Some(s);
    }

    /// Fill a free buffer with the best picture and queue it (`resend`: for an aborted one).
    fn send_one(&mut self, s: &mut Stream, resend: bool) {
        let Some(i) = s.free.pop() else {
            return;
        };
        let (gen, frame) = {
            let sl = lock(&self.sh.slot);
            (sl.gen, sl.frame.clone())
        };
        let now = Instant::now();
        let usable = frame.filter(|f| {
            f.width == s.c.width
                && f.height == s.c.height
                && now.saturating_duration_since(f.received) < STALE
                && f.jpeg().len() <= s.c.max_bytes as usize
        });
        let (content, bytes): (Content, &[u8]) = match &usable {
            Some(f) => (Content::Frame(gen), f.jpeg()),
            None => (Content::Placeholder, s.placeholder.as_slice()),
        };
        let len = bytes.len();
        if s.held[i].0 != content {
            if let Err(e) = self.io.fill(i, bytes) {
                s.free.push(i);
                let w = format!("filling a buffer: {e}");
                if !self.said.contains(&w) {
                    tracing::warn!("camera: {w}");
                    self.said.push(w);
                }
                return;
            }
            s.held[i] = (content, len);
        }
        if let Err(e) = self.io.queue(i, s.held[i].1) {
            s.free.push(i);
            let w = format!("queueing a buffer: {e}");
            if !self.said.contains(&w) {
                tracing::warn!("camera: {w}");
                self.said.push(w);
            }
            return;
        }
        s.queued += 1;
        let mut st = lock(&self.sh.status);
        match (content, &usable) {
            (Content::Frame(g), Some(f)) if g != s.last_gen => {
                s.last_gen = g;
                st.frames_sent += 1;
                st.frame_bytes += len as u64;
                drop(st);
                let mut w = lock(&self.sh.window);
                let q = now.saturating_duration_since(f.received).as_secs_f32() * 1000.0;
                w.queue.push_back((now, q));
                if let Some(l) = wall_ms().checked_sub(f.capture_ms) {
                    if l < 10_000 {
                        w.latency.push_back((now, l as f32));
                    }
                }
            }
            _ if resend => st.resent += 1,
            (Content::Frame(_), _) => st.repeats += 1,
            _ => st.placeholder += 1,
        }
    }

    fn log_figures(&mut self) {
        let Some(s) = &self.stream else {
            return;
        };
        if self.log_at.elapsed() < LOG_EVERY {
            return;
        }
        self.log_at = Instant::now();
        let st = lock(&self.sh.status).clone();
        let now = [
            st.frames_sent,
            st.repeats,
            st.placeholder,
            st.aborted,
            st.resent,
            st.frame_bytes,
        ];
        let d: Vec<u64> = now
            .iter()
            .zip(self.logged)
            .map(|(a, b)| a.saturating_sub(b))
            .collect();
        self.logged = now;
        let mut w = lock(&self.sh.window);
        w.prune(Instant::now());
        let (lat, _) = median_max(&w.latency);
        let (q, _) = median_max(&w.queue);
        drop(w);
        tracing::info!(
            "camera: last 10 s: {} new frames (average {} KB), {} repeated, {} \"no camera\"; {} \
             aborted by the USB controller, {} sent again; latency median {}, here {}; {}x{} at \
             {:.1} fps; {}",
            d[0],
            d[5].checked_div(d[0]).map_or(0, |b| (b + 512) / 1024),
            d[1],
            d[2],
            d[3],
            d[4],
            lat.map_or("-".into(), |v| format!("{v:.0} ms")),
            q.map_or("-".into(), |v| format!("{v:.0} ms")),
            s.c.width,
            s.c.height,
            s.c.fps(),
            st.device
        );
    }
}

/// Milliseconds since the Unix epoch.
pub fn wall_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// The "no camera" picture: dark grey with a struck-through camera in the middle.
pub fn placeholder_jpeg(w: u16, h: u16) -> Vec<u8> {
    let (w, h) = (usize::from(w.max(16)), usize::from(h.max(16)));
    let mut px = vec![0u8; w * h * 3];
    let bg = [30u8, 35, 40];
    let fg = [90u8, 100, 112];
    for p in px.as_chunks_mut::<3>().0 {
        *p = bg;
    }
    let mut rect = |x0: usize, y0: usize, x1: usize, y1: usize| {
        for y in y0.min(h)..y1.min(h) {
            for x in x0.min(w)..x1.min(w) {
                px[(y * w + x) * 3..][..3].copy_from_slice(&fg);
            }
        }
    };
    let (cx, cy, u) = (w / 2, h / 2, (h / 24).max(2));
    // Body and lens.
    rect(cx - 5 * u, cy - 3 * u, cx + 2 * u, cy + 3 * u);
    rect(cx + 3 * u, cy - 2 * u, cx + 5 * u, cy + 2 * u);
    // The stroke: a diagonal of squares.
    let t = u.max(2);
    for k in 0..(12 * u) {
        let x = cx - 6 * u + k;
        let y = (cy + 6 * u).saturating_sub(k);
        rect(x, y.saturating_sub(t / 2), x + t / 2 + 1, y + t / 2);
    }
    compress_rgb(&px, w, h, 60).unwrap_or_default()
}

/// libjpeg-turbo, 4:2:0.
pub fn compress_rgb(px: &[u8], w: usize, h: usize, quality: i32) -> Option<Vec<u8>> {
    use turbojpeg_sys as tj;
    if px.len() < w * h * 3 {
        return None;
    }
    let mut buf: *mut u8 = std::ptr::null_mut();
    let mut size = 0;
    // SAFETY: the compressor reads w*h*3 bytes of `px` (checked above); the output buffer is
    // copied and freed; the handle is destroyed.
    unsafe {
        let c = tj::tj3Init(tj::TJINIT_TJINIT_COMPRESS as _);
        if c.is_null() {
            return None;
        }
        tj::tj3Set(
            c,
            tj::TJPARAM_TJPARAM_SUBSAMP as _,
            tj::TJSAMP_TJSAMP_420 as _,
        );
        tj::tj3Set(c, tj::TJPARAM_TJPARAM_QUALITY as _, quality);
        let r = tj::tj3Compress8(
            c,
            px.as_ptr(),
            w as _,
            0,
            h as _,
            tj::TJPF_TJPF_RGB as _,
            &mut buf,
            &mut size,
        );
        let out = (r == 0 && !buf.is_null())
            .then(|| std::slice::from_raw_parts(buf, size as usize).to_vec());
        if !buf.is_null() {
            tj::tj3Free(buf.cast());
        }
        tj::tj3Destroy(c);
        out
    }
}

// ---- the emulated host ----

/// What an emulated host received.
#[derive(Debug, Default)]
pub struct HostLog {
    /// Each buffer handed over: when, how long, its first bytes' checksum.
    pub frames: Vec<(Instant, usize, u64)>,
    pub responses: Vec<Reply>,
    /// Completions aborted (`NullHost::aborts`).
    pub aborted: usize,
    /// `stop` (STREAMOFF) and `shutdown` calls.
    pub stops: usize,
    pub shutdowns: usize,
}

/// `camera.device = "null"`: a host that probes and commits frame `frame` (1-based) at its
/// default interval, then streams, and takes every buffer about `transfer` after it was queued.
pub struct NullHost {
    events: VecDeque<Event>,
    bufs: Vec<Vec<u8>>,
    /// Size of each buffer (`dwMaxVideoFrameBufferSize`).
    buf_len: usize,
    in_flight: VecDeque<(usize, Instant)>,
    done: VecDeque<(usize, bool)>,
    /// Tests: this many next completions are aborted (with every other buffer in flight, as
    /// f_uvc does).
    pub aborts: Arc<std::sync::atomic::AtomicUsize>,
    streaming: bool,
    transfer: Duration,
    pub log: Arc<Mutex<HostLog>>,
}

impl NullHost {
    pub fn new(frame: u8, interval: u32) -> Self {
        use super::controls::{StreamingControl, SET_CUR, VS_COMMIT_CONTROL, VS_PROBE_CONTROL};
        let want = StreamingControl {
            format_index: 1,
            frame_index: frame,
            frame_interval: interval,
            ..Default::default()
        }
        .encode()
        .to_vec();
        let events = VecDeque::from(vec![
            Event::Connect,
            Event::Setup(CtrlRequest::streaming(SET_CUR, VS_PROBE_CONTROL, 34)),
            Event::Data(want.clone()),
            Event::Setup(CtrlRequest::streaming(
                super::controls::GET_CUR,
                VS_PROBE_CONTROL,
                34,
            )),
            Event::Setup(CtrlRequest::streaming(SET_CUR, VS_COMMIT_CONTROL, 34)),
            Event::Data(want),
            Event::StreamOn,
        ]);
        Self {
            events,
            bufs: Vec::new(),
            buf_len: 0,
            in_flight: VecDeque::new(),
            done: VecDeque::new(),
            streaming: false,
            transfer: Duration::from_millis(2),
            aborts: Arc::default(),
            log: Arc::default(),
        }
    }

    /// Script more events (tests).
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn push(&mut self, e: Event) {
        self.events.push_back(e);
    }

    fn complete(&mut self, now: Instant) {
        while let Some(&(i, at)) = self.in_flight.front() {
            if at > now {
                break;
            }
            self.in_flight.pop_front();
            let abort = self
                .aborts
                .try_update(Ordering::AcqRel, Ordering::Acquire, |n| n.checked_sub(1))
                .is_ok();
            if abort {
                lock(&self.log).aborted += 1;
                self.done.push_back((i, true));
                while let Some((j, _)) = self.in_flight.pop_front() {
                    self.done.push_back((j, true));
                }
                break;
            }
            self.done.push_back((i, false));
        }
    }
}

fn checksum(b: &[u8]) -> u64 {
    b.iter().fold(0xcbf2_9ce4_8422_2325u64, |h, &x| {
        (h ^ u64::from(x)).wrapping_mul(0x100_0000_01b3)
    })
}

impl UvcIo for NullHost {
    fn describe(&self) -> String {
        "an emulated host (camera.device = \"null\")".into()
    }
    fn wait(&mut self, timeout: Duration) -> io::Result<()> {
        if !self.events.is_empty() {
            return Ok(());
        }
        let now = Instant::now();
        let until = self
            .in_flight
            .front()
            .map_or(now + timeout, |x| x.1.min(now + timeout));
        std::thread::sleep(until.saturating_duration_since(now));
        Ok(())
    }
    fn event(&mut self) -> io::Result<Option<Event>> {
        Ok(self.events.pop_front())
    }
    fn respond(&mut self, r: &Reply) -> io::Result<()> {
        lock(&self.log).responses.push(r.clone());
        Ok(())
    }
    fn start(&mut self, c: &Committed, buffers: usize) -> io::Result<usize> {
        self.buf_len = c.max_bytes as usize;
        self.bufs = (0..buffers)
            .map(|_| Vec::with_capacity(self.buf_len))
            .collect();
        Ok(buffers)
    }
    fn stream_on(&mut self) -> io::Result<()> {
        self.streaming = true;
        Ok(())
    }
    fn stop(&mut self) -> io::Result<()> {
        lock(&self.log).stops += 1;
        self.streaming = false;
        self.in_flight.clear();
        self.done.clear();
        self.bufs.clear();
        Ok(())
    }
    fn shutdown(&mut self) {
        lock(&self.log).shutdowns += 1;
        self.streaming = false;
    }
    fn dequeue(&mut self) -> io::Result<Option<(usize, bool)>> {
        self.complete(Instant::now());
        Ok(self.done.pop_front())
    }
    fn fill(&mut self, i: usize, data: &[u8]) -> io::Result<()> {
        let b = self
            .bufs
            .get_mut(i)
            .ok_or_else(|| io::Error::from_raw_os_error(libc::EINVAL))?;
        if data.len() > self.buf_len {
            return Err(io::Error::from_raw_os_error(libc::EINVAL));
        }
        b.clear();
        b.extend_from_slice(data);
        Ok(())
    }
    fn queue(&mut self, i: usize, len: usize) -> io::Result<()> {
        let b = self
            .bufs
            .get(i)
            .ok_or_else(|| io::Error::from_raw_os_error(libc::EINVAL))?;
        let now = Instant::now();
        lock(&self.log)
            .frames
            .push((now, len, checksum(&b[..len.min(b.len())])));
        let start = self.in_flight.back().map_or(now, |x| x.1.max(now));
        self.in_flight.push_back((i, start + self.transfer));
        Ok(())
    }
}

// ---- the real device ----

pub use v4l2::{find_node, V4l2Uvc};

mod v4l2 {
    use super::*;
    use crate::video::v4l2::sys::*;
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    use std::path::{Path, PathBuf};

    const EVENT_BASE: u32 = 0x0800_0000; // V4L2_EVENT_PRIVATE_START
    const UVC_EVENT_CONNECT: u32 = EVENT_BASE;
    const UVC_EVENT_DISCONNECT: u32 = EVENT_BASE + 1;
    const UVC_EVENT_STREAMON: u32 = EVENT_BASE + 2;
    const UVC_EVENT_STREAMOFF: u32 = EVENT_BASE + 3;
    const UVC_EVENT_SETUP: u32 = EVENT_BASE + 4;
    const UVC_EVENT_DATA: u32 = EVENT_BASE + 5;

    /// `struct uvc_request_data` (`linux/usb/g_uvc.h`).
    #[repr(C)]
    struct UvcRequestData {
        length: i32,
        data: [u8; 60],
    }
    const _: () = assert!(std::mem::size_of::<UvcRequestData>() == 64);
    /// `_IOW('U', 1, struct uvc_request_data)`.
    pub const UVCIOC_SEND_RESPONSE: u32 = (1 << 30) | (64 << 16) | ((b'U' as u32) << 8) | 1;
    const _: () = assert!(UVCIOC_SEND_RESPONSE == 0x4040_5501);

    struct Mapped {
        ptr: *mut u8,
        len: usize,
    }

    /// The UVC function's video node (`g_uvc`).
    pub struct V4l2Uvc {
        fd: OwnedFd,
        path: PathBuf,
        bufs: Vec<Mapped>,
    }

    // SAFETY: the mappings are only touched by the thread that owns this value.
    unsafe impl Send for V4l2Uvc {}

    /// The video node of the UVC function of the gadget bound to `udc`:
    /// `<udc_root>/<udc>/device/gadget*/video4linux/video*` (never by number: a Pi has a
    /// dozen codec nodes).
    pub fn find_node(udc_root: &Path, udc: &str, dev_root: &Path) -> Option<PathBuf> {
        let dev = udc_root.join(udc).join("device");
        let mut gadgets: Vec<PathBuf> = std::fs::read_dir(&dev)
            .ok()?
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().starts_with("gadget"))
            .map(|e| e.path())
            .collect();
        gadgets.sort();
        for g in gadgets {
            let mut v: Vec<String> = std::fs::read_dir(g.join("video4linux"))
                .into_iter()
                .flatten()
                .flatten()
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .filter(|n| n.starts_with("video"))
                .collect();
            v.sort();
            if let Some(n) = v.into_iter().next() {
                return Some(dev_root.join(n));
            }
        }
        None
    }

    impl V4l2Uvc {
        /// Open the node and subscribe to the UVC events. Subscribing to SETUP (last) is what
        /// lets the gadget onto the bus.
        pub fn open(path: &Path) -> io::Result<Self> {
            let c = std::ffi::CString::new(path.as_os_str().as_encoded_bytes())
                .map_err(|_| io::Error::from_raw_os_error(libc::EINVAL))?;
            // SAFETY: plain open(2) of a NUL-terminated path.
            let fd = unsafe {
                libc::open(
                    c.as_ptr(),
                    libc::O_RDWR | libc::O_NONBLOCK | libc::O_CLOEXEC,
                )
            };
            if fd < 0 {
                return Err(io::Error::last_os_error());
            }
            // SAFETY: a fresh descriptor we own.
            let fd = unsafe { OwnedFd::from_raw_fd(fd) };
            let mut cap = v4l2_capability::default();
            // SAFETY: QUERYCAP fills a v4l2_capability.
            unsafe { xioctl(fd.as_raw_fd(), VIDIOC_QUERYCAP, &mut cap) }?;
            let driver = cstr(&cap.driver);
            if driver != "g_uvc" {
                return Err(io::Error::other(format!(
                    "{} is a {driver:?} device, not the UVC gadget function",
                    path.display()
                )));
            }
            for t in [
                UVC_EVENT_CONNECT,
                UVC_EVENT_DISCONNECT,
                UVC_EVENT_STREAMON,
                UVC_EVENT_STREAMOFF,
                UVC_EVENT_DATA,
                UVC_EVENT_SETUP,
            ] {
                let mut s = v4l2_event_subscription {
                    type_: t,
                    ..Default::default()
                };
                // SAFETY: SUBSCRIBE_EVENT reads a v4l2_event_subscription.
                unsafe { xioctl(fd.as_raw_fd(), VIDIOC_SUBSCRIBE_EVENT, &mut s) }?;
            }
            Ok(Self {
                fd,
                path: path.to_owned(),
                bufs: Vec::new(),
            })
        }

        fn raw(&self) -> i32 {
            self.fd.as_raw_fd()
        }

        fn unmap(&mut self) {
            for m in self.bufs.drain(..) {
                // SAFETY: the mapping came from mmap with this length.
                unsafe { libc::munmap(m.ptr.cast(), m.len) };
            }
        }

        fn reqbufs(&mut self, n: u32) -> io::Result<u32> {
            let mut r = v4l2_requestbuffers {
                count: n,
                type_: V4L2_BUF_TYPE_VIDEO_OUTPUT,
                memory: V4L2_MEMORY_MMAP,
                ..Default::default()
            };
            // SAFETY: REQBUFS takes a v4l2_requestbuffers.
            unsafe { xioctl(self.raw(), VIDIOC_REQBUFS, &mut r) }?;
            Ok(r.count)
        }

        fn stream_type(&self, req: u32) -> io::Result<()> {
            let mut t: i32 = V4L2_BUF_TYPE_VIDEO_OUTPUT as i32;
            // SAFETY: STREAMON/OFF take an int.
            unsafe { xioctl(self.raw(), req, &mut t) }
        }
    }

    impl Drop for V4l2Uvc {
        fn drop(&mut self) {
            self.unmap();
        }
    }

    impl UvcIo for V4l2Uvc {
        fn describe(&self) -> String {
            self.path.display().to_string()
        }

        /// `select` on the exception set only: `poll` would report the queue's POLLERR while
        /// it is not streaming and spin. Events raise POLLPRI; buffers are polled by `dequeue`.
        fn wait(&mut self, timeout: Duration) -> io::Result<()> {
            let fd = self.raw();
            if fd as usize >= libc::FD_SETSIZE {
                std::thread::sleep(timeout.min(Duration::from_millis(5)));
                return Ok(());
            }
            // SAFETY: an fd_set on the stack, zeroed and set with a descriptor below
            // FD_SETSIZE; select(2) with a timeval.
            unsafe {
                let mut ex: libc::fd_set = std::mem::zeroed();
                libc::FD_ZERO(&mut ex);
                libc::FD_SET(fd, &mut ex);
                let mut tv = libc::timeval {
                    tv_sec: timeout.as_secs() as _,
                    tv_usec: timeout.subsec_micros() as _,
                };
                let r = libc::select(
                    fd + 1,
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    &mut ex,
                    &mut tv,
                );
                if r < 0 {
                    let e = io::Error::last_os_error();
                    if e.kind() != io::ErrorKind::Interrupted {
                        return Err(e);
                    }
                }
            }
            Ok(())
        }

        fn event(&mut self) -> io::Result<Option<Event>> {
            let mut ev = v4l2_event::default();
            // SAFETY: DQEVENT fills a v4l2_event.
            match unsafe { xioctl(self.raw(), VIDIOC_DQEVENT, &mut ev) } {
                Ok(()) => {}
                Err(e) if e.raw_os_error() == Some(libc::ENOENT) => return Ok(None),
                Err(e) => return Err(e),
            }
            // SAFETY: `u` is 64 bytes of plain data.
            let u: [u8; 64] = unsafe { std::mem::transmute(ev.u) };
            Ok(Some(match ev.type_ {
                UVC_EVENT_CONNECT => Event::Connect,
                UVC_EVENT_DISCONNECT => Event::Disconnect,
                UVC_EVENT_STREAMON => Event::StreamOn,
                UVC_EVENT_STREAMOFF => Event::StreamOff,
                UVC_EVENT_SETUP => match CtrlRequest::parse(&u) {
                    Some(r) => Event::Setup(r),
                    None => return Ok(None),
                },
                UVC_EVENT_DATA => {
                    let n = i32::from_ne_bytes([u[0], u[1], u[2], u[3]]).clamp(0, 60) as usize;
                    Event::Data(u[4..4 + n].to_vec())
                }
                _ => return Ok(None),
            }))
        }

        fn respond(&mut self, r: &Reply) -> io::Result<()> {
            let mut d = UvcRequestData {
                length: 0,
                data: [0; 60],
            };
            match r {
                Reply::Data(v) => {
                    let n = v.len().min(60);
                    d.data[..n].copy_from_slice(&v[..n]);
                    d.length = n as i32;
                }
                Reply::Accept(n) => d.length = i32::from(*n),
                Reply::Stall => d.length = -libc::EL2HLT,
            }
            // SAFETY: UVCIOC_SEND_RESPONSE reads a uvc_request_data.
            unsafe { xioctl(self.raw(), UVCIOC_SEND_RESPONSE, &mut d) }
        }

        fn start(&mut self, c: &Committed, buffers: usize) -> io::Result<usize> {
            self.unmap();
            let mut f = v4l2_format {
                type_: V4L2_BUF_TYPE_VIDEO_OUTPUT,
                ..Default::default()
            };
            f.fmt.pix = v4l2_pix_format {
                width: u32::from(c.width),
                height: u32::from(c.height),
                pixelformat: V4L2_PIX_FMT_MJPEG,
                field: V4L2_FIELD_NONE,
                sizeimage: c.max_bytes,
                ..Default::default()
            };
            // SAFETY: S_FMT takes a v4l2_format.
            unsafe { xioctl(self.raw(), VIDIOC_S_FMT, &mut f) }?;
            let n = self.reqbufs(buffers as u32)? as usize;
            for i in 0..n {
                let mut b = v4l2_buffer {
                    index: i as u32,
                    type_: V4L2_BUF_TYPE_VIDEO_OUTPUT,
                    memory: V4L2_MEMORY_MMAP,
                    ..Default::default()
                };
                // SAFETY: QUERYBUF fills a v4l2_buffer.
                unsafe { xioctl(self.raw(), VIDIOC_QUERYBUF, &mut b) }?;
                // SAFETY: `offset` is the member QUERYBUF set for MMAP buffers.
                let off = unsafe { b.m.offset };
                // SAFETY: mapping the buffer the driver described, shared, read-write.
                let p = unsafe {
                    libc::mmap(
                        std::ptr::null_mut(),
                        b.length as usize,
                        libc::PROT_READ | libc::PROT_WRITE,
                        libc::MAP_SHARED,
                        self.raw(),
                        off as libc::off_t,
                    )
                };
                if p == libc::MAP_FAILED {
                    return Err(io::Error::last_os_error());
                }
                self.bufs.push(Mapped {
                    ptr: p.cast(),
                    len: b.length as usize,
                });
            }
            Ok(n)
        }

        fn stream_on(&mut self) -> io::Result<()> {
            self.stream_type(VIDIOC_STREAMON)
        }

        fn stop(&mut self) -> io::Result<()> {
            let r = self.stream_type(VIDIOC_STREAMOFF);
            self.unmap();
            let _ = self.reqbufs(0);
            r
        }

        fn shutdown(&mut self) {
            self.unmap();
        }

        fn dequeue(&mut self) -> io::Result<Option<(usize, bool)>> {
            let mut b = v4l2_buffer {
                type_: V4L2_BUF_TYPE_VIDEO_OUTPUT,
                memory: V4L2_MEMORY_MMAP,
                ..Default::default()
            };
            // SAFETY: DQBUF fills a v4l2_buffer.
            match unsafe { xioctl(self.raw(), VIDIOC_DQBUF, &mut b) } {
                Ok(()) => Ok(Some((b.index as usize, b.flags & V4L2_BUF_FLAG_ERROR != 0))),
                Err(e) if e.raw_os_error() == Some(libc::EAGAIN) => Ok(None),
                // Not streaming (any more): nothing to take back.
                Err(e) if e.raw_os_error() == Some(libc::EINVAL) => Ok(None),
                Err(e) => Err(e),
            }
        }

        fn fill(&mut self, i: usize, data: &[u8]) -> io::Result<()> {
            let m = self
                .bufs
                .get(i)
                .ok_or_else(|| io::Error::from_raw_os_error(libc::EINVAL))?;
            if data.len() > m.len {
                return Err(io::Error::other(format!(
                    "a {} byte frame does not fit a {} byte buffer",
                    data.len(),
                    m.len
                )));
            }
            // SAFETY: the mapping is `m.len` bytes long and not in use by the kernel (the buffer
            // is not queued).
            unsafe { std::ptr::copy_nonoverlapping(data.as_ptr(), m.ptr, data.len()) };
            Ok(())
        }

        fn queue(&mut self, i: usize, len: usize) -> io::Result<()> {
            let mut b = v4l2_buffer {
                index: i as u32,
                type_: V4L2_BUF_TYPE_VIDEO_OUTPUT,
                memory: V4L2_MEMORY_MMAP,
                bytesused: len as u32,
                field: V4L2_FIELD_NONE,
                ..Default::default()
            };
            // SAFETY: QBUF takes a v4l2_buffer.
            unsafe { xioctl(self.raw(), VIDIOC_QBUF, &mut b) }
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn node_is_found_below_the_udc_not_by_number() {
            let d = tempfile::tempdir().unwrap();
            let udc = d.path().join("udc");
            std::fs::create_dir_all(udc.join("3f980000.usb/device/gadget.0/video4linux/video3"))
                .unwrap();
            std::fs::create_dir_all(udc.join("3f980000.usb/device/driver")).unwrap();
            assert_eq!(
                find_node(&udc, "3f980000.usb", Path::new("/dev")),
                Some(PathBuf::from("/dev/video3"))
            );
            assert_eq!(find_node(&udc, "other", Path::new("/dev")), None);
            std::fs::create_dir_all(udc.join("x.usb/device/gadget")).unwrap();
            assert_eq!(find_node(&udc, "x.usb", Path::new("/dev")), None);
        }

        #[test]
        fn a_node_that_is_not_the_uvc_gadget_is_refused() {
            // /dev/null is not a V4L2 device at all.
            assert!(V4l2Uvc::open(Path::new("/dev/null")).is_err());
            assert!(V4l2Uvc::open(Path::new("/nonexistent/video0")).is_err());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::controls::{
        StreamingControl, GET_CUR, SET_CUR, VS_COMMIT_CONTROL, VS_PROBE_CONTROL,
    };
    use super::*;

    fn frames() -> Vec<FrameSpec> {
        vec![
            FrameSpec {
                width: 640,
                height: 480,
                intervals: vec![333_333, 666_666],
                max_bytes: 153_600,
            },
            FrameSpec {
                width: 320,
                height: 240,
                intervals: vec![333_333],
                max_bytes: 65_536,
            },
        ]
    }

    pub(crate) fn jpeg(w: u16, h: u16, shade: u8) -> Vec<u8> {
        let px = vec![shade; usize::from(w) * usize::from(h) * 3];
        compress_rgb(&px, usize::from(w), usize::from(h), 50).unwrap()
    }

    fn frame(w: u16, h: u16, shade: u8) -> Arc<Frame> {
        let j = jpeg(w, h, shade);
        Arc::new(Frame::new(1, w, h, wall_ms(), &j))
    }

    fn wait_until(within: Duration, mut f: impl FnMut() -> bool) -> bool {
        let t = Instant::now();
        while !f() {
            if t.elapsed() > within {
                return false;
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        true
    }

    #[test]
    fn placeholder_is_a_jpeg_of_the_size() {
        for (w, h) in [(1280u16, 720u16), (640, 480), (320, 240)] {
            let j = placeholder_jpeg(w, h);
            assert!(crate::video::jpeg::is_complete(&j), "{w}x{h}");
            assert_eq!(
                crate::video::jpeg::dimensions(&j),
                Some((u32::from(w), u32::from(h)))
            );
            assert!(j.len() < 64 * 1024, "{} bytes", j.len());
        }
    }

    /// A buffer the USB controller aborted (f_uvc gives back every queued buffer unsent after a
    /// missed isochronous transfer) is queued again at once with the newest picture, not a
    /// frame period later; it is counted as aborted and sent again, not as a repeat.
    #[test]
    fn aborted_buffers_are_sent_again_at_once() {
        let host = NullHost::new(2, 333_333);
        let log = host.log.clone();
        let aborts = host.aborts.clone();
        let sink = Sink::start(Box::new(host), frames(), 1024);
        let mut st = sink.host();
        assert!(wait_until(Duration::from_secs(2), || st
            .borrow_and_update()
            .streaming));
        let f = frame(320, 240, 120);
        let want = checksum(f.jpeg());
        sink.put(f).unwrap();
        assert!(wait_until(Duration::from_secs(1), || lock(&log)
            .frames
            .iter()
            .any(|x| x.2 == want)));
        let before = lock(&log).frames.len();
        aborts.store(1, Ordering::Release);
        assert!(wait_until(Duration::from_secs(1), || lock(&log).aborted == 1));
        let t = Instant::now();
        assert!(wait_until(Duration::from_secs(1), || lock(&log)
            .frames
            .len()
            > before));
        let l = lock(&log);
        let again = l.frames[before..]
            .iter()
            .find(|x| x.0 >= t - Duration::from_millis(5))
            .copied()
            .or(l.frames.last().copied())
            .unwrap();
        drop(l);
        assert_eq!(again.2, want, "the newest picture again");
        let gap = again.0.saturating_duration_since(t);
        assert!(
            gap < Duration::from_millis(15),
            "queued again after {gap:?} (frame period 33 ms)"
        );
        let s = sink.status();
        assert!(s.aborted >= 1 && s.resent >= 1, "{s:?}");
        assert!(s.frame_bytes > 0, "{s:?}");
        sink.stop();
        // Stopped while the host streams: no STREAMOFF of our own (see `UvcIo::shutdown`).
        let l = lock(&log);
        assert_eq!((l.stops, l.shutdowns), (0, 1));
    }

    /// The emulated host probes and commits frame 2, the sink answers, streams the placeholder
    /// until a browser frame of the right size comes, repeats it while nothing newer comes,
    /// and goes back to the placeholder when it is stale. A wrong size is refused.
    #[test]
    fn streams_newest_frame_then_repeats_then_placeholder() {
        let host = NullHost::new(2, 333_333);
        let log = host.log.clone();
        let sink = Sink::start(Box::new(host), frames(), 1024);
        let mut st = sink.host();
        assert!(wait_until(Duration::from_secs(2), || st
            .borrow_and_update()
            .streaming));
        let s = st.borrow().clone();
        assert_eq!((s.width, s.height), (Some(320), Some(240)));
        assert!((s.fps.unwrap() - 30.0).abs() < 0.1);
        {
            let l = lock(&log);
            // SET_CUR probe accepted, GET_CUR probe answered with frame 2, SET_CUR commit.
            assert_eq!(l.responses[0], Reply::Accept(34));
            let Reply::Data(d) = &l.responses[1] else {
                panic!("{:?}", l.responses)
            };
            let c = StreamingControl::decode(d).unwrap();
            assert_eq!((c.frame_index, c.max_video_frame_size), (2, 65_536));
            assert_eq!(l.responses[2], Reply::Accept(34));
        }
        std::thread::sleep(Duration::from_millis(150));
        let ph = checksum(&placeholder_jpeg(320, 240));
        assert!(lock(&log).frames.iter().all(|f| f.2 == ph));
        assert_eq!(sink.put(frame(640, 480, 10)), Err(CameraDrop::WrongSize));
        let f = frame(320, 240, 200);
        let want = checksum(f.jpeg());
        sink.put(f).unwrap();
        assert!(wait_until(Duration::from_millis(300), || lock(&log)
            .frames
            .iter()
            .any(|x| x.2 == want)));
        // About 30 buffers a second, the same frame again while nothing newer comes.
        std::thread::sleep(Duration::from_millis(500));
        let s1 = sink.status();
        assert_eq!(s1.frames_sent, 1, "{s1:?}");
        assert!(s1.repeats >= 10, "{s1:?}");
        assert_eq!(s1.wrong_size, 1);
        assert!(s1.queue_ms_p50.unwrap() < 50.0, "{s1:?}");
        // Stale after a second: the placeholder again.
        std::thread::sleep(STALE);
        let n = lock(&log).frames.len();
        std::thread::sleep(Duration::from_millis(200));
        let l = lock(&log);
        assert!(l.frames[n..].iter().all(|f| f.2 == ph));
        let rate = l.frames.len() as f64
            / l.frames
                .last()
                .unwrap()
                .0
                .duration_since(l.frames[0].0)
                .as_secs_f64();
        assert!((24.0..=36.0).contains(&rate), "{rate} frames/s");
        drop(l);
        sink.stop();
    }

    /// A host that changes its mind: STREAMOFF, a new commit, STREAMON at another size; a
    /// disconnect resets the controls. The latest frame wins: of a burst only the newest goes.
    #[test]
    fn restream_at_another_size_and_latest_frame_wins() {
        let mut host = NullHost::new(1, 333_333);
        let want2 = StreamingControl {
            format_index: 1,
            frame_index: 2,
            frame_interval: 333_333,
            ..Default::default()
        };
        host.push(Event::StreamOff);
        host.push(Event::Setup(CtrlRequest::streaming(
            SET_CUR,
            VS_COMMIT_CONTROL,
            34,
        )));
        host.push(Event::Data(want2.encode().to_vec()));
        host.push(Event::StreamOn);
        let log = host.log.clone();
        let sink = Sink::start(Box::new(host), frames(), 1024);
        let mut st = sink.host();
        assert!(wait_until(Duration::from_secs(2), || {
            let s = st.borrow_and_update().clone();
            s.streaming && s.width == Some(320)
        }));
        assert_eq!(sink.status().streams, 2);
        // A burst of 5 frames between two ticks: only the last reaches the host.
        let burst: Vec<Arc<Frame>> = (0..5).map(|i| frame(320, 240, 40 * i + 20)).collect();
        let sums: Vec<u64> = burst.iter().map(|f| checksum(f.jpeg())).collect();
        for f in burst {
            sink.put(f).unwrap();
        }
        assert!(wait_until(Duration::from_millis(300), || lock(&log)
            .frames
            .iter()
            .any(|x| x.2 == sums[4])));
        let l = lock(&log);
        assert!(!l.frames.iter().any(|x| sums[..4].contains(&x.2)));
        drop(l);
        assert_eq!(sink.status().frames_sent, 1);
        let _ = GET_CUR;
        let _ = VS_PROBE_CONTROL;
        sink.stop();
    }
}
