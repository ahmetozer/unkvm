// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Ahmet OZER

//! The capture device's JPEG quality, changed while it runs (`video.jpeg_quality`,
//! `PUT /api/video/settings`): 1 to 100, or 0 to leave the device's own quality untouched.
//!
//! Two backends, tried in this order: the V4L2 control `V4L2_CID_JPEG_COMPRESSION_QUALITY`
//! of the video node, and the MS21xx vendor HID commands ([`ms21xx`]). A device with neither
//! has no such setting.
//!
//! The value is written again every time the device starts capturing (a replug restores the
//! device's own). Writes take a while over HID, so they never run on the capture thread, and
//! one lock serialises them.

pub mod ms21xx;

use super::v4l2::device::Device;
use super::v4l2::sys::V4L2_CID_JPEG_COMPRESSION_QUALITY;
use serde::Serialize;
use std::io;
use std::path::Path;
use std::sync::{Arc, Mutex, MutexGuard};

pub const MAX: u8 = 100;

/// One way of setting the quality of an opened device.
pub trait Backend: Send + Sync {
    fn name(&self) -> &'static str;
    /// Set quality `q`, 1 to 100.
    fn apply(&self, q: u8) -> io::Result<()>;
    /// Back to the device's own quality. `false`: not possible until it is re-plugged.
    fn reset(&self) -> io::Result<bool> {
        Ok(false)
    }
}

struct V4l2 {
    dev: Arc<Device>,
    min: i32,
    max: i32,
    default: i32,
}

impl Backend for V4l2 {
    fn name(&self) -> &'static str {
        "v4l2"
    }

    fn apply(&self, q: u8) -> io::Result<()> {
        let v = i32::from(q).clamp(self.min, self.max.max(self.min));
        self.dev.set_control(V4L2_CID_JPEG_COMPRESSION_QUALITY, v)
    }

    fn reset(&self) -> io::Result<bool> {
        self.dev
            .set_control(V4L2_CID_JPEG_COMPRESSION_QUALITY, self.default)?;
        Ok(true)
    }
}

/// The backend for the video node `dev`, if it has one.
pub fn detect(dev: &Arc<Device>) -> Option<Arc<dyn Backend>> {
    if let Ok(Some(c)) = dev.query_control(V4L2_CID_JPEG_COMPRESSION_QUALITY) {
        return Some(Arc::new(V4l2 {
            dev: dev.clone(),
            min: c.minimum,
            max: c.maximum,
            default: c.default_value,
        }));
    }
    ms21xx::detect(Path::new("/sys"), dev.path())
}

/// Finds the backend while the source is not capturing. May block.
pub type Prober = Box<dyn Fn() -> Option<Arc<dyn Backend>> + Send + Sync>;

/// What the API shows.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct QualityInfo {
    pub supported: bool,
    /// 1 to 100; 0: the device's own quality.
    pub value: u8,
    /// `"v4l2"` or `"ms21xx"`.
    pub backend: Option<&'static str>,
    /// Why the last write failed.
    pub error: Option<String>,
}

#[derive(Debug, PartialEq, Eq)]
pub enum SetError {
    Unsupported,
    Failed(String),
}

#[derive(Default)]
struct State {
    wanted: u8,
    /// The device being captured from: `Some(None)` is one without a backend.
    open: Option<Option<Arc<dyn Backend>>>,
    /// What has been written since the device started, not to write it twice.
    written: u8,
    error: Option<String>,
}

/// Shared between the source (device side) and the web API.
#[derive(Default)]
pub struct QualityControl {
    state: Mutex<State>,
    /// Held for a whole write.
    write: Mutex<()>,
    prober: Option<Prober>,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

impl QualityControl {
    pub fn new(prober: Option<Prober>) -> Self {
        Self {
            prober,
            ..Default::default()
        }
    }

    pub fn wanted(&self) -> u8 {
        lock(&self.state).wanted
    }

    /// The configured value, used from the first start of the capture.
    pub fn set_initial(&self, q: u8) {
        lock(&self.state).wanted = q.min(MAX);
    }

    fn backend(&self) -> Option<Arc<dyn Backend>> {
        let open = lock(&self.state).open.clone();
        match open {
            Some(b) => b,
            None => self.prober.as_ref().and_then(|p| p()),
        }
    }

    /// May read the device: keep off the async threads.
    pub fn info(&self) -> QualityInfo {
        let backend = self.backend();
        let g = lock(&self.state);
        QualityInfo {
            supported: backend.is_some(),
            value: g.wanted,
            backend: backend.map(|b| b.name()),
            error: g.error.clone(),
        }
    }

    /// Change the value: written now if the device is capturing, else at its next start.
    /// A failed write keeps the previous value. Blocks for the write.
    pub fn set(&self, q: u8) -> Result<(), SetError> {
        let _w = lock(&self.write);
        let q = q.min(MAX);
        if self.backend().is_none() {
            // Nothing to leave untouched either way.
            if q != 0 {
                return Err(SetError::Unsupported);
            }
            lock(&self.state).wanted = q;
            return Ok(());
        }
        // Read again: the device may have closed while it was probed.
        let open = lock(&self.state).open.clone().flatten();
        if let Some(b) = open {
            let r = if q == 0 {
                b.reset().map(|_| ())
            } else {
                b.apply(q)
            };
            if let Err(e) = r {
                let msg = format!("cannot set the JPEG quality: {e}");
                tracing::warn!("video: {msg}");
                lock(&self.state).error = Some(msg.clone());
                return Err(SetError::Failed(msg));
            }
            tracing::info!("video: JPEG quality set to {}", describe(q));
        }
        let mut g = lock(&self.state);
        g.written = q;
        g.wanted = q;
        g.error = None;
        Ok(())
    }

    /// The device started capturing; `backend` is what it offers. Writes the chosen value on
    /// its own thread.
    pub fn started(self: &Arc<Self>, backend: Option<Arc<dyn Backend>>) {
        {
            let mut g = lock(&self.state);
            g.open = Some(backend.clone());
            g.written = 0;
            g.error = None;
        }
        if backend.is_none() {
            return;
        }
        // The value is read by the thread, under the write lock: a change made right now
        // is not missed.
        let me = self.clone();
        let spawned = std::thread::Builder::new()
            .name("jpeg-quality".into())
            .spawn(move || me.write_wanted());
        if let Err(e) = spawned {
            tracing::warn!("video: cannot set the JPEG quality: {e}");
        }
    }

    /// Write the value in force to the open device.
    fn write_wanted(&self) {
        let _w = lock(&self.write);
        let (q, b) = {
            let g = lock(&self.state);
            let due = g.wanted != 0 && g.wanted != g.written;
            (g.wanted, g.open.clone().flatten().filter(|_| due))
        };
        let Some(b) = b else {
            return;
        };
        match b.apply(q) {
            Ok(()) => {
                lock(&self.state).written = q;
                tracing::info!("video: JPEG quality set to {q}");
            }
            Err(e) => {
                let msg = format!("cannot set the JPEG quality: {e}");
                tracing::warn!("video: {msg}");
                lock(&self.state).error = Some(msg);
            }
        }
    }

    pub fn closed(&self) {
        lock(&self.state).open = None;
    }
}

fn describe(q: u8) -> String {
    match q {
        0 => "the device's own".into(),
        q => q.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};

    #[derive(Default)]
    struct Fake {
        written: Mutex<Vec<u8>>,
        fail: AtomicBool,
    }

    impl Backend for Fake {
        fn name(&self) -> &'static str {
            "fake"
        }
        fn apply(&self, q: u8) -> io::Result<()> {
            if self.fail.load(Ordering::SeqCst) {
                return Err(io::Error::other("gone"));
            }
            lock(&self.written).push(q);
            Ok(())
        }
    }

    fn wait_for(f: &Fake, want: &[u8]) {
        let end = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while lock(&f.written).as_slice() != want && std::time::Instant::now() < end {
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        assert_eq!(lock(&f.written).as_slice(), want);
    }

    #[test]
    fn written_at_every_start_and_on_change_but_not_while_closed_or_unset() {
        let f = Arc::new(Fake::default());
        let b: Arc<dyn Backend> = f.clone();
        let p = b.clone();
        let c = Arc::new(QualityControl::new(Some(Box::new(move || Some(p.clone())))));
        c.started(Some(b.clone()));
        c.closed();
        c.set(40).unwrap();
        assert!(lock(&f.written).is_empty(), "unset, then closed");
        c.started(Some(b.clone()));
        wait_for(&f, &[40]);
        c.set(60).unwrap();
        c.closed();
        c.started(Some(b));
        wait_for(&f, &[40, 60, 60]);
        f.fail.store(true, Ordering::SeqCst);
        assert!(matches!(c.set(10), Err(SetError::Failed(_))));
        let i = c.info();
        assert_eq!((i.value, i.supported), (60, true));
        assert!(i.error.is_some());
    }

    #[test]
    fn a_device_without_a_backend_is_unsupported() {
        let c = Arc::new(QualityControl::new(None));
        assert_eq!(c.set(50), Err(SetError::Unsupported));
        assert_eq!(c.set(0), Ok(()));
        c.started(None);
        assert_eq!(c.info(), QualityInfo::default());
    }
}
