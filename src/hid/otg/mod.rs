// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Ahmet OZER

//! USB gadget HID backend: this machine's USB device port is the keyboard and pointer of the
//! target. Works on any board with a UDC in `/sys/class/udc`; nothing here is board-specific.
//!
//! The gadget (configfs) is in [`gadget`], descriptors in [`descriptors`], the bounded report
//! queues in [`queue`]. Input calls only update the state and queue a report; one writer
//! thread per `/dev/hidgN` writes them with non-blocking writes, so a host that is absent,
//! suspended or slow never blocks the server. Report layouts follow kvmd
//! (`kvmd/plugins/hid/otg/`, GPL-3.0); see docs/gadget.md.

pub mod descriptors;
mod digitizer;
pub mod gadget;
pub mod queue;
#[cfg(test)]
mod tests;

use super::{
    ErrorCounts, HidBackend, HidState, HidStats, Key, KeyboardOutput, Leds, MouseButton,
    MouseOutput, ResetDone, ResetError, ResetLevel,
};
use gadget::Gadget;
use queue::{
    DigitizerReport, KeyboardReport, PointerReport, Report, ReportQueue, PTR_ABS, PTR_REL,
};
use serde::{Deserialize, Serialize};
use std::fs::{File, OpenOptions};
use std::io;
use std::os::fd::AsRawFd;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};
use tokio::sync::watch;

/// `[hid.otg]` config section.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct OtgConfig {
    /// configfs gadget directory root.
    pub gadget_root: PathBuf,
    /// UDC list root (`/sys/class/udc`).
    pub udc_root: PathBuf,
    /// Where the `hidgN` nodes live.
    pub dev_root: PathBuf,
    /// Gadget directory name. unkvm only ever touches a gadget of this name that carries its
    /// mark (docs/gadget.md); any other gadget is left alone.
    pub name: String,
    /// UDC to bind; empty = the first one.
    pub udc: String,
    pub vendor_id: u16,
    pub product_id: u16,
    pub usb_version: u16,
    pub device_version: u16,
    pub manufacturer: String,
    pub product: String,
    /// Serial number string; empty = none.
    pub serial: String,
    /// Declared current draw, mA.
    pub max_power: u16,
    /// Declare the device self-powered (powered hub or own supply, not the host's port).
    pub self_powered: bool,
    /// Wake a suspended host on input, when the kernel's `usb_f_hid` has `wakeup_on_write`.
    pub remote_wakeup: bool,
    /// Start with the relative pointer (the browser then uses pointer lock). The host sees an
    /// absolute and a relative pointer (two HID functions) either way; this is only the
    /// default mode.
    pub relative_mouse: bool,
    /// With the absolute pointer, send the buttons and the wheel on the relative pointer (with
    /// no motion) and only the position on the absolute one. For iPadOS: it moves its pointer
    /// from the absolute pointer but ignores that pointer's buttons (docs/gadget.md). Off by
    /// default: every other host takes the absolute pointer's own buttons.
    pub relative_buttons: bool,
    /// Override the keyboard device node (default: found from the gadget).
    pub keyboard_device: PathBuf,
    /// Override the absolute pointer device node (default: found from the gadget).
    pub mouse_device: PathBuf,
    /// Override the relative pointer device node (default: found from the gadget).
    pub mouse_rel_device: PathBuf,
    /// Seconds to wait for the device nodes after binding.
    pub init_timeout: f64,
    /// Give the gadget a UAC2 microphone function (docs/microphone.md). Off by default: it
    /// changes the USB descriptor (an interface association, class 0xEF, and an isochronous
    /// endpoint), which some BIOSes and KVM switches enumerate badly. With it on, the function
    /// is added when `[functions] microphone` resolves to `local` and no explicit
    /// `microphone.device` is set (cleared at start otherwise).
    pub microphone: bool,
    /// Give the gadget a UVC camera function (docs/camera.md). Off by default for the same
    /// reasons as the microphone, and because with it the whole gadget stays off the bus until
    /// unkvm holds the function's video node (it does, from the bind on). Added when
    /// `[functions] camera` resolves to `local` (cleared at start otherwise).
    pub camera: bool,
    /// The camera's frame sizes and rates (from `[camera]`, set at start).
    #[serde(skip)]
    pub camera_frames: Vec<crate::camera::FrameSpec>,
    /// Give the gadget the virtual media drive (a mass storage function). Not a key of its
    /// own: set at start when `[media] isodir` is set and usable (docs/virtual-media.md).
    #[serde(skip)]
    pub mass_storage: bool,
    /// Give the gadget a pen and/or touch digitizer function (docs/digitizer.md): `"off"`
    /// (default), `"pen"`, `"touch"` or `"pen+touch"`. Changing it changes the USB device the
    /// target sees, so it is read at start only.
    pub digitizer: crate::hid::DigitizerMode,
}

impl Default for OtgConfig {
    fn default() -> Self {
        Self {
            gadget_root: "/sys/kernel/config/usb_gadget".into(),
            udc_root: "/sys/class/udc".into(),
            dev_root: "/dev".into(),
            name: "unkvm".into(),
            udc: String::new(),
            vendor_id: 0x1D6B,
            product_id: 0x0104,
            usb_version: 0x0200,
            device_version: 0x0100,
            manufacturer: "unkvm".into(),
            product: "unkvm Composite Device".into(),
            serial: String::new(),
            max_power: 100,
            self_powered: true,
            remote_wakeup: true,
            relative_mouse: false,
            relative_buttons: false,
            keyboard_device: PathBuf::new(),
            mouse_device: PathBuf::new(),
            mouse_rel_device: PathBuf::new(),
            init_timeout: 5.0,
            microphone: false,
            camera: false,
            camera_frames: Vec::new(),
            mass_storage: false,
            digitizer: crate::hid::DigitizerMode::Off,
        }
    }
}

/// A `/dev/hidgN` device; a `File` in production, a fake in tests.
pub(crate) trait ReportIo: Send {
    fn write(&mut self, report: &[u8]) -> io::Result<usize>;
    /// Wait until a write would not fail with `EAGAIN`, at most `timeout_ms`.
    fn wait_writable(&mut self, _timeout_ms: i32) -> bool {
        true
    }
}

impl ReportIo for File {
    fn write(&mut self, report: &[u8]) -> io::Result<usize> {
        io::Write::write(self, report)
    }
    fn wait_writable(&mut self, timeout_ms: i32) -> bool {
        poll(self, libc::POLLOUT, timeout_ms)
    }
}

fn poll(f: &File, events: libc::c_short, timeout_ms: i32) -> bool {
    let mut p = libc::pollfd {
        fd: f.as_raw_fd(),
        events,
        revents: 0,
    };
    // SAFETY: `p` is a valid pollfd and nfds is 1.
    let n = unsafe { libc::poll(&mut p, 1, timeout_ms) };
    n > 0 && p.revents & events != 0
}

/// How long a stopping backend keeps trying to deliver its final release reports.
const STOP_FLUSH: Duration = Duration::from_millis(300);
/// How often the UDC state is read.
const UDC_POLL: Duration = Duration::from_millis(250);
/// How often the write counters are logged while reports flow.
const SUMMARY_EVERY: Duration = Duration::from_secs(10);
/// "Reset HID" waits this long for the release reports to be written.
const RESET_FLUSH: Duration = Duration::from_secs(2);
/// "Re-plug USB": unplugged for this long.
const REPLUG_GAP: Duration = Duration::from_millis(500);
/// "Re-plug USB": the host has this long to configure the gadget again.
const REPLUG_WAIT: Duration = Duration::from_secs(8);
/// Device indexes in [`Shared::counters`].
const DEV_KBD: usize = 0;
const DEV_ABS: usize = 1 + PTR_ABS;
const DEV_REL: usize = 1 + PTR_REL;
/// The pen and touch digitizer (only with `[hid.otg] digitizer`).
const DEV_DIGI: usize = 3;
const DEVICES: usize = 4;
const DEV_WHAT: [&str; DEVICES] = [
    "keyboard",
    "absolute pointer",
    "relative pointer",
    "digitizer",
];

/// A queue plus the writer's in-flight flag, shared by the input side and one writer thread.
struct Lane<T: Report> {
    q: Mutex<LaneState<T>>,
    /// The lane's device goes away (the digitizer switched at run time): its writer stops.
    closed: AtomicBool,
    cv: Condvar,
    what: &'static str,
    /// Index in [`Shared::counters`] of the lane's device 0 ([`Report::device`] adds to it).
    base: usize,
}

struct LaneState<T: Report> {
    q: ReportQueue<T>,
    /// The writer holds a report it took from the queue.
    busy: bool,
}

impl<T: Report> Lane<T> {
    fn new(what: &'static str, base: usize) -> Self {
        Self::with_queue(what, base, ReportQueue::default())
    }

    fn with_queue(what: &'static str, base: usize, q: ReportQueue<T>) -> Self {
        Self {
            q: Mutex::new(LaneState { q, busy: false }),
            closed: AtomicBool::new(false),
            cv: Condvar::new(),
            what,
            base,
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, LaneState<T>> {
        self.q.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn push(&self, r: T) {
        let mut g = self.lock();
        let dropped = g.q.dropped;
        g.q.push(r);
        if g.q.dropped != dropped && g.q.dropped.is_power_of_two() {
            tracing::warn!(
                "hid/otg: {} queue full (host not reading): {} reports dropped so far, the \
                 newest state is kept",
                self.what,
                g.q.dropped
            );
        }
        drop(g);
        self.cv.notify_all();
    }

    fn idle(&self) -> bool {
        let g = self.lock();
        g.q.is_empty() && !g.busy
    }
}

/// Write counters of one `/dev/hidgN`.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(crate) struct DevCounters {
    /// Reports handed to the queue.
    pub queued: u64,
    /// Reports the kernel took whole.
    pub written: u64,
    /// `EAGAIN`: the previous report was still waiting for the host; retried.
    pub busy: u64,
    /// Reports dropped because the host had not configured the device (`ESHUTDOWN`).
    pub unconfigured: u64,
    /// Failed writes (any other error, or a short write): the report is lost.
    pub errors: u64,
    /// errno of the last failed write; `None` for a short write or none yet.
    pub last_errno: Option<i32>,
    last_ok: Option<Instant>,
    last_error: Option<(Instant, String)>,
}

impl DevCounters {
    /// What changed since `before`, for the periodic line.
    fn describe_since(&self, before: &DevCounters) -> String {
        let mut s = format!(
            "{} queued, {} written",
            self.queued - before.queued,
            self.written - before.written
        );
        for (n, what) in [
            (self.busy - before.busy, "busy retries"),
            (
                self.unconfigured - before.unconfigured,
                "dropped (host not configured)",
            ),
            (self.errors - before.errors, "failed"),
        ] {
            if n > 0 {
                s.push_str(&format!(", {n} {what}"));
            }
        }
        if self.errors > before.errors {
            if let Some((_, m)) = &self.last_error {
                s.push_str(&format!(" (last: {m})"));
            }
        }
        s
    }
}

struct Shared {
    tx: watch::Sender<HidState>,
    stop: AtomicBool,
    /// Set when stopping: writers give up after this.
    stop_deadline: Mutex<Option<Instant>>,
    /// The UDC state is watched; it alone decides whether the host is reading.
    udc_tracked: bool,
    /// Per device: [`DEV_KBD`], [`DEV_ABS`], [`DEV_REL`].
    counters: Mutex<[DevCounters; DEVICES]>,
    /// Per device: what and where, for the log (`keyboard /dev/hidg0`).
    labels: [String; DEVICES],
    /// "Reset HID" done (both levels).
    resets: AtomicU64,
    /// A reset is running (one at a time).
    resetting: AtomicBool,
}

impl Shared {
    fn counters(&self) -> std::sync::MutexGuard<'_, [DevCounters; DEVICES]> {
        self.counters.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The periodic INFO line: what each device did since `before`. `None` when nothing was
    /// queued or written.
    fn summary(&self, before: &[DevCounters; DEVICES], age: Duration) -> Option<String> {
        let now = self.counters().clone();
        let active = now
            .iter()
            .zip(before)
            .any(|(n, b)| n.queued != b.queued || n.written != b.written || n.errors != b.errors);
        if !active {
            return None;
        }
        let parts: Vec<String> = now
            .iter()
            .zip(before)
            .zip(&self.labels)
            .filter(|((n, b), _)| *n != *b)
            .map(|((n, b), l)| format!("{l}: {}", n.describe_since(b)))
            .collect();
        Some(format!(
            "hid/otg: last {:.0} s: {}",
            age.as_secs_f64(),
            parts.join("; ")
        ))
    }

    fn stopping(&self) -> Option<Instant> {
        if !self.stop.load(Ordering::Acquire) {
            return None;
        }
        Some(
            self.stop_deadline
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .unwrap_or_else(Instant::now),
        )
    }

    /// The host reads the devices (`configured`), and whether a cable/host is there at all.
    fn set_host(&self, reading: bool, attached: Option<bool>) {
        self.tx.send_if_modified(|s| {
            let before = s.clone();
            s.keyboard_online = reading;
            s.mouse_online = reading;
            if attached.is_some() {
                s.connected = attached;
            }
            *s != before
        });
    }
}

fn button_bit(b: MouseButton) -> u8 {
    match b {
        MouseButton::Left => 0x01,
        MouseButton::Right => 0x02,
        MouseButton::Middle => 0x04,
        MouseButton::Back => 0x08,
        MouseButton::Forward => 0x10,
    }
}

/// kvmd `MouseRange.remap(v, 0, 32767)`: -32768..=32767 onto 0..=32767 (also the digitizer's).
fn remap_abs(v: i16) -> u16 {
    ((v as i32 + 32768) * 32767 / 65535) as u16
}

fn clamp_delta(v: i8) -> i8 {
    v.max(-127)
}

/// What the input calls change: the held state, and which pointer is in use.
struct Inner {
    mods: u8,
    /// Pressed key slots, 0 = free. Slots keep their position like kvmd.
    keys: [u8; 6],
    buttons: u8,
    x: u16,
    y: u16,
    /// The pointer last used, absolute or relative (buttons and wheel go out on it).
    absolute: bool,
    /// `relative_buttons`: buttons and wheel always go out on the relative pointer.
    relative_buttons: bool,
    /// The last keyboard report queued is not all zeros (a release-all has work to do).
    kbd_dirty: bool,
}

impl Inner {
    fn keyboard_report(&self) -> KeyboardReport {
        let k = self.keys;
        [self.mods, 0, k[0], k[1], k[2], k[3], k[4], k[5]]
    }

    /// The buttons go out on the relative pointer only (`relative_buttons`).
    fn split(&self) -> bool {
        self.absolute && self.relative_buttons
    }

    fn pointer_report(&self, dx: i8, dy: i8, wheel: i8) -> PointerReport {
        if self.split() && wheel != 0 {
            return self.button_report(wheel);
        }
        PointerReport {
            absolute: self.absolute,
            buttons: if self.split() { 0 } else { self.buttons },
            x: self.x,
            y: self.y,
            dx: if self.absolute { 0 } else { dx },
            dy: if self.absolute { 0 } else { dy },
            wheel,
            keep: false,
        }
    }

    /// A report that carries the buttons (a press, a release, the wheel): on the pointer in
    /// use, or with `relative_buttons` on the relative pointer, without motion.
    fn button_report(&self, wheel: i8) -> PointerReport {
        if !self.split() {
            return self.pointer_report(0, 0, wheel);
        }
        PointerReport {
            absolute: false,
            buttons: self.buttons,
            x: self.x,
            y: self.y,
            dx: 0,
            dy: 0,
            wheel,
            keep: false,
        }
    }
}

pub struct OtgHid {
    inner: Mutex<Inner>,
    shared: Arc<Shared>,
    kbd: Arc<Lane<KeyboardReport>>,
    ptr: Arc<Lane<PointerReport>>,
    threads: Mutex<Vec<JoinHandle<()>>>,
    /// Removed by [`HidBackend::shutdown`] (or drop), after the threads stopped.
    gadget: Arc<Mutex<Option<Gadget>>>,
    /// The UDC's `state` file, when watched.
    udc_state: Option<PathBuf>,
    /// The gadget's microphone function (see [`Gadget::microphone`]).
    microphone: Option<Result<(), String>>,
    /// The gadget's camera function and its sink, or why there is none.
    camera: Option<Result<Arc<crate::camera::uvc::Sink>, String>>,
    /// The gadget's virtual media drive (its LUN directory), or why there is none.
    media: Option<Result<PathBuf, String>>,
    /// The pen and touch digitizer, when the gadget has it; replaced when switched at run time.
    digitizer: Arc<Mutex<DigiSlot>>,
    /// Where the digitizer's node appears and how long to wait for it (run-time switch).
    dev_root: PathBuf,
    init_timeout: Duration,
    /// Where the UDC's camera node is found again after a re-plug.
    udc_root: PathBuf,
}

/// The digitizer in use and its writer thread.
#[derive(Default)]
struct DigiSlot {
    dz: Option<Arc<digitizer::Digitizer>>,
    thread: Option<JoinHandle<()>>,
}

impl DigiSlot {
    /// Stop the writer and close the node (before the function is removed).
    fn detach(&mut self) {
        if let Some(dz) = self.dz.take() {
            dz.lane.closed.store(true, Ordering::Release);
            dz.lane.cv.notify_all();
        }
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

/// Open the digitizer's node, hand `f_hid` its GET_REPORT answers, start its writer.
fn attach_digitizer(
    slot: &Mutex<DigiSlot>,
    shared: &Arc<Shared>,
    mode: crate::hid::DigitizerMode,
    io: Box<dyn ReportIo>,
) {
    let lane = Arc::new(Lane::with_queue(
        "digitizer",
        DEV_DIGI,
        ReportQueue::new(queue::DIGITIZER_CAP, queue::DIGITIZER_MERGE_AT),
    ));
    let (l, sh) = (lane.clone(), shared.clone());
    let t = std::thread::Builder::new()
        .name("hid-otg-digi".into())
        .spawn(move || writer_loop(l, vec![io], sh))
        .expect("spawn thread");
    let mut g = slot.lock().unwrap_or_else(|e| e.into_inner());
    g.detach();
    g.dz = Some(Arc::new(digitizer::Digitizer::new(mode, lane)));
    g.thread = Some(t);
    drop(g);
    shared.tx.send_modify(|s| {
        s.digitizer = mode.caps();
        s.digitizer_mode = Some(mode);
    });
}

/// [`attach_digitizer`] from the node's path.
fn open_digitizer(
    slot: &Mutex<DigiSlot>,
    shared: &Arc<Shared>,
    mode: crate::hid::DigitizerMode,
    node: &Path,
    timeout: Duration,
) -> anyhow::Result<()> {
    let f = open_device(node, false, timeout)?;
    match digitizer::preload_get_report(&f, mode) {
        Ok(()) => {}
        Err(e) if e.raw_os_error() == Some(libc::ENOTTY) => tracing::warn!(
            "hid/otg: this kernel's f_hid cannot answer GET_REPORT (no \
             GADGET_HID_WRITE_GET_REPORT, kernel 6.12 or later has it): the host reads zeros for \
             the touchscreen's Contact Count Maximum (Linux falls back to the descriptor; Windows \
             may not start the touchscreen)"
        ),
        Err(e) => {
            tracing::warn!("hid/otg: handing the digitizer's GET_REPORT answers to f_hid: {e}")
        }
    }
    tracing::info!("hid/otg: digitizer ({}) {}", mode.name(), node.display());
    attach_digitizer(slot, shared, mode, Box::new(f));
    Ok(())
}

/// Open the bound gadget's UVC video node and start its sink (the gadget is off the bus until
/// this subscribes). The node appears with the bind; give it a moment.
fn start_uvc(g: &Gadget, udc_root: &Path) -> anyhow::Result<Arc<crate::camera::uvc::Sink>> {
    Ok(crate::camera::uvc::Sink::start(
        open_uvc(g, udc_root)?,
        g.camera_frames().to_vec(),
        crate::camera::MAXPACKET,
    ))
}

/// The bound gadget's UVC video node, opened and subscribed.
fn open_uvc(g: &Gadget, udc_root: &Path) -> anyhow::Result<Box<dyn crate::camera::uvc::UvcIo>> {
    use crate::camera::uvc;
    let t = Instant::now();
    let node = loop {
        if let Some(n) = uvc::find_node(udc_root, g.udc(), Path::new("/dev")) {
            if n.exists() {
                break n;
            }
        }
        if t.elapsed() > Duration::from_secs(2) {
            anyhow::bail!(
                "no video node for the UVC function under {}/{}/device",
                udc_root.display(),
                g.udc()
            );
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    let io = uvc::V4l2Uvc::open(&node)
        .map_err(|e| anyhow::anyhow!("opening {}: {e}", node.display()))?;
    Ok(Box::new(io))
}

/// Around an unbind and bind of a gadget that serves the camera: the camera's sink stops
/// before ([`CameraPause::new`]) and serves the new node after ([`CameraPause::resume`]).
struct CameraPause {
    sink: Option<Arc<crate::camera::uvc::Sink>>,
}

impl CameraPause {
    fn new(sink: Option<Arc<crate::camera::uvc::Sink>>) -> Self {
        if let Some(s) = &sink {
            tracing::info!("hid/otg: stopping the camera for the re-plug");
            s.pause();
        }
        Self { sink }
    }

    /// Serve the camera again on the gadget bound again. When that fails the gadget, which
    /// stays off the bus without it, is bound again without the camera so keyboard and mouse
    /// work. `None`, or what happened to the camera (`"; ..."`, to append to a message).
    fn resume(self, gadget: &Mutex<Option<Gadget>>, udc_root: &Path) -> String {
        let Some(sink) = self.sink else {
            return String::new();
        };
        let mut g = gadget.lock().unwrap_or_else(|e| e.into_inner());
        let Some(g) = g.as_mut() else {
            return String::new();
        };
        match open_uvc(g, udc_root) {
            Ok(io) => {
                sink.resume(io);
                tracing::info!("hid/otg: camera served again after the re-plug");
                "; the camera was stopped and started again".into()
            }
            Err(e) => {
                let why = format!("the camera could not be started again after the re-plug: {e:#}");
                tracing::warn!("hid/otg: {why}");
                sink.fail(why.clone());
                match g.drop_camera(&why) {
                    Ok(()) => format!(
                        "; {why}, the USB gadget runs without the camera until unkvm restarts"
                    ),
                    Err(e2) => format!("; {why}, and removing it failed too: {e2:#}"),
                }
            }
        }
    }
}

fn open_device(path: &Path, rw: bool, timeout: Duration) -> anyhow::Result<File> {
    let deadline = Instant::now() + timeout;
    loop {
        match OpenOptions::new()
            .read(rw)
            .write(true)
            .custom_flags(libc::O_NONBLOCK | libc::O_CLOEXEC)
            .open(path)
        {
            Ok(f) => return Ok(f),
            Err(e) if Instant::now() < deadline => {
                tracing::debug!("hid/otg: waiting for {}: {e}", path.display());
                std::thread::sleep(Duration::from_millis(100));
            }
            Err(e) => anyhow::bail!("opening {}: {e}", path.display()),
        }
    }
}

fn read_udc_state(p: &Path) -> String {
    std::fs::read_to_string(p)
        .map(|s| s.trim().to_string())
        .unwrap_or_else(|_| "unknown".into())
}

/// `(host reads the devices, a host is attached)` from the UDC state.
fn host_from_udc(state: &str) -> (bool, bool) {
    (state == "configured", state != "not attached")
}

/// Reads the keyboard LED report (SET_REPORT on the control endpoint, through `/dev/hidg0`)
/// and watches the UDC state.
fn monitor_loop(sh: Arc<Shared>, kbd: Option<File>, udc_state: Option<PathBuf>) {
    let mut last_udc_check: Option<Instant> = None;
    let mut last_state = String::new();
    let mut summary_from = (Instant::now(), sh.counters().clone());
    while !sh.stop.load(Ordering::Acquire) {
        let age = summary_from.0.elapsed();
        if age >= SUMMARY_EVERY {
            if let Some(line) = sh.summary(&summary_from.1, age) {
                tracing::info!("{line}");
            }
            summary_from = (Instant::now(), sh.counters().clone());
        }
        match &kbd {
            Some(f) if poll(f, libc::POLLIN, UDC_POLL.as_millis() as i32) => {
                let mut b = [0u8; 8];
                match io::Read::read(&mut &*f, &mut b) {
                    Ok(n) if n >= 1 => {
                        let leds = Leds {
                            num: b[0] & 1 != 0,
                            caps: b[0] & 2 != 0,
                            scroll: b[0] & 4 != 0,
                        };
                        sh.tx.send_if_modified(|s| {
                            let ch = s.leds != leds;
                            s.leds = leds;
                            ch
                        });
                    }
                    Ok(_) => std::thread::sleep(Duration::from_millis(50)),
                    Err(e) if matches!(e.raw_os_error(), Some(libc::EAGAIN)) => {}
                    Err(e) => {
                        tracing::debug!("hid/otg: reading LED report: {e}");
                        std::thread::sleep(UDC_POLL);
                    }
                }
            }
            Some(_) => {}
            None => std::thread::sleep(UDC_POLL),
        }
        if let Some(p) = &udc_state {
            if last_udc_check.is_none_or(|t| t.elapsed() >= UDC_POLL) {
                last_udc_check = Some(Instant::now());
                let st = read_udc_state(p);
                if st != last_state {
                    tracing::info!(
                        "hid/otg: USB host state: {st} ({})",
                        gadget::explain_udc_state(&st)
                    );
                    last_state = st.clone();
                }
                let (reading, attached) = host_from_udc(&st);
                sh.set_host(reading, Some(attached));
            }
        }
    }
}

/// Writes queued reports to the lane's devices (`devs[r.device()]`) until stopped. One
/// thread per lane keeps the order of the reports across its devices.
fn writer_loop<T: Report>(lane: Arc<Lane<T>>, mut devs: Vec<Box<dyn ReportIo>>, sh: Arc<Shared>) {
    let mut buf = Vec::with_capacity(8);
    let mut logged_error = vec![false; devs.len()];
    loop {
        let (r, clears) = {
            let mut g = lane.lock();
            loop {
                if lane.closed.load(Ordering::Acquire) {
                    g.busy = false;
                    return;
                }
                if let Some(deadline) = sh.stopping() {
                    if g.q.is_empty() || Instant::now() >= deadline {
                        g.busy = false;
                        return;
                    }
                }
                if let Some(r) = g.q.pop() {
                    g.busy = true;
                    break (r, g.q.clears);
                }
                g.busy = false;
                lane.cv.notify_all();
                g = lane
                    .cv
                    .wait_timeout(g, Duration::from_millis(100))
                    .unwrap_or_else(|e| e.into_inner())
                    .0;
            }
        };
        // Put an unwritten report back in front, unless the queue was cleared meanwhile (a
        // reset or ESHUTDOWN dropped it: it would go out ahead of the release).
        let give_back = |r: T| {
            let mut g = lane.lock();
            if g.q.clears == clears {
                g.q.unpop(r);
            }
            g.busy = false;
        };
        let dev = r.device();
        let at = lane.base + dev;
        let io = &mut devs[dev];
        if !io.wait_writable(50) {
            give_back(r);
            continue;
        }
        buf.clear();
        r.encode(&mut buf);
        let res = io.write(&buf);
        tracing::trace!(
            "hid/otg: {} <- {:02x?}: {:?}",
            sh.labels[at],
            buf,
            res.as_ref().map_err(|e| e.raw_os_error())
        );
        match res {
            Ok(n) if n == buf.len() => {
                lane.lock().busy = false;
                let mut c = sh.counters();
                c[at].written += 1;
                c[at].last_ok = Some(Instant::now());
                drop(c);
                logged_error[dev] = false;
                if !sh.udc_tracked {
                    sh.set_host(true, None);
                }
            }
            Err(e) if e.raw_os_error() == Some(libc::EAGAIN) => {
                // The previous report is still waiting for the host (slow or suspended).
                give_back(r);
                sh.counters()[at].busy += 1;
                std::thread::sleep(Duration::from_millis(5));
            }
            Err(e) if e.raw_os_error() == Some(libc::ESHUTDOWN) => {
                // Not configured: no host, or it has not enumerated us. It resets its state
                // itself, so queued reports are stale.
                let n = {
                    let mut g = lane.lock();
                    g.busy = false;
                    g.q.clear() + 1
                };
                sh.counters()[at].unconfigured += n as u64;
                tracing::debug!(
                    "hid/otg: {}: host not configured, {n} reports dropped",
                    sh.labels[at]
                );
                if !sh.udc_tracked {
                    sh.set_host(false, None);
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            other => {
                lane.lock().busy = false;
                let (msg, errno) = match other {
                    Ok(n) => (format!("short write: {n} of {} bytes", buf.len()), None),
                    Err(e) => (format!("write: {e}"), e.raw_os_error()),
                };
                if !logged_error[dev] {
                    tracing::error!(
                        "hid/otg: {} {msg} (report {:02x?}; logged once until a write works)",
                        sh.labels[at],
                        buf
                    );
                    logged_error[dev] = true;
                }
                let mut c = sh.counters();
                c[at].errors += 1;
                c[at].last_errno = errno;
                c[at].last_error = Some((Instant::now(), format!("{} {msg}", DEV_WHAT[at])));
                drop(c);
                std::thread::sleep(Duration::from_millis(100));
            }
        }
    }
}

impl OtgHid {
    /// Build and bind the gadget and open its devices.
    pub fn new(cfg: &OtgConfig) -> anyhow::Result<Self> {
        let mut sink = None;
        let gadget = Gadget::setup_with(cfg, &mut |g| {
            sink = Some(start_uvc(g, &cfg.udc_root)?);
            Ok(())
        })?;
        let camera = match gadget.camera() {
            Some(Ok(())) => match sink {
                Some(s) => {
                    tracing::info!(
                        "hid/otg: camera function {} bound and served (MJPEG {})",
                        gadget::CAMERA_FUNC,
                        gadget
                            .camera_frames()
                            .iter()
                            .map(|f| format!("{}x{}", f.width, f.height))
                            .collect::<Vec<_>>()
                            .join(", ")
                    );
                    Some(Ok(s))
                }
                None => Some(Err("the camera function has no sink".into())),
            },
            Some(Err(e)) => {
                if let Some(s) = sink.take() {
                    s.stop();
                }
                tracing::warn!("hid/otg: no camera function: {e}");
                Some(Err(e))
            }
            None => None,
        };
        let timeout = Duration::from_secs_f64(cfg.init_timeout.max(0.0));
        let kbd = open_device(gadget.keyboard_device(), true, timeout)?;
        let ptr = open_device(gadget.pointer_device(), false, timeout)?;
        let ptr_rel = open_device(gadget.pointer_rel_device(), false, timeout)?;
        let udc_state = gadget.udc_state_path().map(Path::to_path_buf);
        let kbd_reader = kbd.try_clone()?;
        let mic = gadget.microphone();
        let media = gadget.media();
        let gadget_digitizer = gadget.digitizer();
        match &media {
            Some(Ok(lun)) => tracing::info!(
                "hid/otg: virtual media drive {} bound ({})",
                gadget::MEDIA_FUNC,
                lun.display()
            ),
            Some(Err(e)) => tracing::warn!("hid/otg: no virtual media drive: {e}"),
            None => {}
        }
        match &mic {
            Some(Ok(())) => tracing::info!(
                "hid/otg: microphone function {} bound (48 kHz, 16-bit, mono)",
                gadget::MIC_FUNC
            ),
            Some(Err(e)) => tracing::warn!("hid/otg: no microphone function: {e}"),
            None => {}
        }
        tracing::info!(
            "hid/otg: keyboard {}, absolute pointer {}, relative pointer {} (default {}), \
             remote wakeup {}",
            gadget.keyboard_device().display(),
            gadget.pointer_device().display(),
            gadget.pointer_rel_device().display(),
            if cfg.relative_mouse {
                "relative"
            } else {
                "absolute"
            },
            if gadget.remote_wakeup() { "on" } else { "off" },
        );
        let mut me = Self::from_parts(
            Box::new(kbd),
            Box::new(ptr),
            Box::new(ptr_rel),
            Some(kbd_reader),
            udc_state,
            !cfg.relative_mouse,
            Some(gadget),
        );
        me.set_relative_buttons(cfg.relative_buttons);
        me.dev_root = cfg.dev_root.clone();
        me.init_timeout = timeout;
        let mut mode_now = cfg.digitizer;
        match gadget_digitizer {
            Some(Ok(node)) => {
                if let Err(e) =
                    open_digitizer(&me.digitizer, &me.shared, cfg.digitizer, &node, timeout)
                {
                    tracing::warn!("hid/otg: no digitizer: {e:#}");
                }
            }
            Some(Err(e)) => {
                tracing::warn!("hid/otg: no digitizer function: {e}");
                mode_now = crate::hid::DigitizerMode::Off;
            }
            None => {}
        }
        me.shared.tx.send_modify(|s| {
            s.digitizer_mode = Some(mode_now);
            s.digitizer_saved = Some(cfg.digitizer);
        });
        me.udc_root = cfg.udc_root.clone();
        me.microphone = mic;
        me.camera = camera;
        me.media = media;
        Ok(me)
    }

    /// Assemble from already opened parts. `led_reader` is the keyboard device opened for
    /// reading. Without `udc_state`, write results decide whether the host is reading.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn from_parts(
        kbd: Box<dyn ReportIo>,
        ptr_abs: Box<dyn ReportIo>,
        ptr_rel: Box<dyn ReportIo>,
        led_reader: Option<File>,
        udc_state: Option<PathBuf>,
        absolute: bool,
        gadget: Option<Gadget>,
    ) -> Self {
        let (reading, attached) = match &udc_state {
            Some(p) => {
                let (r, a) = host_from_udc(&read_udc_state(p));
                (r, Some(a))
            }
            None => (true, None),
        };
        let mut st = HidState::offline();
        st.online = true;
        st.keyboard_online = reading;
        st.mouse_online = reading;
        st.connected = attached;
        st.mouse_absolute = absolute;
        st.mouse_switchable = true;
        st.keyboard_output = Some(KeyboardOutput::Usb);
        st.mouse_output = Some(if absolute {
            MouseOutput::Usb
        } else {
            MouseOutput::UsbRel
        });
        let digi_path = gadget
            .as_ref()
            .and_then(|g| g.digitizer())
            .and_then(Result::ok);
        let paths: [Option<&Path>; DEVICES] = match &gadget {
            Some(g) => [
                Some(g.keyboard_device()),
                Some(g.pointer_device()),
                Some(g.pointer_rel_device()),
                digi_path.as_deref(),
            ],
            None => [None; DEVICES],
        };
        let labels = std::array::from_fn(|i| match paths[i] {
            Some(p) => format!("{} {}", DEV_WHAT[i], p.display()),
            None => DEV_WHAT[i].to_string(),
        });
        let shared = Arc::new(Shared {
            tx: watch::channel(st).0,
            stop: AtomicBool::new(false),
            stop_deadline: Mutex::new(None),
            udc_tracked: udc_state.is_some(),
            counters: Mutex::new(Default::default()),
            labels,
            resets: AtomicU64::new(0),
            resetting: AtomicBool::new(false),
        });
        let kbd_lane = Arc::new(Lane::new("keyboard", DEV_KBD));
        let ptr_lane = Arc::new(Lane::new("pointer", DEV_ABS.min(DEV_REL)));
        let spawn = |name: &str, f: Box<dyn FnOnce() + Send>| {
            std::thread::Builder::new()
                .name(name.into())
                .spawn(f)
                .expect("spawn thread")
        };
        let mut threads = Vec::new();
        {
            let (l, sh) = (kbd_lane.clone(), shared.clone());
            threads.push(spawn(
                "hid-otg-kbd",
                Box::new(move || writer_loop(l, vec![kbd], sh)),
            ));
            let (l, sh) = (ptr_lane.clone(), shared.clone());
            threads.push(spawn(
                "hid-otg-ptr",
                Box::new(move || writer_loop(l, vec![ptr_abs, ptr_rel], sh)),
            ));
        }
        if led_reader.is_some() || udc_state.is_some() {
            let (sh, st) = (shared.clone(), udc_state.clone());
            threads.push(spawn(
                "hid-otg-mon",
                Box::new(move || monitor_loop(sh, led_reader, st)),
            ));
        }
        Self {
            inner: Mutex::new(Inner {
                mods: 0,
                keys: [0; 6],
                buttons: 0,
                x: 0,
                y: 0,
                absolute,
                relative_buttons: false,
                kbd_dirty: false,
            }),
            shared,
            kbd: kbd_lane,
            ptr: ptr_lane,
            threads: Mutex::new(threads),
            gadget: Arc::new(Mutex::new(gadget)),
            udc_state,
            microphone: None,
            camera: None,
            media: None,
            digitizer: Default::default(),
            dev_root: PathBuf::from("/dev"),
            init_timeout: Duration::from_secs(5),
            udc_root: PathBuf::from("/sys/class/udc"),
        }
    }

    /// Add the digitizer: its writer thread and the capability in the state (tests).
    #[cfg(test)]
    pub(crate) fn attach_digitizer(&self, mode: crate::hid::DigitizerMode, io: Box<dyn ReportIo>) {
        attach_digitizer(&self.digitizer, &self.shared, mode, io);
    }

    /// The digitizer in use.
    fn dz(&self) -> Option<Arc<digitizer::Digitizer>> {
        self.digitizer
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .dz
            .clone()
    }

    fn push_digi(&self, reports: impl IntoIterator<Item = DigitizerReport>) {
        let Some(dz) = self.dz() else { return };
        for r in reports {
            self.shared.counters()[DEV_DIGI].queued += 1;
            dz.lane.push(r);
        }
    }

    /// See [`OtgConfig::relative_buttons`].
    pub(crate) fn set_relative_buttons(&self, on: bool) {
        self.lock().relative_buttons = on;
        if on {
            tracing::info!(
                "hid/otg: the absolute pointer's buttons and wheel go out on the relative pointer \
                 (relative_buttons)"
            );
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn send_kbd(&self, i: &mut Inner) {
        let r = i.keyboard_report();
        i.kbd_dirty = r != [0u8; 8];
        self.shared.counters()[DEV_KBD].queued += 1;
        self.kbd.push(r);
    }

    fn send_ptr(&self, i: &Inner, dx: i8, dy: i8, wheel: i8) {
        self.push_ptr(i.pointer_report(dx, dy, wheel));
    }

    fn push_ptr(&self, r: PointerReport) {
        self.shared.counters()[self.ptr.base + r.device()].queued += 1;
        self.ptr.push(r);
    }

    /// Use the absolute (or relative) pointer from now on. Held buttons are released on the
    /// old one first, so the host never sees them held on a pointer that no longer reports.
    fn switch_pointer(&self, i: &mut Inner, absolute: bool) {
        if i.absolute == absolute {
            return;
        }
        // With `relative_buttons` the buttons are on the relative pointer either way.
        if i.buttons != 0 && !i.relative_buttons {
            let held = i.buttons;
            i.buttons = 0;
            // The old pointer's last report: no later one would release it, so a full queue
            // must not drop it.
            self.push_ptr(PointerReport {
                keep: true,
                ..i.pointer_report(0, 0, 0)
            });
            i.buttons = held;
        }
        i.absolute = absolute;
    }

    /// Wait until every queued report was written or given up. For tests and stopping.
    pub(crate) fn wait_idle(&self, timeout: Duration) -> bool {
        let end = Instant::now() + timeout;
        while !(self.kbd.idle() && self.ptr.idle() && self.dz().is_none_or(|d| d.lane.idle())) {
            if Instant::now() >= end {
                return false;
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        true
    }
}

/// What a reset needs on its own thread: the queues, the counters, the gadget.
struct ResetCtx {
    kbd: Arc<Lane<KeyboardReport>>,
    ptr: Arc<Lane<PointerReport>>,
    shared: Arc<Shared>,
    gadget: Arc<Mutex<Option<Gadget>>>,
    udc_state: Option<PathBuf>,
    /// The absolute pointer's position, for its "no button" report.
    at: (u16, u16),
    /// The digitizer, when the gadget has it: its pen and fingers are lifted too.
    digitizer: Option<Arc<digitizer::Digitizer>>,
    /// Release reports queued by the last [`ResetCtx::release_queues`].
    released: std::sync::atomic::AtomicUsize,
    /// The camera's sink, stopped and served again around a re-plug.
    camera: Option<Arc<crate::camera::uvc::Sink>>,
    udc_root: PathBuf,
}

impl ResetCtx {
    /// Forget what is queued; queue "nothing held" on the keyboard and both pointers. The
    /// number of queued reports dropped.
    fn release_queues(&self) -> usize {
        let mut dropped = self.kbd.lock().q.clear() + self.ptr.lock().q.clear();
        let mut released = 3;
        if let Some(dz) = &self.digitizer {
            dropped += dz.lane.lock().q.clear();
            for r in dz.release() {
                self.shared.counters()[DEV_DIGI].queued += 1;
                dz.lane.push(r);
                released += 1;
            }
        }
        self.released.store(released, Ordering::Relaxed);
        let zero = |absolute| PointerReport {
            absolute,
            buttons: 0,
            x: self.at.0,
            y: self.at.1,
            dx: 0,
            dy: 0,
            wheel: 0,
            keep: false,
        };
        {
            let mut c = self.shared.counters();
            c[DEV_KBD].queued += 1;
            c[DEV_ABS].queued += 1;
            c[DEV_REL].queued += 1;
        }
        self.kbd.push([0u8; 8]);
        self.ptr.push(zero(true));
        self.ptr.push(zero(false));
        dropped
    }

    fn idle(&self, timeout: Duration) -> bool {
        let end = Instant::now() + timeout;
        while !(self.kbd.idle()
            && self.ptr.idle()
            && self.digitizer.as_ref().is_none_or(|d| d.lane.idle()))
        {
            if Instant::now() >= end || self.shared.stop.load(Ordering::Acquire) {
                return false;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        true
    }

    fn udc(&self) -> Option<String> {
        self.udc_state.as_deref().map(read_udc_state)
    }

    /// Wait for the release reports and say what happened.
    fn finish(&self, before: &[DevCounters; DEVICES], what: &str) -> Result<String, ResetError> {
        let idle = self.idle(RESET_FLUSH);
        let after = self.shared.counters().clone();
        let d = |f: fn(&DevCounters) -> u64| -> u64 {
            after.iter().zip(before).map(|(a, b)| f(a) - f(b)).sum()
        };
        let (written, unconfigured, errors) =
            (d(|c| c.written), d(|c| c.unconfigured), d(|c| c.errors));
        let usb = self.udc();
        let usb_note = usb
            .as_deref()
            .map(|s| format!(" (USB {s})"))
            .unwrap_or_default();
        if errors > 0 {
            let last = after
                .iter()
                .filter_map(|c| c.last_error.as_ref())
                .max_by_key(|(t, _)| *t)
                .map(|(_, m)| m.clone())
                .unwrap_or_default();
            return Err(ResetError::Failed(format!(
                "{what}, but writing the release to the USB gadget failed: {last}"
            )));
        }
        let reading = usb.as_deref().is_none_or(|s| s == "configured");
        if unconfigured > 0 || !reading {
            return Ok(format!(
                "{what}; the target is not reading the USB keyboard and mouse now{usb_note}, \
                 so nothing is held when it does"
            ));
        }
        if !idle || written < self.released.load(Ordering::Relaxed) as u64 {
            return Ok(format!(
                "{what}; the release is queued, the target has not read it yet{usb_note}"
            ));
        }
        Ok(format!("{what}; the target read the release"))
    }

    fn done(&self) {
        self.shared.resets.fetch_add(1, Ordering::Relaxed);
        self.shared.resetting.store(false, Ordering::Release);
    }
}

impl OtgHid {
    fn reset_ctx(&self) -> ResetCtx {
        let i = self.lock();
        ResetCtx {
            kbd: self.kbd.clone(),
            ptr: self.ptr.clone(),
            shared: self.shared.clone(),
            gadget: self.gadget.clone(),
            udc_state: self.udc_state.clone(),
            at: (i.x, i.y),
            digitizer: self.dz(),
            released: Default::default(),
            camera: self.camera_sink(),
            udc_root: self.udc_root.clone(),
        }
    }

    /// Why `replug` cannot work on this gadget, or `None`.
    fn replug_blocked(&self) -> Option<String> {
        let g = self.gadget.lock().unwrap_or_else(|e| e.into_inner());
        match g.as_ref() {
            None => Some("Re-plug USB needs the USB gadget this unkvm built".into()),
            Some(g) if g.udc().is_empty() => Some("The USB gadget is not bound to a UDC".into()),
            Some(_) => None,
        }
    }

    /// The camera's sink, when the gadget serves the camera.
    fn camera_sink(&self) -> Option<Arc<crate::camera::uvc::Sink>> {
        match &self.camera {
            Some(Ok(s)) => Some(s.clone()),
            _ => None,
        }
    }

    /// Forget the held keys and buttons (the reports that say so are queued by the reset).
    fn forget_held(&self) {
        let mut i = self.lock();
        i.mods = 0;
        i.keys = [0; 6];
        i.buttons = 0;
        i.kbd_dirty = false;
    }
}

impl HidBackend for OtgHid {
    fn usb_microphone(&self) -> Option<Result<(), String>> {
        self.microphone.clone()
    }
    fn usb_camera(&self) -> Option<Result<Arc<crate::camera::uvc::Sink>, String>> {
        self.camera.clone()
    }
    fn usb_media(&self) -> Option<Result<PathBuf, String>> {
        self.media.clone()
    }
    /// `reset`: drop every queued report and send "nothing held" on the keyboard and both
    /// pointers (the host keeps the gadget; camera and microphone are not touched). `replug`:
    /// the same, then unbind and bind the UDC and wait for the host to configure the gadget
    /// again; the camera, when the gadget serves it, stops before and is served again after.
    fn reset(&self, level: ResetLevel) -> Result<ResetDone, ResetError> {
        if self.shared.stop.load(Ordering::Acquire) {
            return Err(ResetError::Failed("the USB gadget is stopping".into()));
        }
        if level == ResetLevel::Replug {
            if let Some(why) = self.replug_blocked() {
                return Err(ResetError::Refused(why));
            }
        }
        if self.shared.resetting.swap(true, Ordering::AcqRel) {
            return Err(ResetError::Refused(
                "A reset of the USB gadget is running".into(),
            ));
        }
        let ctx = self.reset_ctx();
        self.forget_held();
        let before = self.shared.counters().clone();
        let dropped = ctx.release_queues();
        let dropped_note = if dropped > 0 {
            format!(" ({dropped} queued reports dropped)")
        } else {
            String::new()
        };
        let (tx, rx) = tokio::sync::oneshot::channel();
        tracing::info!("hid/otg: reset ({}){dropped_note}", level.name());
        let spawned = std::thread::Builder::new()
            .name("hid-otg-reset".into())
            .spawn(move || {
                let r = match level {
                    ResetLevel::Reset => ctx.finish(
                        &before,
                        &format!("released every key and button{dropped_note}"),
                    ),
                    ResetLevel::Replug => replug(&ctx, &dropped_note),
                };
                match &r {
                    Ok(m) => tracing::info!("hid/otg: reset ({}): {m}", level.name()),
                    Err(e) => tracing::warn!("hid/otg: reset ({}): {e}", level.name()),
                }
                ctx.done();
                let _ = tx.send(r);
            });
        if let Err(e) = spawned {
            self.shared.resetting.store(false, Ordering::Release);
            return Err(ResetError::Failed(format!("cannot start the reset: {e}")));
        }
        Ok(rx)
    }

    /// kvmd semantics: a pressed key or modifier is released first (one report), then pressed.
    fn key(&self, key: Key, down: bool) {
        let mut i = self.lock();
        let code = key.usb_code();
        if key.is_modifier() {
            if i.mods & code != 0 {
                i.mods &= !code;
                self.send_kbd(&mut i);
            }
            if down {
                i.mods |= code;
                self.send_kbd(&mut i);
            }
            return;
        }
        if let Some(n) = i.keys.iter().position(|&c| c == code) {
            i.keys[n] = 0;
            self.send_kbd(&mut i);
        }
        if down {
            // More than six keys: the extra ones are ignored.
            if let Some(n) = i.keys.iter().position(|&c| c == 0) {
                i.keys[n] = code;
                self.send_kbd(&mut i);
            }
        }
    }

    fn mouse_button(&self, button: MouseButton, down: bool) {
        let mut i = self.lock();
        let bit = button_bit(button);
        if i.buttons & bit != 0 {
            i.buttons &= !bit;
            self.push_ptr(i.button_report(0));
        }
        if down {
            i.buttons |= bit;
            self.push_ptr(i.button_report(0));
        }
    }

    fn mouse_abs(&self, x: i16, y: i16) {
        let mut i = self.lock();
        self.switch_pointer(&mut i, true);
        i.x = remap_abs(x);
        i.y = remap_abs(y);
        self.send_ptr(&i, 0, 0, 0);
    }

    fn mouse_rel(&self, dx: i8, dy: i8) {
        let mut i = self.lock();
        self.switch_pointer(&mut i, false);
        self.send_ptr(&i, clamp_delta(dx), clamp_delta(dy), 0);
    }

    fn wheel(&self, dy: i8) {
        let i = self.lock();
        self.send_ptr(&i, 0, 0, clamp_delta(dy));
    }

    /// Unbind, remake the digitizer function in `mode`, bind again (docs/digitizer.md). What is
    /// held is released first; the target sees the gadget re-plug.
    fn set_digitizer(&self, mode: crate::hid::DigitizerMode) -> Result<ResetDone, ResetError> {
        if self.shared.stop.load(Ordering::Acquire) {
            return Err(ResetError::Failed("the USB gadget is stopping".into()));
        }
        if self
            .gadget
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_none()
        {
            return Err(ResetError::Unsupported(
                "Pen & touch needs the USB gadget this unkvm built".into(),
            ));
        }
        let (tx, rx) = tokio::sync::oneshot::channel();
        if self.shared.tx.borrow().digitizer_mode == Some(mode) {
            let _ = tx.send(Ok(format!("pen & touch is already {}", mode.name())));
            return Ok(rx);
        }
        if self.shared.resetting.swap(true, Ordering::AcqRel) {
            return Err(ResetError::Refused(
                "A reset or a pen & touch change of the USB gadget is running".into(),
            ));
        }
        // Release what is held while the host still reads; it starts empty after the re-plug.
        self.clear();
        self.forget_held();
        self.shared.tx.send_modify(|s| s.busy = true);
        let ctx = SwitchCtx {
            shared: self.shared.clone(),
            kbd: self.kbd.clone(),
            ptr: self.ptr.clone(),
            gadget: self.gadget.clone(),
            slot: self.digitizer.clone(),
            udc_state: self.udc_state.clone(),
            dev_root: self.dev_root.clone(),
            timeout: self.init_timeout,
            camera: self.camera_sink(),
            udc_root: self.udc_root.clone(),
        };
        tracing::info!("hid/otg: switching pen & touch to {}", mode.name());
        let spawned = std::thread::Builder::new()
            .name("hid-otg-digi-set".into())
            .spawn(move || {
                let r = ctx.run(mode);
                match &r {
                    Ok(m) => tracing::info!("hid/otg: pen & touch {}: {m}", mode.name()),
                    Err(e) => tracing::warn!("hid/otg: pen & touch {}: {e}", mode.name()),
                }
                ctx.shared.tx.send_modify(|s| s.busy = false);
                ctx.shared.resetting.store(false, Ordering::Release);
                let _ = tx.send(r);
            });
        if let Err(e) = spawned {
            self.shared.tx.send_modify(|s| s.busy = false);
            self.shared.resetting.store(false, Ordering::Release);
            return Err(ResetError::Failed(format!("cannot start the switch: {e}")));
        }
        Ok(rx)
    }

    fn digitizer_saved(&self, mode: crate::hid::DigitizerMode) {
        self.shared
            .tx
            .send_modify(|s| s.digitizer_saved = Some(mode));
    }

    fn pen(&self, s: crate::hid::PenSample) {
        if let Some(dz) = self.dz() {
            self.push_digi(dz.pen(s));
        }
    }

    fn touch(&self, f: crate::hid::TouchFrame) {
        if let Some(dz) = self.dz() {
            self.push_digi(dz.touch(&f));
        }
    }

    /// Release every key and button, lift the pen and every finger. Sends only what is needed:
    /// nothing when nothing is held.
    fn clear(&self) {
        if let Some(dz) = self.dz() {
            self.push_digi(dz.release());
        }
        let mut i = self.lock();
        let held_kbd = i.kbd_dirty || i.mods != 0 || i.keys != [0; 6];
        i.mods = 0;
        i.keys = [0; 6];
        if held_kbd {
            self.send_kbd(&mut i);
        }
        if i.buttons != 0 {
            i.buttons = 0;
            self.push_ptr(i.button_report(0));
        }
    }

    fn state(&self) -> watch::Receiver<HidState> {
        self.shared.tx.subscribe()
    }

    /// Release what is held, give the writers a moment to deliver it, stop the threads and
    /// remove the gadget. Idempotent; input calls afterwards go nowhere.
    fn shutdown(&self) {
        if !self.shared.stop.load(Ordering::Acquire) {
            self.clear();
            *self
                .shared
                .stop_deadline
                .lock()
                .unwrap_or_else(|e| e.into_inner()) = Some(Instant::now() + STOP_FLUSH);
            self.shared.stop.store(true, Ordering::Release);
        }
        self.kbd.cv.notify_all();
        self.ptr.cv.notify_all();
        if let Some(dz) = self.dz() {
            dz.lane.cv.notify_all();
        }
        let mut threads =
            std::mem::take(&mut *self.threads.lock().unwrap_or_else(|e| e.into_inner()));
        // The digitizer's writer delivers its release like the others, then stops.
        threads.extend(
            self.digitizer
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .thread
                .take(),
        );
        for h in threads {
            let _ = h.join();
        }
        // The camera's handle closes before the gadget goes (its thread holds the node).
        if let Some(Ok(s)) = &self.camera {
            s.stop();
        }
        if let Some(mut g) = self.gadget.lock().unwrap_or_else(|e| e.into_inner()).take() {
            g.teardown();
        }
    }

    /// Summed over the devices. `events_sent`: reports queued; `ok_replies`: reports the
    /// kernel took; `error_replies`: failed writes other than "busy" and "host not
    /// configured" (counted as `invalid`). Per device: [`OtgHid::device_counters`] and the
    /// periodic `hid/otg: last 10 s:` log line.
    fn stats(&self) -> HidStats {
        let c = self.shared.counters();
        let now = Instant::now();
        let age = |t: Instant| now.saturating_duration_since(t).as_millis() as u64;
        let last_ok = c.iter().filter_map(|d| d.last_ok).max();
        let last_error = c
            .iter()
            .filter_map(|d| d.last_error.as_ref())
            .max_by_key(|(t, _)| *t);
        let errors: u64 = c.iter().map(|d| d.errors).sum();
        let replug = self.replug_blocked();
        HidStats {
            can_reset: true,
            events_sent: c.iter().map(|d| d.queued).sum(),
            pings_sent: 0,
            ok_replies: c.iter().map(|d| d.written).sum(),
            error_replies: errors,
            errors: ErrorCounts {
                invalid: errors,
                ..ErrorCounts::default()
            },
            last_ok_age_ms: last_ok.map(age),
            last_error: last_error.map(|(_, m)| m.clone()),
            last_error_age_ms: last_error.map(|(t, _)| age(*t)),
            resets: self.shared.resets.load(Ordering::Relaxed),
            reset_levels: if replug.is_none() {
                vec![ResetLevel::Reset, ResetLevel::Replug]
            } else {
                vec![ResetLevel::Reset]
            },
            reset_by: None,
            reset_note: replug,
            keep_awake: None,
        }
    }
}

/// What the run-time digitizer switch needs on its own thread.
struct SwitchCtx {
    shared: Arc<Shared>,
    kbd: Arc<Lane<KeyboardReport>>,
    ptr: Arc<Lane<PointerReport>>,
    gadget: Arc<Mutex<Option<Gadget>>>,
    slot: Arc<Mutex<DigiSlot>>,
    udc_state: Option<PathBuf>,
    dev_root: PathBuf,
    timeout: Duration,
    camera: Option<Arc<crate::camera::uvc::Sink>>,
    udc_root: PathBuf,
}

impl SwitchCtx {
    fn idle(&self, timeout: Duration) {
        let end = Instant::now() + timeout;
        let digi_idle = || {
            self.slot
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .dz
                .as_ref()
                .is_none_or(|d| d.lane.idle())
        };
        while !(self.kbd.idle() && self.ptr.idle() && digi_idle()) && Instant::now() < end {
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    fn run(&self, mode: crate::hid::DigitizerMode) -> Result<String, ResetError> {
        use crate::hid::DigitizerMode;
        // The releases go out first, while the host still reads.
        self.idle(Duration::from_millis(300));
        let started = Instant::now();
        self.slot.lock().unwrap_or_else(|e| e.into_inner()).detach();
        self.shared.tx.send_modify(|s| s.digitizer = None);
        // Reports queued for the old functions would reach the new enumeration: drop them.
        self.kbd.lock().q.clear();
        self.ptr.lock().q.clear();
        let pause = CameraPause::new(self.camera.clone());
        let made = {
            let mut g = self.gadget.lock().unwrap_or_else(|e| e.into_inner());
            match g.as_mut() {
                Some(g) => g.set_digitizer(mode, &self.dev_root),
                None => Err(anyhow::anyhow!("the USB gadget is gone")),
            }
        };
        // The gadget stays off the bus until the camera's node is held again.
        let camera_note = pause.resume(&self.gadget, &self.udc_root);
        let (now, problem) = match made {
            Ok(Some(node)) => {
                match open_digitizer(&self.slot, &self.shared, mode, &node, self.timeout) {
                    Ok(()) => (mode, None),
                    Err(e) => (DigitizerMode::Off, Some(format!("{e:#}"))),
                }
            }
            Ok(None) => (DigitizerMode::Off, None),
            // Bound again without the digitizer, or not bound at all.
            Err(e) => (DigitizerMode::Off, Some(format!("{e:#}"))),
        };
        self.shared.tx.send_modify(|s| {
            s.digitizer_mode = Some(now);
            if now == DigitizerMode::Off {
                s.digitizer = None;
            }
        });
        if let Some(p) = problem {
            return Err(ResetError::Failed(format!(
                "pen & touch could not be set to {}: {p}{camera_note}",
                mode.name()
            )));
        }
        let Some(st) = &self.udc_state else {
            return Ok(format!(
                "the USB gadget was re-plugged with pen & touch {}{camera_note}",
                mode.name()
            ));
        };
        let mut state = String::new();
        while started.elapsed() < REPLUG_WAIT {
            state = read_udc_state(st);
            if state == "configured" {
                return Ok(format!(
                    "pen & touch is {}; the target configured the USB device again in {:.1} s{camera_note}",
                    mode.name(),
                    started.elapsed().as_secs_f64()
                ));
            }
            if self.shared.stop.load(Ordering::Acquire) {
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        Ok(format!(
            "pen & touch is {}, but the target has not configured the USB device again yet (USB \
             {state}: {}){camera_note}",
            mode.name(),
            gadget::explain_udc_state(&state)
        ))
    }
}

/// "Re-plug USB" on the reset thread: the releases are queued; unbind, bind, wait for the host.
fn replug(ctx: &ResetCtx, dropped_note: &str) -> Result<String, ResetError> {
    // The release goes out first while the host still reads (or is dropped as stale).
    ctx.idle(Duration::from_millis(300));
    let started = Instant::now();
    let pause = CameraPause::new(ctx.camera.clone());
    let rebound = {
        let g = ctx.gadget.lock().unwrap_or_else(|e| e.into_inner());
        match g.as_ref() {
            None => Err(ResetError::Failed("the USB gadget is gone".into())),
            Some(g) => g
                .rebind(REPLUG_GAP)
                .map_err(|e| ResetError::Failed(format!("re-plug failed: {e:#}"))),
        }
    };
    // The gadget stays off the bus until the camera's node is held again.
    let camera_note = pause.resume(&ctx.gadget, &ctx.udc_root);
    rebound?;
    let dropped_note = &format!("{dropped_note}{camera_note}");
    let Some(_) = &ctx.udc_state else {
        return Ok(format!("re-plugged the USB gadget{dropped_note}"));
    };
    let mut state = String::new();
    while started.elapsed() < REPLUG_GAP + REPLUG_WAIT {
        state = ctx.udc().unwrap_or_default();
        if state == "configured" {
            let before = ctx.shared.counters().clone();
            // The host enumerated the digitizer again: nothing of it is held.
            if let Some(dz) = &ctx.digitizer {
                dz.forget();
            }
            ctx.release_queues();
            return ctx.finish(
                &before,
                &format!(
                    "re-plugged the USB gadget, the target configured it again in {:.1} s{dropped_note}",
                    started.elapsed().as_secs_f64()
                ),
            );
        }
        if ctx.shared.stop.load(Ordering::Acquire) {
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    Err(ResetError::Failed(format!(
        "re-plugged the USB gadget, but the target has not configured it again within {} s \
         (USB {state}: {})",
        REPLUG_WAIT.as_secs(),
        gadget::explain_udc_state(&state)
    )))
}

impl OtgHid {
    /// Write counters per device: keyboard, absolute pointer, relative pointer.
    pub(crate) fn device_counters(&self) -> [DevCounters; DEVICES] {
        self.shared.counters().clone()
    }
}

impl Drop for OtgHid {
    fn drop(&mut self) {
        self.shutdown();
    }
}
