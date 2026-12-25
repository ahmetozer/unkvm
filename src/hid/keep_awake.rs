// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Ahmet OZER

//! Keep-awake (`[hid.keep_awake]`, `/api/hid/keep_awake`): after
//! a while without user input the pointer draws a tiny circle so the target never goes to sleep.
//!
//! - Modes: `off`, `on_stream` (only while someone watches the picture), `always` (also with no
//!   browser at all: it runs here, on the server, in the HID path).
//! - It runs on the device whose USB the pointer is: this instance's own backend, or the USB
//!   helper's (docs/link.md). On a primary whose pointer comes from the helper the engine only
//!   holds the settings and forwards them ([`Wire`]); the helper's own engine moves the pointer,
//!   so a link that drops does not stop `always`, and the watchdog's silence is no matter.
//! - User input (keys, buttons, moves, wheel from any viewer, paste, wake) stops it at once
//!   ([`KeepAwake::user_input`]) and it starts again after `idle_secs` without input. Its own
//!   moves go straight to the backend, never through the control loop, so they are not input.
//! - Absolute pointer: a circle through the last position the user left the pointer at (the
//!   circle lies towards the screen's middle); when it stops the pointer goes back there.
//!   Relative pointer: deltas whose sum is zero per circle, and the part of a circle already
//!   sent is undone when it stops, so nothing drifts. Buttons are never pressed.

use super::{HidBackend, HidEvent, MouseButton};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::sync::{Arc, Mutex};
use tokio::sync::watch;
use tokio::time::{Duration, Instant};

/// When keep-awake runs.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Mode {
    #[default]
    Off,
    /// While at least one viewer streams the picture (WebRTC, MJPEG, remote).
    OnStream,
    /// Whenever nobody gives input, with or without viewers.
    Always,
}

impl Mode {
    pub fn name(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::OnStream => "on_stream",
            Self::Always => "always",
        }
    }
}

/// `[hid.keep_awake]`, also the body of `PUT /api/hid/keep_awake`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    /// `off` (default), `on_stream` or `always`.
    pub mode: Mode,
    /// Seconds without user input before it starts (1..=86400, default 10).
    pub idle_secs: u32,
    /// Radius of the circle in screen pixels (relative pointer: mouse counts), 1..=50 (default 3).
    pub radius: u16,
    /// One circle takes this long, ms (200..=60000, at least 4 moves; default 2000).
    pub period_ms: u32,
    /// One move this often, ms (20..=1000, default 80).
    pub interval_ms: u32,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            mode: Mode::Off,
            idle_secs: 10,
            radius: 3,
            period_ms: 2000,
            interval_ms: 80,
        }
    }
}

impl Settings {
    /// Why these settings are refused, or `Ok`.
    pub fn check(&self) -> Result<(), String> {
        if !(1..=86_400).contains(&self.idle_secs) {
            return Err("idle_secs must be 1 to 86400".into());
        }
        if !(1..=50).contains(&self.radius) {
            return Err("radius must be 1 to 50 pixels".into());
        }
        if !(20..=1000).contains(&self.interval_ms) {
            return Err("interval_ms must be 20 to 1000".into());
        }
        if !(200..=60_000).contains(&self.period_ms) {
            return Err("period_ms must be 200 to 60000".into());
        }
        if self.period_ms < 4 * self.interval_ms {
            return Err("period_ms must be at least 4 times interval_ms".into());
        }
        Ok(())
    }

    /// Moves per circle.
    pub fn steps(&self) -> u32 {
        (self.period_ms as f64 / self.interval_ms.max(1) as f64)
            .round()
            .max(4.0) as u32
    }

    fn idle(&self) -> Duration {
        Duration::from_secs(u64::from(self.idle_secs))
    }
}

/// Which device moves the pointer.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum By {
    #[default]
    Local,
    Helper,
}

/// What keep-awake does now (`keep_awake` control message, `hid_stats.keep_awake`, the API).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Status {
    pub mode: Mode,
    /// The pointer is circling now.
    pub active: bool,
    /// `local`: this device's backend; `helper`: the USB helper's.
    pub by: By,
    /// The device that runs it can (false: the helper is too old or not connected).
    pub supported: bool,
    /// A viewer streams the picture (what `on_stream` waits for).
    pub streaming: bool,
    /// Why it cannot run, one sentence.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

/// How the pointer is driven: decided where the pointer settings and the picture are known
/// (the primary), and sent to the helper in [`Wire`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Geometry {
    /// The viewers drive the absolute pointer.
    pub absolute: bool,
    /// Absolute units (of -32768..=32767) per screen pixel, x and y.
    pub abs_per_px: [f64; 2],
    /// Where the circle starts when no absolute position is known (and the backend has no
    /// relative pointer to use instead): the middle of the pointer area.
    pub centre: (i16, i16),
}

impl Default for Geometry {
    fn default() -> Self {
        Self {
            absolute: true,
            abs_per_px: [65535.0 / 1920.0, 65535.0 / 1080.0],
            centre: (0, 0),
        }
    }
}

/// Primary to helper on the link: everything the helper's engine needs (docs/link.md).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Wire {
    #[serde(flatten)]
    pub settings: Settings,
    pub streaming: bool,
    pub absolute: bool,
    pub abs_per_px: [f64; 2],
    #[serde(default)]
    pub centre: [i16; 2],
}

/// The helper's side as the primary sees it (when the pointer comes from the helper).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Remote {
    Disconnected,
    /// Connected, but it cannot (an older unkvm): why.
    Unsupported(String),
    /// Connected and configured; circling or not.
    Up {
        active: bool,
    },
}

/// Why keep-awake is not running on a helper that is not connected.
pub const HELPER_NOT_CONNECTED: &str =
    "USB helper not connected: keep-awake runs on the helper, which keeps its last setting";

/// One circle in progress.
#[derive(Debug, Clone, Copy)]
struct Run {
    /// The step last sent (0: none yet).
    k: u32,
    absolute: bool,
    /// The absolute position the circle starts from and returns to.
    start: (i16, i16),
    /// Relative: the sum of the deltas sent (undone when it stops).
    sent: (i32, i32),
    /// Absolute: the circle lies to the left of the start (start in the right half).
    left: bool,
}

struct State {
    settings: Settings,
    streaming: bool,
    geo: Geometry,
    last_input: Instant,
    /// Mouse buttons a user holds down: no circle meanwhile (it would drag).
    held: HashSet<MouseButton>,
    /// The last absolute position a user's move put the pointer at.
    last_abs: Option<(i16, i16)>,
    run: Option<Run>,
    remote: Remote,
}

/// The keep-awake engine of one device.
pub struct KeepAwake {
    st: Mutex<State>,
    /// Where the moves go; `None`: the helper runs it (settings are only forwarded).
    out: Option<Arc<dyn HidBackend>>,
    status: watch::Sender<Status>,
    wire: watch::Sender<Wire>,
}

fn wire_of(s: &State) -> Wire {
    Wire {
        settings: s.settings,
        streaming: s.streaming,
        absolute: s.geo.absolute,
        abs_per_px: s.geo.abs_per_px,
        centre: [s.geo.centre.0, s.geo.centre.1],
    }
}

/// The circle's offset from its start at step `k` of `n`: through the start, `(rx·(cos θ − 1),
/// ry·sin θ)`, mirrored in x when `left` is false (it then lies to the right of the start).
pub fn offset(k: u32, n: u32, rx: f64, ry: f64, left: bool) -> (f64, f64) {
    if k.is_multiple_of(n) {
        return (0.0, 0.0);
    }
    let t = std::f64::consts::TAU * f64::from(k % n) / f64::from(n);
    let x = rx * (t.cos() - 1.0);
    (if left { x } else { -x }, ry * t.sin())
}

fn clamp16(v: f64) -> i16 {
    v.round().clamp(-32768.0, 32767.0) as i16
}

/// Relative deltas that undo `sent`, in steps that fit an `i8`.
fn undo_rel(sent: (i32, i32)) -> Vec<HidEvent> {
    let (mut x, mut y) = (-sent.0, -sent.1);
    let mut out = Vec::new();
    while x != 0 || y != 0 {
        let dx = x.clamp(-127, 127);
        let dy = y.clamp(-127, 127);
        out.push(HidEvent::MouseRel {
            dx: dx as i8,
            dy: dy as i8,
        });
        x -= dx;
        y -= dy;
    }
    out
}

fn track_buttons(held: &mut HashSet<MouseButton>, ev: &HidEvent) {
    match *ev {
        HidEvent::MouseButton { button, down: true } => {
            held.insert(button);
        }
        HidEvent::MouseButton {
            button,
            down: false,
        } => {
            held.remove(&button);
        }
        HidEvent::Clear => held.clear(),
        _ => {}
    }
}

fn apply(hid: &dyn HidBackend, ev: HidEvent) {
    match ev {
        HidEvent::MouseAbs { x, y } => hid.mouse_abs(x, y),
        HidEvent::MouseRel { dx, dy } => hid.mouse_rel(dx, dy),
        // Keep-awake never sends anything else.
        _ => {}
    }
}

impl KeepAwake {
    /// An engine that moves `out`'s pointer, or (`None`) one that forwards its settings to the
    /// helper. Nothing moves until [`KeepAwake::spawn`] runs its timer.
    pub fn new(out: Option<Arc<dyn HidBackend>>, settings: Settings) -> Arc<Self> {
        let st = State {
            settings,
            streaming: false,
            geo: Geometry::default(),
            last_input: Instant::now(),
            last_abs: None,
            held: HashSet::new(),
            run: None,
            remote: Remote::Disconnected,
        };
        let wire = watch::channel(wire_of(&st)).0;
        let me = Arc::new(Self {
            st: Mutex::new(st),
            out,
            status: watch::channel(Status::default()).0,
            wire,
        });
        let st = me.lock();
        me.publish(&st);
        drop(st);
        me
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.st.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Moves the pointer here (`false`: the helper does).
    pub fn local(&self) -> bool {
        self.out.is_some()
    }

    pub fn settings(&self) -> Settings {
        self.lock().settings
    }

    pub fn status(&self) -> watch::Receiver<Status> {
        self.status.subscribe()
    }

    pub fn status_now(&self) -> Status {
        self.status.borrow().clone()
    }

    /// What the helper is to run, on every change.
    pub fn wire(&self) -> watch::Receiver<Wire> {
        self.wire.subscribe()
    }

    fn publish(&self, s: &State) {
        let st = match &self.out {
            Some(_) => Status {
                mode: s.settings.mode,
                active: s.run.is_some(),
                by: By::Local,
                supported: true,
                streaming: s.streaming,
                note: None,
            },
            None => {
                let (supported, active, note) = match &s.remote {
                    Remote::Disconnected => (false, false, Some(HELPER_NOT_CONNECTED.to_owned())),
                    Remote::Unsupported(why) => (false, false, Some(why.clone())),
                    Remote::Up { active } => (true, *active, None),
                };
                Status {
                    mode: s.settings.mode,
                    active,
                    by: By::Helper,
                    supported,
                    streaming: s.streaming,
                    note,
                }
            }
        };
        self.status.send_if_modified(|o| {
            let d = *o != st;
            *o = st;
            d
        });
        let w = wire_of(s);
        self.wire.send_if_modified(|o| {
            let d = *o != w;
            *o = w;
            d
        });
    }

    /// Stop the circle, putting the pointer back where it started.
    fn stop(&self, s: &mut State) {
        let Some(r) = s.run.take() else { return };
        let Some(out) = &self.out else { return };
        if r.k == 0 {
            return;
        }
        if r.absolute {
            apply(
                &**out,
                HidEvent::MouseAbs {
                    x: r.start.0,
                    y: r.start.1,
                },
            );
        } else {
            for ev in undo_rel(r.sent) {
                apply(&**out, ev);
            }
        }
    }

    /// New settings (the API, the config). A circle in progress stops (and is undone); the
    /// idle time is not reset.
    pub fn set_settings(&self, settings: Settings) {
        let mut s = self.lock();
        if s.settings != settings {
            self.stop(&mut s);
            s.settings = settings;
        }
        self.publish(&s);
    }

    /// A viewer streams the picture (any kind), or none does.
    pub fn set_streaming(&self, on: bool) {
        let mut s = self.lock();
        s.streaming = on;
        self.publish(&s);
    }

    /// How the pointer is driven. A change of pointer kind stops a circle in progress.
    pub fn set_geometry(&self, g: Geometry) {
        let mut s = self.lock();
        if s.geo.absolute != g.absolute {
            self.stop(&mut s);
        }
        s.geo = g;
        self.publish(&s);
    }

    /// The helper: what the primary sent.
    pub fn configure(&self, w: &Wire) {
        let mut s = self.lock();
        let settings = w.settings;
        if settings.check().is_err() {
            tracing::warn!("keep-awake: ignoring settings from the primary that are out of range");
            return;
        }
        if s.settings != settings || s.geo.absolute != w.absolute {
            self.stop(&mut s);
        }
        let changed_mode = s.settings.mode != settings.mode;
        s.settings = settings;
        s.streaming = w.streaming;
        s.geo = Geometry {
            absolute: w.absolute,
            abs_per_px: w.abs_per_px,
            centre: (w.centre[0], w.centre[1]),
        };
        if changed_mode {
            tracing::info!("keep-awake: {} (set by the primary)", settings.mode.name());
        }
        self.publish(&s);
    }

    /// The helper: the link to the primary ended. `on_stream` stops (nobody can tell this
    /// helper whether a viewer still watches); `always` goes on.
    pub fn link_lost(&self) {
        self.set_streaming(false);
    }

    /// The primary: the helper's side changed (connected, too old, circling).
    pub fn set_remote(&self, r: Remote) {
        let mut s = self.lock();
        s.remote = r;
        self.publish(&s);
    }

    /// Real user input arrived (any viewer, paste, wake), before it goes to the backend: a
    /// circle in progress stops at once and puts the pointer back, so the user's event lands
    /// where the user left the pointer. Absolute moves (already mapped into the pointer area)
    /// are remembered as the next circle's start.
    pub fn user_input(&self, ev: Option<&HidEvent>) {
        let mut s = self.lock();
        s.last_input = Instant::now();
        if let Some(ev) = ev {
            track_buttons(&mut s.held, ev);
            if let HidEvent::MouseAbs { x, y } = ev {
                s.last_abs = Some((*x, *y));
            }
        }
        if s.run.is_some() {
            self.stop(&mut s);
            self.publish(&s);
        }
    }

    /// A release the server itself sends for a client that went away: the button is no longer
    /// held, but it is not input (the idle time runs on).
    pub fn released(&self, ev: &HidEvent) {
        track_buttons(&mut self.lock().held, ev);
    }

    fn wanted(s: &State, now: Instant) -> bool {
        let on = match s.settings.mode {
            Mode::Off => false,
            Mode::OnStream => s.streaming,
            Mode::Always => true,
        };
        on && s.held.is_empty() && now.saturating_duration_since(s.last_input) >= s.settings.idle()
    }

    /// One timer step: start, move one step, or stop.
    pub fn tick(&self) {
        let Some(out) = &self.out else { return };
        let mut s = self.lock();
        let now = Instant::now();
        if !Self::wanted(&s, now) {
            if s.run.is_some() {
                self.stop(&mut s);
                self.publish(&s);
            }
            return;
        }
        let started = s.run.is_none();
        if started {
            let switchable = out.state().borrow().mouse_switchable;
            // An unknown absolute position: rather the relative pointer (no jump) when the
            // backend has both; else the middle of the pointer area.
            let absolute = s.geo.absolute && (s.last_abs.is_some() || !switchable);
            let start = s.last_abs.unwrap_or(s.geo.centre);
            s.run = Some(Run {
                k: 0,
                absolute,
                start,
                sent: (0, 0),
                left: start.0 >= 0,
            });
            tracing::debug!(
                "keep-awake: starting ({}, {} pointer)",
                s.settings.mode.name(),
                if absolute { "absolute" } else { "relative" }
            );
        }
        let n = s.settings.steps();
        let radius = f64::from(s.settings.radius);
        let per = s.geo.abs_per_px;
        let r = s.run.as_mut().expect("set above");
        r.k = r.k % n + 1;
        if r.absolute {
            let (ox, oy) = offset(r.k, n, radius * per[0], radius * per[1], r.left);
            let x = clamp16(f64::from(r.start.0) + ox);
            let y = clamp16(f64::from(r.start.1) + oy);
            apply(&**out, HidEvent::MouseAbs { x, y });
        } else {
            let (ox, oy) = offset(r.k, n, radius, radius, true);
            let (tx, ty) = (ox.round() as i32, oy.round() as i32);
            let (dx, dy) = (
                (tx - r.sent.0).clamp(-127, 127),
                (ty - r.sent.1).clamp(-127, 127),
            );
            r.sent = (r.sent.0 + dx, r.sent.1 + dy);
            if dx != 0 || dy != 0 {
                apply(
                    &**out,
                    HidEvent::MouseRel {
                        dx: dx as i8,
                        dy: dy as i8,
                    },
                );
            }
        }
        if started {
            self.publish(&s);
        }
    }

    /// Run the timer (a move every `interval_ms`). Only an engine that moves a pointer here
    /// needs it; it ends when the task is aborted.
    pub fn spawn(self: &Arc<Self>) -> Option<tokio::task::JoinHandle<()>> {
        self.out.as_ref()?;
        let me = self.clone();
        Some(tokio::spawn(async move {
            loop {
                let iv = Duration::from_millis(u64::from(me.lock().settings.interval_ms));
                tokio::time::sleep(iv).await;
                me.tick();
            }
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hid::{Key, MockHid};

    fn on(mode: Mode) -> Settings {
        Settings {
            mode,
            idle_secs: 10,
            ..Default::default()
        }
    }

    fn rel_sum(ev: &[HidEvent]) -> (i32, i32) {
        ev.iter().fold((0, 0), |a, e| match e {
            HidEvent::MouseRel { dx, dy } => (a.0 + i32::from(*dx), a.1 + i32::from(*dy)),
            _ => a,
        })
    }

    async fn run_for(d: Duration) {
        tokio::time::sleep(d).await;
    }

    #[test]
    fn defaults_and_limits() {
        let d = Settings::default();
        assert_eq!(d.mode, Mode::Off);
        assert!(d.check().is_ok());
        assert_eq!(d.steps(), 25);
        for bad in [
            Settings { idle_secs: 0, ..d },
            Settings { radius: 0, ..d },
            Settings { radius: 51, ..d },
            Settings {
                interval_ms: 10,
                ..d
            },
            Settings {
                period_ms: 100,
                ..d
            },
            Settings {
                period_ms: 300,
                interval_ms: 100,
                ..d
            },
        ] {
            assert!(bad.check().is_err(), "{bad:?}");
        }
        let t: Settings = toml::from_str("mode = \"on_stream\"\nidle_secs = 30").unwrap();
        assert_eq!((t.mode, t.idle_secs, t.radius), (Mode::OnStream, 30, 3));
    }

    #[test]
    fn relative_deltas_sum_to_zero_per_circle() {
        for (radius, period, iv) in [
            (3u16, 2000u32, 80u32),
            (1, 200, 50),
            (50, 60_000, 20),
            (7, 1000, 100),
        ] {
            let s = Settings {
                radius,
                period_ms: period,
                interval_ms: iv,
                ..Default::default()
            };
            let n = s.steps();
            let mut sent = (0i32, 0i32);
            let mut max = 0;
            for k in 1..=n {
                let (ox, oy) = offset(k, n, f64::from(radius), f64::from(radius), true);
                let (dx, dy) = (ox.round() as i32 - sent.0, oy.round() as i32 - sent.1);
                max = max.max(dx.abs()).max(dy.abs());
                sent = (sent.0 + dx, sent.1 + dy);
            }
            assert_eq!(sent, (0, 0), "radius {radius}, {n} steps");
            assert!(max <= 127);
        }
        assert_eq!(undo_rel((300, -5)).len(), 3);
        assert_eq!(rel_sum(&undo_rel((300, -5))), (-300, 5));
    }

    #[tokio::test(start_paused = true)]
    async fn starts_after_idle_and_stops_on_input() {
        let mock = Arc::new(MockHid::new());
        let ka = KeepAwake::new(Some(mock.clone()), on(Mode::Always));
        let _t = ka.spawn();
        run_for(Duration::from_secs(9)).await;
        assert!(mock.events().is_empty(), "nothing before idle_secs");
        assert!(!ka.status_now().active);
        run_for(Duration::from_secs(2)).await;
        assert!(ka.status_now().active);
        let ev = mock.events();
        assert!(ev.len() >= 5, "{ev:?}");
        assert!(
            ev.iter().all(|e| matches!(e, HidEvent::MouseRel { .. })),
            "{ev:?}"
        );
        // A key: it stops at once and undoes what it moved.
        let k = HidEvent::Key {
            key: Key::from_web_name("KeyA").unwrap(),
            down: true,
        };
        ka.user_input(Some(&k));
        assert!(!ka.status_now().active);
        assert_eq!(rel_sum(&mock.events()), (0, 0));
        let n = mock.events().len();
        run_for(Duration::from_secs(9)).await;
        assert_eq!(mock.events().len(), n, "quiet until idle again");
        run_for(Duration::from_secs(2)).await;
        assert!(ka.status_now().active, "resumes after idle_secs");
        // Its own moves never count as input: it keeps going circle after circle.
        run_for(Duration::from_secs(20)).await;
        assert!(ka.status_now().active);
        assert!(mock.events().len() > n + 50, "{}", mock.events().len() - n);
    }

    #[tokio::test(start_paused = true)]
    async fn a_held_button_is_input() {
        let mock = Arc::new(MockHid::new());
        let ka = KeepAwake::new(Some(mock.clone()), on(Mode::Always));
        let _t = ka.spawn();
        let button = |down| HidEvent::MouseButton {
            button: MouseButton::Left,
            down,
        };
        ka.user_input(Some(&button(true)));
        run_for(Duration::from_secs(60)).await;
        assert!(mock.events().is_empty(), "no circle while dragging");
        ka.user_input(Some(&button(false)));
        run_for(Duration::from_secs(11)).await;
        assert!(ka.status_now().active);
        // Released by the server for a client that left.
        ka.user_input(Some(&button(true)));
        ka.released(&HidEvent::Clear);
        run_for(Duration::from_secs(11)).await;
        assert!(ka.status_now().active);
    }

    #[tokio::test(start_paused = true)]
    async fn on_stream_waits_for_a_viewer_and_always_does_not() {
        let mock = Arc::new(MockHid::new());
        let ka = KeepAwake::new(Some(mock.clone()), on(Mode::OnStream));
        let _t = ka.spawn();
        run_for(Duration::from_secs(30)).await;
        assert!(mock.events().is_empty(), "no viewer: quiet");
        ka.set_streaming(true);
        run_for(Duration::from_millis(200)).await;
        assert!(ka.status_now().active && !mock.events().is_empty());
        // The last viewer leaves: it stops and puts the pointer back.
        ka.set_streaming(false);
        run_for(Duration::from_millis(200)).await;
        assert!(!ka.status_now().active);
        assert_eq!(rel_sum(&mock.events()), (0, 0));
        // Always: no viewer needed.
        ka.set_settings(on(Mode::Always));
        run_for(Duration::from_millis(200)).await;
        assert!(ka.status_now().active);
        // Off: stops.
        ka.set_settings(on(Mode::Off));
        assert!(!ka.status_now().active);
        assert_eq!(rel_sum(&mock.events()), (0, 0));
    }

    #[tokio::test(start_paused = true)]
    async fn absolute_circles_through_the_last_position_and_returns_to_it() {
        let mock = Arc::new(MockHid::new());
        let ka = KeepAwake::new(Some(mock.clone()), on(Mode::Always));
        let _t = ka.spawn();
        ka.user_input(Some(&HidEvent::MouseAbs { x: 1000, y: -2000 }));
        run_for(Duration::from_secs(10) + Duration::from_millis(2100)).await;
        let ev = mock.events();
        let pts: Vec<(i16, i16)> = ev
            .iter()
            .map(|e| match e {
                HidEvent::MouseAbs { x, y } => (*x, *y),
                e => panic!("not absolute: {e:?}"),
            })
            .collect();
        assert!(pts.len() >= 25);
        // Right half: the circle lies to the left of the start, at most 2 radii away.
        let r = 3.0 * 65535.0 / 1920.0;
        assert!(pts
            .iter()
            .all(|p| p.0 <= 1000 && f64::from(1000 - p.0) <= 2.0 * r + 1.0));
        assert!(pts.iter().any(|p| p.0 < 1000 - 150));
        assert_eq!(pts[24], (1000, -2000), "one circle ends at the start");
        ka.user_input(Some(&HidEvent::MouseAbs { x: 5, y: 5 }));
        assert_eq!(
            mock.events().last(),
            Some(&HidEvent::MouseAbs { x: 1000, y: -2000 }),
            "back to the start before the user's move"
        );
        // A backend with one (absolute) pointer and no known position: the area's middle.
        let mock = Arc::new(MockHid::new());
        let mut st = mock.state().borrow().clone();
        st.mouse_switchable = false;
        mock.set_state(st);
        let ka = KeepAwake::new(Some(mock.clone()), on(Mode::Always));
        ka.set_geometry(Geometry {
            centre: (-100, 0),
            ..Default::default()
        });
        let _t = ka.spawn();
        run_for(Duration::from_secs(11)).await;
        let HidEvent::MouseAbs { x, .. } = mock.events()[0] else {
            panic!()
        };
        assert!(x > -100, "left half: the circle lies to the right");
    }
}
