// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Ahmet OZER

//! Capture mode choice: the resolutions and frame rates the capture device
//! offers as MJPEG, the mode in use, and a request to change it while the
//! source runs (`PUT /api/video/settings`, `capture`).
//!
//! The source owns the device and runs on the pipeline's capture thread, so
//! the web side talks to it through a [`CaptureControl`]: the API stores a
//! request and waits for the source to answer; the source checks for a
//! request on each step, restarts the capture with the new mode, and on a
//! failure goes back to the previous one and reports why.
//!
//! While the pipeline is stopped (no viewer) nothing answers. The request is
//! then only remembered and the source uses it when it opens the device
//! (and falls back to the last mode that worked if that fails).

use serde::{Deserialize, Serialize};
use std::io;
use std::sync::{Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

/// A source that polled this recently is running (its steps are at most about 100 ms).
/// A failed read of the device's modes is not tried again sooner than this.
const RETRY_LIST: Duration = Duration::from_secs(5);
const ACTIVE_WITHIN: Duration = Duration::from_millis(1500);

/// A capture mode: size and frame rate (whole frames per second).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CaptureMode {
    pub width: u32,
    pub height: u32,
    pub fps: u32,
}

impl std::fmt::Display for CaptureMode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}x{}@{}", self.width, self.height, self.fps)
    }
}

/// One frame size with the frame rates it is offered at, fastest first.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ModeSize {
    pub width: u32,
    pub height: u32,
    pub fps: Vec<u32>,
}

/// Largest size first, so the UI's list starts with the best picture.
pub fn sort_sizes(v: &mut [ModeSize]) {
    v.sort_by(|a, b| {
        (u64::from(b.width) * u64::from(b.height), b.width)
            .cmp(&(u64::from(a.width) * u64::from(a.height), a.width))
    });
    for s in v.iter_mut() {
        s.fps.sort_unstable_by(|a, b| b.cmp(a));
        s.fps.dedup();
    }
}

/// Whether `m` is one of `sizes`.
pub fn offered(sizes: &[ModeSize], m: CaptureMode) -> bool {
    sizes
        .iter()
        .any(|s| s.width == m.width && s.height == m.height && s.fps.contains(&m.fps))
}

/// How a change ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    /// Capturing in this mode now.
    Applied(CaptureMode),
    /// There is no device now: the mode is kept and used when it returns.
    Deferred,
    /// The mode failed; `restored` is the one capture went back to (`None`
    /// when that failed too and the device is being reopened).
    Failed {
        error: String,
        restored: Option<CaptureMode>,
    },
}

/// Reads what the device offers when the source is not running. Opens the
/// device itself; may block.
pub type Lister = Box<dyn Fn() -> io::Result<Vec<ModeSize>> + Send + Sync>;

struct Inner {
    modes: Option<Vec<ModeSize>>,
    current: Option<CaptureMode>,
    /// What the next open (or the pending request) uses.
    wanted: CaptureMode,
    /// The last mode that streamed, to go back to.
    last_good: Option<CaptureMode>,
    /// Requests so far, and the one answered last.
    asked: u64,
    answered: u64,
    outcome: Option<Outcome>,
    /// Why the last attempt failed (kept until the next success).
    error: Option<String>,
    polled: Option<Instant>,
    /// A failed device read, and when: not repeated within [`RETRY_LIST`].
    list_failed: Option<(Instant, String)>,
}

/// Shared between the source (device side) and the web API.
pub struct CaptureControl {
    inner: Mutex<Inner>,
    cv: Condvar,
    lister: Option<Lister>,
}

/// What the API shows.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct CaptureInfo {
    pub modes: Vec<ModeSize>,
    /// Being captured now (`None`: not streaming, or no device).
    pub current: Option<CaptureMode>,
    /// Asked for; used at the next open if not applied yet.
    pub wanted: CaptureMode,
    /// The source is running and will answer a request.
    pub active: bool,
    /// Why the last change failed, or why the device cannot be read.
    pub error: Option<String>,
}

fn lock(m: &Mutex<Inner>) -> MutexGuard<'_, Inner> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

impl CaptureControl {
    pub fn new(wanted: CaptureMode, lister: Option<Lister>) -> Self {
        Self {
            inner: Mutex::new(Inner {
                modes: None,
                current: None,
                wanted,
                last_good: None,
                asked: 0,
                answered: 0,
                outcome: None,
                error: None,
                polled: None,
                list_failed: None,
            }),
            cv: Condvar::new(),
            lister,
        }
    }

    // ---- web side

    /// The modes (reading the device if the source has not yet, and is not
    /// running), the current and wanted mode. Blocks while reading the device.
    pub fn info(&self) -> CaptureInfo {
        let need_list = {
            let g = lock(&self.inner);
            g.modes.is_none()
                && g.list_failed
                    .as_ref()
                    .is_none_or(|(t, _)| t.elapsed() >= RETRY_LIST)
        };
        if need_list {
            if let Some(l) = &self.lister {
                let r = l();
                let mut g = lock(&self.inner);
                match r {
                    Ok(mut v) => {
                        sort_sizes(&mut v);
                        g.list_failed = None;
                        if g.modes.is_none() {
                            g.modes = Some(v);
                        }
                    }
                    Err(e) => {
                        g.list_failed = Some((
                            Instant::now(),
                            format!("cannot read the capture modes: {e}"),
                        ));
                    }
                }
            }
        }
        let g = lock(&self.inner);
        CaptureInfo {
            modes: g.modes.clone().unwrap_or_default(),
            current: g.current,
            wanted: g.wanted,
            active: Self::active_in(&g),
            error: g
                .error
                .clone()
                .or_else(|| g.list_failed.as_ref().map(|x| x.1.clone())),
        }
    }

    fn active_in(g: &Inner) -> bool {
        g.polled.is_some_and(|t| t.elapsed() < ACTIVE_WITHIN)
    }

    /// The modes known so far (no device access).
    pub fn known_modes(&self) -> Option<Vec<ModeSize>> {
        lock(&self.inner).modes.clone()
    }

    pub fn last_error(&self) -> Option<String> {
        lock(&self.inner).error.clone()
    }

    pub fn wanted(&self) -> CaptureMode {
        lock(&self.inner).wanted
    }

    pub fn current(&self) -> Option<CaptureMode> {
        lock(&self.inner).current
    }

    /// Ask for `m`. Returns the request number and whether a running source
    /// will answer it (else it is only remembered for the next open).
    pub fn request(&self, m: CaptureMode) -> (u64, bool) {
        let mut g = lock(&self.inner);
        g.wanted = m;
        g.asked += 1;
        g.outcome = None;
        let active = Self::active_in(&g);
        if !active {
            // Nobody will answer: the next open uses it; count it as answered.
            g.answered = g.asked;
        }
        (g.asked, active)
    }

    /// Wait for the answer to request `n`.
    pub fn wait(&self, n: u64, timeout: Duration) -> Option<Outcome> {
        let end = Instant::now() + timeout;
        let mut g = lock(&self.inner);
        loop {
            if g.answered >= n {
                return g.outcome.clone();
            }
            let left = end.checked_duration_since(Instant::now())?;
            g = self
                .cv
                .wait_timeout(g, left)
                .unwrap_or_else(|e| e.into_inner())
                .0;
        }
    }

    // ---- source side

    /// Called on every source step: marks the source running and returns an
    /// unanswered request.
    pub fn poll(&self) -> Option<(u64, CaptureMode)> {
        let mut g = lock(&self.inner);
        g.polled = Some(Instant::now());
        (g.answered < g.asked).then_some((g.asked, g.wanted))
    }

    /// The source stopped polling (the pipeline stopped).
    pub fn idle(&self) {
        lock(&self.inner).polled = None;
    }

    pub fn answer(&self, n: u64, o: Outcome) {
        let mut g = lock(&self.inner);
        match &o {
            Outcome::Deferred => {}
            Outcome::Applied(m) => {
                g.wanted = *m;
                g.error = None;
            }
            Outcome::Failed { error, .. } => {
                g.error = Some(error.clone());
                // Back to what worked (nothing to go back to at the first open).
                if let Some(good) = g.last_good {
                    g.wanted = good;
                }
            }
        }
        // Only the newest request is answered; older ones are overtaken.
        if n >= g.answered {
            g.answered = n.max(g.answered);
            g.outcome = Some(o);
        }
        self.cv.notify_all();
    }

    /// The source began streaming in `m`.
    pub fn set_current(&self, m: Option<CaptureMode>) {
        let mut g = lock(&self.inner);
        g.current = m;
        if let Some(m) = m {
            g.last_good = Some(m);
        }
    }

    pub fn last_good(&self) -> Option<CaptureMode> {
        lock(&self.inner).last_good
    }

    /// An open with `wanted` failed and the source went back to `to`.
    pub fn fell_back(&self, to: CaptureMode, error: String) {
        let mut g = lock(&self.inner);
        g.wanted = to;
        g.error = Some(error);
    }

    pub fn set_modes(&self, mut v: Vec<ModeSize>) {
        sort_sizes(&mut v);
        lock(&self.inner).modes = Some(v);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn m(w: u32, h: u32, fps: u32) -> CaptureMode {
        CaptureMode {
            width: w,
            height: h,
            fps,
        }
    }

    #[test]
    fn sizes_are_sorted_largest_first_and_rates_fastest_first() {
        let mut v = vec![
            ModeSize {
                width: 640,
                height: 480,
                fps: vec![15, 30, 30],
            },
            ModeSize {
                width: 1920,
                height: 1080,
                fps: vec![5, 30],
            },
        ];
        sort_sizes(&mut v);
        assert_eq!(v[0].width, 1920);
        assert_eq!(v[0].fps, vec![30, 5]);
        assert_eq!(v[1].fps, vec![30, 15], "duplicates removed");
        assert!(offered(&v, m(640, 480, 15)));
        assert!(!offered(&v, m(640, 480, 5)));
        assert!(!offered(&v, m(800, 600, 30)));
    }

    #[test]
    fn a_request_nobody_polls_is_remembered_not_waited_for() {
        let c = CaptureControl::new(m(1280, 720, 30), None);
        let (n, active) = c.request(m(640, 480, 15));
        assert!(!active);
        assert_eq!(c.wanted(), m(640, 480, 15));
        assert!(c.poll().is_none(), "already counted as answered");
        assert_eq!(c.wait(n, Duration::from_millis(1)), None);
    }

    #[test]
    fn a_polling_source_gets_the_request_and_answers() {
        let c = std::sync::Arc::new(CaptureControl::new(m(1280, 720, 30), None));
        assert!(c.poll().is_none());
        let (n, active) = c.request(m(640, 480, 15));
        assert!(active);
        let c2 = c.clone();
        let t = std::thread::spawn(move || c2.wait(n, Duration::from_secs(2)));
        let (got, want) = c.poll().unwrap();
        assert_eq!((got, want), (n, m(640, 480, 15)));
        c.answer(n, Outcome::Applied(want));
        assert_eq!(t.join().unwrap(), Some(Outcome::Applied(want)));
        assert!(c.poll().is_none());
    }

    #[test]
    fn a_failed_request_puts_wanted_back() {
        let c = CaptureControl::new(m(1280, 720, 30), None);
        c.set_current(Some(m(1280, 720, 30)));
        c.poll();
        let (n, _) = c.request(m(640, 480, 15));
        c.answer(
            n,
            Outcome::Failed {
                error: "busy".into(),
                restored: Some(m(1280, 720, 30)),
            },
        );
        assert_eq!(c.wanted(), m(1280, 720, 30));
        assert_eq!(c.info().error.as_deref(), Some("busy"));
        c.answer(n + 1, Outcome::Applied(m(1280, 720, 30)));
        assert_eq!(c.info().error, None);
    }

    #[test]
    fn info_reads_the_device_through_the_lister_when_the_source_has_not() {
        let l: Lister = Box::new(|| {
            Ok(vec![ModeSize {
                width: 640,
                height: 360,
                fps: vec![30],
            }])
        });
        let c = CaptureControl::new(m(640, 360, 30), Some(l));
        assert_eq!(c.info().modes.len(), 1);
        let l: Lister = Box::new(|| Err(io::Error::from_raw_os_error(libc::ENODEV)));
        let c = CaptureControl::new(m(640, 360, 30), Some(l));
        let i = c.info();
        assert!(i.modes.is_empty());
        assert!(i.error.unwrap().contains("cannot read"));
    }
}
