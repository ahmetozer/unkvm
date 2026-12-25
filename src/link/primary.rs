// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Ahmet OZER

//! The primary's side of the link (docs/link.md): the service that takes a helper's tunnel,
//! and [`LinkHid`], the HID backend whose calls go to the helper.
//!
//! Channel 2 (`control`) carries the unchanged binary control protocol
//! from the primary to the helper, whose control loop answers with its `hid`, `hid_stats` and
//! `pong` messages. The first message on a new link is release-all; a ping goes every 250 ms
//! (its pong gives the round trip; the helper's watchdog releases everything when they stop).

use super::proto::{
    FunctionsStatus, Health, Hello, HelperStatus, LinkMsg, ResetResult, FEATURE_DIGITIZER,
    FEATURE_HID_RESET, FEATURE_KEEP_AWAKE,
};
use crate::control::codec::{self, ClientMsg};
use crate::hid::keep_awake::{KeepAwake, Remote};
use crate::hid::{
    merge, HidBackend, HidEvent, HidState, HidStats, Key, MouseButton, PenSample, ResetDone,
    ResetError, ResetLevel, TouchFrame,
};
use crate::webrtc::tunnel::{STREAM_LINK, STREAM_LINK_CONTROL, STREAM_LINK_MEDIA, STREAM_LINK_MIC};
use crate::webrtc::{TunnelConn, TunnelEvent, TunnelOut};
use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::{mpsc, watch, Notify};

/// The primary pings the helper this often on `control`.
pub const PING_EVERY: Duration = Duration::from_millis(250);
/// Round trips are kept this long for p50/p99.
pub const RTT_WINDOW: Duration = Duration::from_secs(60);
/// Input moves into SCTP while less than this is waiting there; meanwhile moves merge in the
/// queue (keys and buttons never do and are never dropped).
pub const SEND_WINDOW: usize = 8 * 1024;
/// Most events waiting (only reached when the link stalls with keys held down by a script).
const QUEUE_MAX: usize = 8192;
/// How often the RTT figures in the status are refreshed.
const STATUS_EVERY: Duration = Duration::from_secs(2);
/// No message on `control` from the helper (it answers every ping) for this long: the link is
/// dead (the tunnel's idle timer alone does not see it: a stalled helper still sends ICE and
/// SCTP packets).
pub const DEAD_AFTER: Duration = Duration::from_secs(3);
/// Why the lights are not green while no helper is connected.
pub const NOT_CONNECTED: &str = "USB helper not connected";
/// A reset sent to the helper is given up after this long without its answer (an answer
/// comes within ~11 s: the helper bounds its own wait).
pub const RESET_ANSWER_TIMEOUT: Duration = Duration::from_secs(13);

/// A digitizer switch or save sent to the helper is given up after this long (the helper's
/// switch waits up to ~9 s for its host).
pub const DIGITIZER_ANSWER_TIMEOUT: Duration = Duration::from_secs(25);

/// A reset waiting for the helper's answer.
type ResetWaiter = tokio::sync::oneshot::Sender<Result<String, ResetError>>;

struct Queue {
    /// A helper is connected and said hello.
    up: bool,
    events: VecDeque<HidEvent>,
    /// The helper's last `hid` message.
    helper: HidState,
    /// The helper's hello lists [`FEATURE_HID_RESET`].
    can_reset: bool,
    /// The helper's unkvm version (for "update it").
    version: Option<String>,
    /// Resets to send on `link`.
    resets: VecDeque<(u64, ResetLevel)>,
    /// The helper's hello lists [`FEATURE_DIGITIZER`].
    can_digitizer: bool,
    /// Other requests to send on `link` (digitizer switch and save), answered like resets.
    requests: VecDeque<LinkMsg>,
    /// Resets sent, waiting for `hid_reset_result`.
    pending: HashMap<u64, ResetWaiter>,
    next_reset: u64,
}

struct Shared {
    q: Mutex<Queue>,
    /// Signalled when an event is queued.
    wake: Notify,
    state: watch::Sender<HidState>,
    stats: Mutex<HidStats>,
    sent: AtomicU64,
    merged: AtomicU64,
    dropped: AtomicU64,
}

/// The HID backend for functions that come from the helper. Its calls are queued and sent
/// over the link; with no helper connected they are dropped (and counted).
pub struct LinkHid {
    sh: Arc<Shared>,
}

impl LinkHid {
    fn new() -> Self {
        Self {
            sh: Arc::new(Shared {
                q: Mutex::new(Queue {
                    up: false,
                    events: VecDeque::new(),
                    helper: HidState::offline(),
                    can_reset: false,
                    version: None,
                    resets: VecDeque::new(),
                    can_digitizer: false,
                    requests: VecDeque::new(),
                    pending: HashMap::new(),
                    next_reset: 0,
                }),
                wake: Notify::new(),
                state: watch::channel(HidState::offline()).0,
                stats: Mutex::new(HidStats::default()),
                sent: AtomicU64::new(0),
                merged: AtomicU64::new(0),
                dropped: AtomicU64::new(0),
            }),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Queue> {
        self.sh.q.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn push(&self, ev: HidEvent) {
        let mut q = self.lock();
        if !q.up {
            self.sh.dropped.fetch_add(1, Ordering::Relaxed);
            return;
        }
        if let Some(back) = q.events.back_mut() {
            if merge(back, ev) {
                self.sh.merged.fetch_add(1, Ordering::Relaxed);
                return;
            }
        }
        if q.events.len() >= QUEUE_MAX {
            self.sh.dropped.fetch_add(1, Ordering::Relaxed);
            return;
        }
        q.events.push_back(ev);
        drop(q);
        self.sh.wake.notify_one();
    }

    fn publish(&self, q: &Queue) {
        let s = if q.up {
            q.helper.clone()
        } else {
            HidState::offline()
        };
        self.sh.state.send_if_modified(|old| {
            let d = *old != s;
            *old = s;
            d
        });
    }

    /// The link came up (a helper said hello) or went down. Either way the queue starts empty;
    /// resets not answered yet fail (their waiters are dropped).
    fn set_up(&self, up: bool) {
        let mut q = self.lock();
        q.up = up;
        q.events.clear();
        q.resets.clear();
        q.requests.clear();
        q.pending.clear();
        if !up {
            q.helper = HidState::offline();
            q.can_reset = false;
            q.can_digitizer = false;
        }
        self.publish(&q);
    }

    /// What the helper's hello said: its version and whether it answers `hid_reset`.
    fn set_helper_hello(&self, version: Option<String>, can_reset: bool) {
        let mut q = self.lock();
        q.version = version;
        q.can_reset = can_reset;
    }

    /// The next reset to send on `link`.
    fn take_reset(&self) -> Option<(u64, ResetLevel)> {
        self.lock().resets.pop_front()
    }

    /// What the helper's hello said about the digitizer requests.
    fn set_helper_digitizer(&self, can: bool) {
        self.lock().can_digitizer = can;
    }

    /// The next digitizer request to send on `link`.
    fn take_request(&self) -> Option<LinkMsg> {
        self.lock().requests.pop_front()
    }

    /// Queue a request (`make` gets its id) answered by a `digitizer_result`.
    fn request(
        &self,
        make: impl FnOnce(u64) -> LinkMsg,
        what: &str,
    ) -> Result<ResetDone, ResetError> {
        let (htx, hrx) = tokio::sync::oneshot::channel();
        let id = {
            let mut q = self.lock();
            if !q.up {
                return Err(ResetError::HelperNotConnected);
            }
            if !q.can_digitizer {
                return Err(ResetError::HelperUnsupported(format!(
                    "The USB helper runs unkvm {}, which cannot change pen & touch over the link; \
                     update unkvm on the helper",
                    q.version.as_deref().unwrap_or("?")
                )));
            }
            q.next_reset += 1;
            let id = q.next_reset;
            q.pending.insert(id, htx);
            q.requests.push_back(make(id));
            id
        };
        self.sh.wake.notify_one();
        let (tx, rx) = tokio::sync::oneshot::channel();
        let sh = self.sh.clone();
        let what = what.to_owned();
        tokio::spawn(async move {
            let r = match tokio::time::timeout(DIGITIZER_ANSWER_TIMEOUT, hrx).await {
                Ok(Ok(r)) => r,
                Ok(Err(_)) => Err(ResetError::Failed(format!(
                    "The USB helper disconnected before it answered ({what})"
                ))),
                Err(_) => {
                    sh.q.lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .pending
                        .remove(&id);
                    Err(ResetError::Failed(format!(
                        "The USB helper did not answer within {} s ({what})",
                        DIGITIZER_ANSWER_TIMEOUT.as_secs()
                    )))
                }
            };
            let _ = tx.send(r);
        });
        Ok(rx)
    }

    /// The helper's answer to a reset.
    fn on_reset_result(&self, r: ResetResult) {
        let w = self.lock().pending.remove(&r.id);
        match w {
            Some(w) => {
                let _ = w.send(r.into_result());
            }
            None => tracing::debug!("link: answer to reset {} that nobody waits for", r.id),
        }
    }

    fn set_helper_state(&self, s: HidState) {
        let mut q = self.lock();
        q.helper = s;
        self.publish(&q);
    }

    /// The connected helper's digitizer, from its last `hid` message.
    fn helper_digitizer(&self) -> Option<crate::hid::DigitizerCaps> {
        let q = self.lock();
        q.helper.digitizer.filter(|_| q.up)
    }

    fn take(&self) -> Option<HidEvent> {
        self.lock().events.pop_front()
    }

    fn queued(&self) -> usize {
        self.lock().events.len()
    }
}

impl HidBackend for LinkHid {
    fn key(&self, key: Key, down: bool) {
        self.push(HidEvent::Key { key, down });
    }
    fn mouse_button(&self, button: MouseButton, down: bool) {
        self.push(HidEvent::MouseButton { button, down });
    }
    fn mouse_abs(&self, x: i16, y: i16) {
        self.push(HidEvent::MouseAbs { x, y });
    }
    fn mouse_rel(&self, dx: i8, dy: i8) {
        self.push(HidEvent::MouseRel { dx, dy });
    }
    fn wheel(&self, dy: i8) {
        self.push(HidEvent::Wheel { dy });
    }
    /// Only to a helper whose state lists a pen (an older helper's has no `digitizer`).
    fn pen(&self, s: PenSample) {
        if self.helper_digitizer().is_some_and(|d| d.pen) {
            self.push(HidEvent::Pen(s));
        }
    }
    /// Only to a helper whose state lists a touchscreen.
    fn touch(&self, f: TouchFrame) {
        if self.helper_digitizer().is_some_and(|d| d.touch) {
            self.push(HidEvent::Touch(f));
        }
    }
    fn set_digitizer(&self, mode: crate::hid::DigitizerMode) -> Result<ResetDone, ResetError> {
        self.request(|id| LinkMsg::Digitizer { id, mode }, "pen & touch")
    }
    fn save_digitizer_remote(&self, mode: crate::hid::DigitizerMode) -> Option<ResetDone> {
        Some(
            self.request(
                |id| LinkMsg::DigitizerSave { id, mode },
                "saving pen & touch",
            )
            .unwrap_or_else(|e| {
                let (tx, rx) = tokio::sync::oneshot::channel();
                let _ = tx.send(Err(e));
                rx
            }),
        )
    }
    /// Release-all over the link (the last viewer left).
    fn clear(&self) {
        self.push(HidEvent::Clear);
    }
    fn state(&self) -> watch::Receiver<HidState> {
        self.sh.state.subscribe()
    }
    /// The helper's own counters (its `hid_stats`).
    fn stats(&self) -> HidStats {
        let mut s = self
            .sh
            .stats
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        if !self.lock().up {
            s.last_error = Some(NOT_CONNECTED.into());
            s.last_error_age_ms = None;
        }
        let q = self.lock();
        s.reset_by = Some("helper".into());
        if !q.up {
            s.reset_levels.clear();
            s.reset_note = Some(format!("{NOT_CONNECTED}: Reset HID is done by the helper"));
        } else if !q.can_reset {
            s.reset_levels.clear();
            s.reset_note = Some(helper_too_old(q.version.as_deref()));
        }
        s.can_reset = !s.reset_levels.is_empty();
        s
    }
    /// Sent to the helper, which resets its own backend and answers (docs/link.md "Reset
    /// HID"). No helper, or one too old to answer: refused at once, never a wait.
    fn reset(&self, level: ResetLevel) -> Result<ResetDone, ResetError> {
        let (htx, hrx) = tokio::sync::oneshot::channel();
        let id = {
            let mut q = self.lock();
            if !q.up {
                return Err(ResetError::HelperNotConnected);
            }
            if !q.can_reset {
                return Err(ResetError::HelperUnsupported(helper_too_old(
                    q.version.as_deref(),
                )));
            }
            q.next_reset += 1;
            let id = q.next_reset;
            q.pending.insert(id, htx);
            q.resets.push_back((id, level));
            id
        };
        self.sh.wake.notify_one();
        let (tx, rx) = tokio::sync::oneshot::channel();
        let sh = self.sh.clone();
        tokio::spawn(async move {
            let r = match tokio::time::timeout(RESET_ANSWER_TIMEOUT, hrx).await {
                Ok(Ok(r)) => r,
                Ok(Err(_)) => Err(ResetError::Failed(
                    "The USB helper disconnected before it answered the reset".into(),
                )),
                Err(_) => {
                    sh.q.lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .pending
                        .remove(&id);
                    Err(ResetError::Failed(format!(
                        "The USB helper did not answer the reset within {} s",
                        RESET_ANSWER_TIMEOUT.as_secs()
                    )))
                }
            };
            let _ = tx.send(r);
        });
        Ok(rx)
    }
}

/// Why a connected helper cannot reset.
fn helper_too_old(version: Option<&str>) -> String {
    format!(
        "The USB helper runs unkvm {}, which does not support Reset HID over the link; update \
         unkvm on the helper",
        version.unwrap_or("?")
    )
}

/// One input event as a control message.
fn encode(ev: HidEvent) -> Vec<u8> {
    codec::encode(&match ev {
        HidEvent::Key { key, down } => ClientMsg::Key { key, down },
        HidEvent::MouseButton { button, down } => ClientMsg::Button { button, down },
        HidEvent::MouseAbs { x, y } => ClientMsg::Abs { x, y },
        HidEvent::MouseRel { dx, dy } => ClientMsg::Rel(vec![(dx, dy)]),
        HidEvent::Wheel { dy } => ClientMsg::Wheel(dy),
        HidEvent::Pen(s) => ClientMsg::Pen(vec![s]),
        HidEvent::Touch(f) => ClientMsg::Touch(f),
        HidEvent::Clear => ClientMsg::ReleaseAll,
    })
}

#[derive(Default)]
struct Inner {
    /// Helper connections that said hello since start.
    connects: u64,
    /// Connected since, or lost since.
    since: Option<Instant>,
    connected: bool,
    rtt: VecDeque<(Instant, Duration)>,
    offered: Vec<String>,
    usb: Option<String>,
    version: Option<String>,
    address: Option<String>,
    error: Option<String>,
    health: Option<Health>,
    /// The tunnel being served.
    current: u64,
    /// The served tunnel once the helper said hello (microphone packets go there).
    out: Option<TunnelOut>,
    /// Microphone packets the engine dropped on earlier tunnels (old audio, link backed up).
    mic_dropped_before: u64,
    /// Camera frames replaced on earlier tunnels.
    camera_dropped_before: u64,
    /// Chunk sequence of camera frames on the link (pages restart theirs).
    camera_seq: u32,
    /// Whether the helper's keep-awake circles, from its last `keep_awake` message.
    ka_active: Option<bool>,
    /// The connected helper's hello lists keep-awake.
    ka_supported: bool,
}

impl Inner {
    /// Whether microphone packets reach a helper that plays them, or why not.
    fn mic_ready(&self) -> Result<(), String> {
        if !self.connected {
            return Err(NOT_CONNECTED.into());
        }
        if !self.offered.iter().any(|f| f == "microphone") {
            return Err(MIC_NOT_OFFERED.into());
        }
        Ok(())
    }

    /// Whether camera frames reach a helper with a camera, or why not.
    fn camera_ready(&self) -> Result<(), String> {
        if !self.connected {
            return Err(NOT_CONNECTED.into());
        }
        if !self.offered.iter().any(|f| f == "camera") {
            return Err(CAMERA_NOT_OFFERED.into());
        }
        Ok(())
    }
}

/// Why the camera has no destination while the helper is connected.
pub const CAMERA_NOT_OFFERED: &str = "the USB helper offers no camera (its gadget has no UVC \
     function: set [hid.otg] camera = true on the helper; or it runs an older unkvm)";

/// Why the microphone has no destination while the helper is connected.
pub const MIC_NOT_OFFERED: &str = "the USB helper offers no microphone (its gadget has no UAC2 \
     function: set [hid.otg] microphone = true on the helper; or it runs an older unkvm)";

/// The link service on the primary.
pub struct LinkPrimary {
    hid: Arc<LinkHid>,
    used: Vec<String>,
    watchdog_ms: u32,
    generation: u32,
    queue: mpsc::Sender<TunnelConn>,
    inner: Mutex<Inner>,
    status: watch::Sender<HelperStatus>,
    /// What the target does with the helper's camera (its `camera` messages).
    camera_host: watch::Sender<crate::camera::HostState>,
    /// `camera.link_kbps` in bytes a second (0: no limit): the tunnel paces camera chunks.
    camera_bps: std::sync::atomic::AtomicU64,
    /// Keep-awake's forwarding engine when the pointer comes from the helper.
    keep_awake: std::sync::OnceLock<Arc<KeepAwake>>,
    /// Virtual media requests for the helper (`/api/media` when the drive is the helper's).
    media: Arc<super::media::Forward>,
}

fn percentile(sorted: &[Duration], p: f64) -> Option<f64> {
    if sorted.is_empty() {
        return None;
    }
    let i = ((sorted.len() as f64 - 1.0) * p).round() as usize;
    Some((sorted[i].as_secs_f64() * 1000.0 * 100.0).round() / 100.0)
}

impl LinkPrimary {
    /// The service and the queue its tunnels arrive on (give it to [`LinkPrimary::run`]).
    pub fn new(
        cfg: &super::LinkConfig,
        plan: &super::Plan,
    ) -> (Arc<Self>, mpsc::Receiver<TunnelConn>) {
        let (tx, rx) = mpsc::channel(2);
        let used: Vec<String> = plan
            .helper_functions()
            .into_iter()
            .map(String::from)
            .collect();
        let me = Arc::new(Self {
            hid: Arc::new(LinkHid::new()),
            status: watch::channel(HelperStatus {
                functions: FunctionsStatus {
                    offered: vec![],
                    used: used.clone(),
                },
                error: Some(NOT_CONNECTED.into()),
                ..Default::default()
            })
            .0,
            used,
            watchdog_ms: cfg.watchdog_ms,
            generation: cfg.generation,
            queue: tx,
            inner: Mutex::new(Inner::default()),
            camera_host: watch::channel(crate::camera::HostState::default()).0,
            camera_bps: Default::default(),
            keep_awake: Default::default(),
            media: Default::default(),
        });
        (me, rx)
    }

    /// Forward keep-awake's settings to the helper, and its state back to `ka` (the pointer
    /// comes from the helper, which runs it). Once, before helpers connect.
    pub fn attach_keep_awake(&self, ka: Arc<KeepAwake>) {
        ka.set_remote(Remote::Disconnected);
        let _ = self.keep_awake.set(ka);
    }

    /// Virtual media done by the helper ([`super::media::routes`]).
    pub fn media(&self) -> Arc<super::media::Forward> {
        self.media.clone()
    }

    /// The backend for functions routed to the helper.
    pub fn hid(&self) -> Arc<LinkHid> {
        self.hid.clone()
    }

    /// What the remote gate needs to admit the helper.
    pub fn accept(&self) -> crate::remote::LinkAccept {
        crate::remote::LinkAccept {
            queue: self.queue.clone(),
            generation: self.generation,
        }
    }

    /// The status, on every change (the `helper` control message).
    pub fn status(&self) -> watch::Receiver<HelperStatus> {
        self.status.subscribe()
    }

    fn inner(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn snapshot_status(&self) -> HelperStatus {
        let mut i = self.inner();
        let now = Instant::now();
        while i
            .rtt
            .front()
            .is_some_and(|(t, _)| now.saturating_duration_since(*t) > RTT_WINDOW)
        {
            i.rtt.pop_front();
        }
        let mut r: Vec<Duration> = i.rtt.iter().map(|x| x.1).collect();
        r.sort();
        HelperStatus {
            connected: i.connected,
            since_s: i.since.map(|s| now.saturating_duration_since(s).as_secs()),
            rtt_ms_p50: if i.connected {
                percentile(&r, 0.5)
            } else {
                None
            },
            rtt_ms_p99: if i.connected {
                percentile(&r, 0.99)
            } else {
                None
            },
            reconnects: i.connects.saturating_sub(1),
            usb_state: i.usb.clone(),
            functions: FunctionsStatus {
                offered: i.offered.clone(),
                used: self.used.clone(),
            },
            version: i.version.clone(),
            address: i.address.clone(),
            error: i.error.clone(),
            events_sent: self.hid.sh.sent.load(Ordering::Relaxed),
            events_merged: self.hid.sh.merged.load(Ordering::Relaxed),
            events_dropped: self.hid.sh.dropped.load(Ordering::Relaxed),
        }
    }

    fn publish(&self) {
        let s = self.snapshot_status();
        self.status.send_if_modified(|old| {
            // since_s alone changing is not news.
            let mut a = old.clone();
            a.since_s = s.since_s;
            let d = a != s;
            *old = s;
            d
        });
    }

    /// A microphone packet ([`crate::mic::encode`]) for the helper; never waits. Sent only to
    /// a connected helper that offers the microphone ([`LinkPrimary::mic_ready`]); otherwise
    /// dropped with no destination. Once handed over, the engine may still drop it to keep the
    /// backlog small ([`LinkPrimary::mic_link_dropped`]).
    pub fn send_mic(&self, data: Vec<u8>) -> Result<(), crate::mic::MicDrop> {
        let out = {
            let i = self.inner();
            if i.mic_ready().is_err() {
                return Err(crate::mic::MicDrop::NoDestination);
            }
            i.out.clone()
        };
        match out {
            Some(o) if o.send_media(STREAM_LINK_MIC, data) => Ok(()),
            _ => Err(crate::mic::MicDrop::NoDestination),
        }
    }

    /// Whether microphone packets reach a helper that plays them, or why not.
    pub fn mic_ready(&self) -> Result<(), String> {
        self.inner().mic_ready()
    }

    /// Microphone packets dropped on the link to keep its backlog small (old audio first),
    /// since start.
    pub fn mic_link_dropped(&self) -> u64 {
        let i = self.inner();
        i.mic_dropped_before
            + i.out
                .as_ref()
                .map_or(0, |o| o.pressure().media_dropped.load(Ordering::Relaxed))
    }

    /// Microphone bytes waiting on the link now (held by the engine plus in SCTP).
    pub fn mic_backlog(&self) -> Option<usize> {
        self.inner()
            .out
            .as_ref()
            .map(|o| o.pressure().media_backlog.load(Ordering::Acquire))
    }

    /// A camera frame message for the helper; never waits. Latest frame wins on the link
    /// ([`TunnelOut::send_camera`]).
    pub fn send_camera(
        &self,
        _seq: u32,
        data: bytes::Bytes,
    ) -> Result<(), crate::camera::CameraDrop> {
        let (out, seq) = {
            let mut i = self.inner();
            if i.camera_ready().is_err() {
                return Err(crate::camera::CameraDrop::NoDestination);
            }
            i.camera_seq = i.camera_seq.wrapping_add(1);
            (i.out.clone(), i.camera_seq)
        };
        match out {
            Some(o) if o.send_camera(seq, data, self.camera_bps.load(Ordering::Relaxed)) => Ok(()),
            _ => Err(crate::camera::CameraDrop::NoDestination),
        }
    }

    /// Camera chunks go into the link at most at `bps` bytes a second (0: no limit).
    pub fn set_camera_bps(&self, bps: u64) {
        self.camera_bps.store(bps, Ordering::Relaxed);
    }

    pub fn camera_ready(&self) -> Result<(), String> {
        self.inner().camera_ready()
    }

    /// What the target does with the helper's camera.
    pub fn camera_host(&self) -> watch::Receiver<crate::camera::HostState> {
        self.camera_host.subscribe()
    }

    /// Camera frames replaced by newer ones before they went over the link, since start.
    pub fn camera_link_dropped(&self) -> u64 {
        let i = self.inner();
        i.camera_dropped_before
            + i.out
                .as_ref()
                .map_or(0, |o| o.pressure().camera_dropped.load(Ordering::Relaxed))
    }

    /// Camera bytes waiting on the link now.
    pub fn camera_backlog(&self) -> Option<usize> {
        self.inner()
            .out
            .as_ref()
            .map(|o| o.pressure().camera_backlog.load(Ordering::Acquire))
    }

    /// The helper's camera figures, from its last health message.
    pub fn helper_camera(&self) -> Option<crate::camera::uvc::HostStatus> {
        let i = self.inner();
        if !i.connected {
            return None;
        }
        i.health.as_ref().and_then(|h| h.camera.clone())
    }

    /// The helper's microphone player, from its last health message.
    pub fn helper_mic(&self) -> Option<crate::mic::player::PlayoutStatus> {
        let i = self.inner();
        if !i.connected {
            return None;
        }
        i.health.as_ref().and_then(|h| h.mic.clone())
    }

    /// `GET /api/link`: the status plus the helper's health.
    pub fn report(&self) -> serde_json::Value {
        let s = self.snapshot_status();
        let mut v = serde_json::to_value(&s).unwrap_or_default();
        v["health"] = serde_json::to_value(&self.inner().health).unwrap_or_default();
        v["watchdog_ms"] = self.watchdog_ms.into();
        v
    }

    /// Take helper tunnels until the engine drops the queue; a newer one replaces the older.
    pub async fn run(self: Arc<Self>, mut rx: mpsc::Receiver<TunnelConn>) {
        let mut cur: Option<tokio::task::JoinHandle<()>> = None;
        while let Some(conn) = rx.recv().await {
            if conn.kind != crate::remote::dial::Kind::Helper {
                conn.out.close();
                continue;
            }
            if let Some(h) = cur.take() {
                h.abort();
                let _ = h.await;
                self.lost("replaced by a newer helper dial");
            }
            self.inner().current = conn.id;
            let me = self.clone();
            cur = Some(tokio::spawn(async move { me.serve(conn).await }));
        }
    }

    fn lost(&self, why: &str) {
        let (was, traffic) = {
            let mut i = self.inner();
            let was = i.connected;
            if was {
                i.since = Some(Instant::now());
            }
            i.connected = false;
            let mut traffic = None;
            if let Some(o) = i.out.take() {
                i.mic_dropped_before += o.pressure().media_dropped.load(Ordering::Relaxed);
                i.camera_dropped_before += o.pressure().camera_dropped.load(Ordering::Relaxed);
                traffic = Some(o.pressure().traffic.summary());
            }
            i.rtt.clear();
            i.usb = None;
            i.ka_active = None;
            i.ka_supported = false;
            if i.error.is_none() {
                i.error = Some(NOT_CONNECTED.into());
            }
            (was, traffic)
        };
        self.hid.set_up(false);
        self.media.down();
        if let Some(k) = self.keep_awake.get() {
            k.set_remote(Remote::Disconnected);
        }
        self.camera_host
            .send_replace(crate::camera::HostState::default());
        if was {
            match traffic {
                Some(t) => tracing::warn!("link: helper lost: {why}; {t}"),
                None => tracing::warn!("link: helper lost: {why}"),
            }
        }
        self.publish();
    }

    async fn serve(self: Arc<Self>, mut conn: TunnelConn) {
        let out = conn.out.clone();
        let id = conn.id;
        let peer = conn.peer;
        let epoch = Instant::now();
        let mut ctrl_open = false;
        let mut hello: Option<Hello> = None;
        let mut ready = false;
        let mut backlogged = false;
        let mut ping = tokio::time::interval(PING_EVERY);
        ping.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let mut status_tick = tokio::time::interval(STATUS_EVERY);
        let mut dead = tokio::time::interval(Duration::from_millis(100));
        let mut last_rx = Instant::now();
        {
            let mut i = self.inner();
            i.address = Some(peer.to_string());
        }
        // Keep-awake's settings go to a helper that runs it, now and on every change.
        let mut ka_wire = self.keep_awake.get().map(|k| k.wire());
        let mut ka_ok = false;
        async fn changed<T>(r: &mut Option<watch::Receiver<T>>) -> bool {
            match r {
                Some(r) => r.changed().await.is_ok(),
                None => std::future::pending().await,
            }
        }
        let reason = loop {
            tokio::select! {
                ev = conn.events.recv() => {
                    let Some(ev) = ev else { break "engine gone".to_owned() };
                    match ev {
                        TunnelEvent::Closed(why) => break why,
                        TunnelEvent::Open(STREAM_LINK) => {
                            let h = LinkMsg::Hello(Hello {
                                link: super::VERSION,
                                use_: Some(self.used.clone()),
                                watchdog_ms: Some(self.watchdog_ms),
                                ..Default::default()
                            });
                            out.send(STREAM_LINK, false, h.to_json().into_bytes()).await;
                        }
                        TunnelEvent::Open(STREAM_LINK_CONTROL) => {
                            last_rx = Instant::now();
                            // A new link starts with release-all on both sides.
                            out.send(STREAM_LINK_CONTROL, true, codec::encode(&ClientMsg::ReleaseAll)).await;
                            ctrl_open = true;
                        }
                        TunnelEvent::Open(_) => {}
                        TunnelEvent::Data { stream, data, .. } => {
                            let n = data.len();
                            match stream {
                                STREAM_LINK => {
                                    if let Some(why) = self.on_link(&data, &mut hello, peer) {
                                        out.close();
                                        break why;
                                    }
                                }
                                STREAM_LINK_CONTROL => {
                                    last_rx = Instant::now();
                                    self.on_control(&data, epoch)
                                }
                                STREAM_LINK_MEDIA if ready => self.media.on_data(&data),
                                _ => {}
                            }
                            out.consumed(n);
                        }
                    }
                    if !ready && ctrl_open && hello.is_some() {
                        ready = true;
                        self.inner().out = Some(out.clone());
                        self.hid.set_up(true);
                        if let Some(h) = &hello {
                            self.media.up(out.clone(), h);
                        }
                        self.publish();
                        if let (Some(k), Some(rx), Some(h)) = (self.keep_awake.get(), ka_wire.as_mut(), hello.as_ref()) {
                            ka_ok = h.features.as_ref().is_some_and(|f| f.iter().any(|f| f == FEATURE_KEEP_AWAKE));
                            self.inner().ka_supported = ka_ok;
                            if ka_ok {
                                let active = self.inner().ka_active.unwrap_or(false);
                                k.set_remote(Remote::Up { active });
                                let w = rx.borrow_and_update().clone();
                                out.send(STREAM_LINK, false, LinkMsg::KeepAwake(w).to_json().into_bytes()).await;
                            } else {
                                k.set_remote(Remote::Unsupported(format!(
                                    "The USB helper runs unkvm {}, which does not support keep-awake; update unkvm on the helper",
                                    h.version.as_deref().unwrap_or("?")
                                )));
                            }
                        }
                    }
                }
                _ = ping.tick(), if ctrl_open => {
                    let t = epoch.elapsed().as_micros() as u64;
                    if !out.send(STREAM_LINK_CONTROL, true, codec::encode(&ClientMsg::Ping(t))).await {
                        break "tunnel gone".into();
                    }
                }
                _ = self.hid.sh.wake.notified(), if ready => {
                    backlogged = self.pump(&out).await;
                }
                _ = tokio::time::sleep(Duration::from_millis(5)), if ready && backlogged => {
                    backlogged = self.pump(&out).await;
                }
                ok = changed(&mut ka_wire), if ready && ka_ok => {
                    if !ok { ka_wire = None; continue; }
                    let w = ka_wire.as_mut().expect("some").borrow_and_update().clone();
                    out.send(STREAM_LINK, false, LinkMsg::KeepAwake(w).to_json().into_bytes()).await;
                }
                _ = status_tick.tick() => self.publish(),
                _ = dead.tick(), if ctrl_open => {
                    if last_rx.elapsed() >= DEAD_AFTER {
                        break format!("no answer from the helper for {} s", DEAD_AFTER.as_secs());
                    }
                }
            }
        };
        tracing::debug!("link: tunnel {id} served until: {reason}");
        out.close();
        if self.inner().current == id {
            self.lost(&reason);
        }
    }

    /// Move queued input into SCTP while it holds less than [`SEND_WINDOW`]. True when input
    /// is left waiting (retried shortly; moves merge meanwhile).
    async fn pump(&self, out: &TunnelOut) -> bool {
        while let Some((id, level)) = self.hid.take_reset() {
            let m = LinkMsg::HidReset { id, level };
            tracing::info!(
                "link: asking the helper to reset its HID ({})",
                level.name()
            );
            out.send(STREAM_LINK, false, m.to_json().into_bytes()).await;
        }
        while let Some(m) = self.hid.take_request() {
            tracing::info!("link: asking the helper: {}", m.to_json());
            out.send(STREAM_LINK, false, m.to_json().into_bytes()).await;
        }
        loop {
            if out.pressure().outbound.load(Ordering::Acquire) > SEND_WINDOW {
                return self.hid.queued() > 0;
            }
            let Some(ev) = self.hid.take() else {
                return false;
            };
            if !out.send(STREAM_LINK_CONTROL, true, encode(ev)).await {
                return false;
            }
            self.hid.sh.sent.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// A `link` message from the helper. `Some(why)` ends the link.
    fn on_link(
        &self,
        data: &[u8],
        hello: &mut Option<Hello>,
        peer: std::net::SocketAddr,
    ) -> Option<String> {
        match LinkMsg::parse(data)? {
            LinkMsg::Hello(h) => {
                let version = h.version.clone().unwrap_or_else(|| "?".into());
                if h.link != super::VERSION {
                    let why = format!(
                        "helper runs unkvm {version}, link version {}; this primary speaks link \
                         version {}: update one of them",
                        h.link,
                        super::VERSION
                    );
                    tracing::warn!("link: {why}");
                    self.inner().error = Some(why.clone());
                    self.publish();
                    return Some(why);
                }
                let offered = h.functions.as_ref().map(|f| f.names()).unwrap_or_default();
                let usb = h.usb.as_ref().map(|u| u.state.clone());
                {
                    let mut i = self.inner();
                    i.connects += 1;
                    i.connected = true;
                    i.since = Some(Instant::now());
                    i.offered = offered.clone();
                    i.usb = usb.clone();
                    i.version = Some(version.clone());
                    i.error = None;
                    // A missing microphone shows in the microphone's status only (the
                    // keyboard and mouse lights stay as they are).
                    for f in self
                        .used
                        .iter()
                        .filter(|f| *f != "microphone" && *f != "camera")
                    {
                        if !offered.contains(f) {
                            i.error = Some(format!("the helper does not offer the {f}"));
                        }
                    }
                }
                tracing::info!(
                    "link: helper {peer} connected: unkvm {version}, offers {}, USB {}",
                    if offered.is_empty() {
                        "nothing".into()
                    } else {
                        offered.join(", ")
                    },
                    usb.as_deref().unwrap_or("unknown")
                );
                self.hid.set_helper_hello(
                    Some(version),
                    h.features
                        .as_ref()
                        .is_some_and(|f| f.iter().any(|f| f == FEATURE_HID_RESET)),
                );
                self.hid.set_helper_digitizer(
                    h.features
                        .as_ref()
                        .is_some_and(|f| f.iter().any(|f| f == FEATURE_DIGITIZER)),
                );
                *hello = Some(h);
            }
            LinkMsg::HidResetResult(r) | LinkMsg::DigitizerResult(r) => self.hid.on_reset_result(r),
            // Primary to helper only.
            LinkMsg::HidReset { .. }
            | LinkMsg::KeepAwake(_)
            | LinkMsg::Digitizer { .. }
            | LinkMsg::DigitizerSave { .. } => {}
            LinkMsg::Health(h) => {
                self.inner().health = Some(*h);
            }
            LinkMsg::Camera(c) => {
                self.camera_host.send_replace(c);
            }
            LinkMsg::Usb { state } => {
                let changed = {
                    let mut i = self.inner();
                    let c = i.usb.as_deref() != Some(&state);
                    i.usb = Some(state.clone());
                    c
                };
                if changed {
                    tracing::info!("link: helper's USB host state: {state}");
                    self.publish();
                }
            }
        }
        None
    }

    /// A control-protocol server message from the helper's control loop.
    fn on_control(&self, data: &[u8], epoch: Instant) {
        let Ok(v) = serde_json::from_slice::<serde_json::Value>(data) else {
            return;
        };
        match v["type"].as_str() {
            Some("hid") => {
                if let Ok(s) = serde_json::from_value::<HidState>(v) {
                    self.hid.set_helper_state(s);
                }
            }
            Some("hid_stats") => {
                if let Ok(s) = serde_json::from_value::<HidStats>(v) {
                    *self.hid.sh.stats.lock().unwrap_or_else(|e| e.into_inner()) = s;
                }
            }
            Some("keep_awake") => {
                if let Some(active) = v["status"]["active"].as_bool() {
                    let supported = {
                        let mut i = self.inner();
                        i.ka_active = Some(active);
                        i.ka_supported
                    };
                    if let (Some(k), true) = (self.keep_awake.get(), supported) {
                        k.set_remote(Remote::Up { active });
                    }
                }
            }
            Some("pong") => {
                if let Some(t) = v["t"].as_u64() {
                    let sent = epoch + Duration::from_micros(t);
                    let now = Instant::now();
                    if sent <= now {
                        self.inner().rtt.push_back((now, now - sent));
                    }
                }
            }
            _ => {}
        }
    }
}

/// `GET /api/link` (login required, as every `/api` route): the helper's status and health.
pub fn routes(l: Arc<LinkPrimary>) -> axum::Router {
    axum::Router::new()
        .route(
            "/api/link",
            axum::routing::get(
                |axum::extract::State(l): axum::extract::State<Arc<LinkPrimary>>| async move {
                    axum::Json(l.report())
                },
            ),
        )
        .with_state(l)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    pub(crate) fn up(h: &LinkHid) {
        h.set_up(true);
    }

    #[test]
    fn offline_drops_and_counts() {
        let h = LinkHid::new();
        h.key(Key::from_web_name("KeyA").unwrap(), true);
        assert_eq!(h.queued(), 0);
        assert_eq!(h.sh.dropped.load(Ordering::Relaxed), 1);
        assert!(!h.state().borrow().online);
        assert_eq!(h.stats().last_error.as_deref(), Some(NOT_CONNECTED));
        assert_eq!(
            h.reset(ResetLevel::Reset).err(),
            Some(ResetError::HelperNotConnected)
        );
        assert_eq!(h.stats().reset_by.as_deref(), Some("helper"));
        assert!(h.stats().reset_note.unwrap().contains(NOT_CONNECTED));
    }

    #[test]
    fn moves_merge_keys_do_not() {
        let h = LinkHid::new();
        up(&h);
        let a = Key::from_web_name("KeyA").unwrap();
        for i in 0..10 {
            h.mouse_abs(i, i);
        }
        h.key(a, true);
        h.mouse_rel(1, 1);
        h.mouse_rel(2, 2);
        h.key(a, false);
        h.clear();
        h.clear();
        let mut got = vec![];
        while let Some(e) = h.take() {
            got.push(e);
        }
        assert_eq!(
            got,
            vec![
                HidEvent::MouseAbs { x: 9, y: 9 },
                HidEvent::Key { key: a, down: true },
                HidEvent::MouseRel { dx: 3, dy: 3 },
                HidEvent::Key {
                    key: a,
                    down: false
                },
                HidEvent::Clear,
                HidEvent::Clear,
            ]
        );
        assert_eq!(encode(HidEvent::Clear), vec![codec::T_RELEASE_ALL]);
    }

    #[test]
    fn percentiles() {
        let v: Vec<Duration> = (1..=100).map(Duration::from_millis).collect();
        assert_eq!(percentile(&v, 0.5), Some(51.0));
        assert_eq!(percentile(&v, 0.99), Some(99.0));
        assert_eq!(percentile(&[], 0.5), None);
    }

    #[tokio::test]
    async fn a_reset_nobody_answers_times_out_and_an_old_helper_is_refused_at_once() {
        let h = LinkHid::new();
        up(&h);
        h.set_helper_hello(Some("0.0.9".into()), false);
        let e = h.reset(ResetLevel::Reset).err().unwrap();
        assert_eq!(e.code(), "helper_unsupported");
        assert!(e.to_string().contains("0.0.9") && e.to_string().contains("update"));
        assert!(h.stats().reset_levels.is_empty());
        // A helper that says it answers but never does: given up after the timeout.
        h.set_helper_hello(Some("0.1.0".into()), true);
        tokio::time::pause();
        let rx = h.reset(ResetLevel::Reset).unwrap();
        assert_eq!(h.take_reset(), Some((1, ResetLevel::Reset)));
        let r = rx.await.unwrap();
        assert!(r.unwrap_err().to_string().contains("did not answer"));
        assert!(h.lock().pending.is_empty());
        // The link going down fails a reset in flight.
        let rx = h.reset(ResetLevel::Replug).unwrap();
        h.set_up(false);
        let r = rx.await.unwrap();
        assert!(r.unwrap_err().to_string().contains("disconnected"));
    }
}
