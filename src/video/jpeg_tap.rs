// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Ahmet OZER

//! The newest JPEG from the source, for MJPEG passthrough viewers
//! (`GET /api/video/mjpeg`).
//!
//! A source that has JPEG frames (a USB dongle in MJPEG mode; the test
//! pattern and the placeholders, encoded by [`super::jpeg_enc`]) publishes
//! each one here before any decode. Only the newest picture is kept (a
//! `watch` channel): a slow viewer skips pictures, it never queues them.
//! A frame byte-identical to the one held is a repeat: it does not wake
//! anyone, it only moves [`JpegTap::last_repeat_us`].
//!
//! `want_raw` tells the source whether anyone needs decoded frames (an
//! H.264 viewer). Without one a dongle's JPEGs are not decoded at all.

use super::jpeg;
use bytes::Bytes;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use tokio::sync::watch;

/// A larger JPEG is not passed on (a 1080p dongle frame is 100-600 KB).
pub const MAX_JPEG_BYTES: usize = 4 * 1024 * 1024;

#[derive(Debug)]
pub struct JpegFrame {
    /// Counts distinct pictures published since the server started, from 1.
    pub seq: u64,
    /// Capture time, see [`super::now_us`].
    pub captured_us: u64,
    pub width: u32,
    pub height: u32,
    pub data: Bytes,
}

/// Whether the source gives JPEG frames.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Availability {
    /// Not known until the source has opened its device.
    Unknown,
    Yes,
    No(String),
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TapStats {
    pub published: u64,
    pub repeats: u64,
    /// Not a whole JPEG (cut short), no size in it, or above [`MAX_JPEG_BYTES`].
    pub rejected: u64,
}

struct Inner {
    seq: u64,
    last_repeat_us: u64,
    /// Capture time of the first frame of the held picture, or of the
    /// earlier moment the pipeline already knew the picture was unchanged.
    since_us: Option<u64>,
    /// Carried in from the pipeline for the first picture of a viewing run.
    seed_us: Option<u64>,
    stats: TapStats,
    availability: Availability,
}

pub struct JpegTap {
    tx: watch::Sender<Option<Arc<JpegFrame>>>,
    want_raw: AtomicBool,
    inner: Mutex<Inner>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Publish {
    Fresh,
    Repeat,
    Rejected,
    NoViewers,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

impl JpegTap {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            tx: watch::channel(None).0,
            want_raw: AtomicBool::new(true),
            inner: Mutex::new(Inner {
                seq: 0,
                last_repeat_us: 0,
                since_us: None,
                seed_us: None,
                stats: TapStats::default(),
                availability: Availability::Unknown,
            }),
        })
    }

    /// Someone holds a receiver (an MJPEG viewer).
    pub fn has_viewers(&self) -> bool {
        self.tx.receiver_count() > 0
    }

    /// Someone needs decoded frames (H.264 viewers).
    pub fn want_raw(&self) -> bool {
        self.want_raw.load(Ordering::SeqCst)
    }

    pub fn set_want_raw(&self, on: bool) {
        self.want_raw.store(on, Ordering::SeqCst);
    }

    pub fn availability(&self) -> Availability {
        lock(&self.inner).availability.clone()
    }

    pub fn set_availability(&self, a: Availability) {
        let mut g = lock(&self.inner);
        if g.availability != a {
            match &a {
                Availability::No(why) => {
                    tracing::info!("video: MJPEG passthrough unavailable: {why}")
                }
                Availability::Yes => tracing::debug!("video: source gives JPEG frames"),
                Availability::Unknown => {}
            }
            g.availability = a;
        }
    }

    pub fn stats(&self) -> TapStats {
        lock(&self.inner).stats
    }

    /// When the held picture was last seen again (a repeat), else 0.
    pub fn last_repeat_us(&self) -> u64 {
        lock(&self.inner).last_repeat_us
    }

    /// The picture is still current as of this capture time: the newest
    /// repeat of the held picture, else its own capture time.
    pub fn current_as_of_us(f: &JpegFrame, last_repeat_us: u64) -> u64 {
        f.captured_us.max(last_repeat_us)
    }

    /// How long the held picture has been the newest one, ms, while the
    /// source still delivers it (a fresh picture or a repeat within the last
    /// 2 s); `None` without a picture or when frames stopped.
    pub fn unchanged_ms(&self, now_us: u64) -> Option<u64> {
        let f = self.latest()?;
        let (repeat, since) = {
            let g = lock(&self.inner);
            (g.last_repeat_us, g.since_us.unwrap_or(f.captured_us))
        };
        let seen = Self::current_as_of_us(&f, repeat);
        (now_us.saturating_sub(seen) <= 2_000_000)
            .then(|| now_us.saturating_sub(since.min(f.captured_us)) / 1000)
    }

    /// Capture starts afresh: forget the held picture (it may be from before
    /// capture was off) so the first frame is published as new.
    pub fn reset_run(&self) {
        let mut g = lock(&self.inner);
        g.last_repeat_us = 0;
        g.since_us = None;
        g.seed_us = None;
        drop(g);
        self.tx.send_replace(None);
    }

    /// A viewer is about to subscribe. With no other viewer the held picture
    /// is not tracked any more, so it is dropped; `seed_us` is when the
    /// pipeline (H.264 side) knows the picture to have last changed, if it
    /// has been watching it, and counts for the first picture.
    pub fn begin_viewing(&self, seed_us: Option<u64>) {
        if self.has_viewers() {
            return;
        }
        let mut g = lock(&self.inner);
        g.last_repeat_us = 0;
        g.since_us = None;
        g.seed_us = seed_us;
        drop(g);
        self.tx.send_replace(None);
    }

    /// The picture held now, without becoming a viewer.
    pub fn latest(&self) -> Option<Arc<JpegFrame>> {
        self.tx.borrow().clone()
    }

    pub fn subscribe(&self) -> watch::Receiver<Option<Arc<JpegFrame>>> {
        self.tx.subscribe()
    }

    /// Offer a frame. Copied only when it is new and someone watches.
    pub fn publish(&self, data: &[u8], captured_us: u64) -> Publish {
        if !self.has_viewers() {
            return Publish::NoViewers;
        }
        let held = self.tx.borrow().is_some();
        let same = self
            .tx
            .borrow()
            .as_ref()
            .is_some_and(|f| f.data.len() >= data.len() && same_jpeg(&f.data, data));
        let mut g = lock(&self.inner);
        if same {
            g.stats.repeats += 1;
            g.last_repeat_us = captured_us;
            return Publish::Repeat;
        }
        let dims = jpeg::dimensions(data);
        let (Some((width, height)), true, true) =
            (dims, data.len() <= MAX_JPEG_BYTES, jpeg::is_complete(data))
        else {
            g.stats.rejected += 1;
            if g.stats.rejected == 1 || g.stats.rejected.is_multiple_of(100) {
                tracing::warn!(
                    "video: MJPEG passthrough: frame of {} bytes not passed on (incomplete, \
                     no size, or over {MAX_JPEG_BYTES}); {} so far",
                    data.len(),
                    g.stats.rejected
                );
            }
            return Publish::Rejected;
        };
        g.seq += 1;
        g.stats.published += 1;
        g.last_repeat_us = 0;
        // A change ends any earlier "unchanged" knowledge; the first picture of
        // a run continues what the pipeline already saw.
        let seed = g.seed_us.take().filter(|_| !held);
        g.since_us = Some(seed.map_or(captured_us, |s| s.min(captured_us)));
        let frame = JpegFrame {
            seq: g.seq,
            captured_us,
            width,
            height,
            data: Bytes::from(jpeg::with_tables(data).into_owned()),
        };
        drop(g);
        self.tx.send_replace(Some(Arc::new(frame)));
        Publish::Fresh
    }
}

/// `held` is what was sent (tables possibly inserted), `new` is raw from the
/// source. Equal if the raw bytes are equal, or equal after inserting tables.
fn same_jpeg(held: &[u8], new: &[u8]) -> bool {
    if held.len() == new.len() {
        return held == new;
    }
    held.len() == new.len() + jpeg::STD_DHT.len() && *jpeg::with_tables(new) == *held
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::video::jpeg_enc::JpegEncoder;

    fn jpeg(level: u8) -> Vec<u8> {
        let (w, h) = (32usize, 16usize);
        let mut d = vec![level; w * h * 3 / 2];
        d[w * h..].fill(128);
        JpegEncoder::new(75).encode_i420(&d, 32, 16).unwrap()
    }

    #[test]
    fn identical_frames_count_unchanged_from_the_first_one_and_are_current_by_the_last() {
        // Fake clock: explicit capture times, in us.
        let tap = JpegTap::new();
        let _rx = tap.subscribe();
        let a = jpeg(10);
        let s = 1_000_000u64;
        assert_eq!(tap.publish(&a, 10 * s), Publish::Fresh);
        for t in (11..=150).step_by(1) {
            assert_eq!(tap.publish(&a, t * s), Publish::Repeat);
        }
        let f = tap.latest().unwrap();
        assert_eq!(f.captured_us, 10 * s);
        // Unchanged since the first identical frame (140 s), and the picture
        // is current as of the newest repeat: a send now is not 140 s late.
        assert_eq!(tap.unchanged_ms(150 * s), Some(140_000));
        assert_eq!(JpegTap::current_as_of_us(&f, tap.last_repeat_us()), 150 * s);
        // A different frame restarts the count.
        assert_eq!(tap.publish(&jpeg(200), 151 * s), Publish::Fresh);
        assert_eq!(tap.unchanged_ms(152 * s), Some(1_000));
    }

    #[test]
    fn a_new_run_forgets_the_old_picture_and_counts_from_its_own_start() {
        let tap = JpegTap::new();
        let rx = tap.subscribe();
        let a = jpeg(10);
        let s = 1_000_000u64;
        assert_eq!(tap.publish(&a, 10 * s), Publish::Fresh);
        tap.reset_run(); // capture stopped and started again
        assert!(tap.latest().is_none());
        // The same bytes at 100 s are the first picture of the new run.
        assert_eq!(tap.publish(&a, 100 * s), Publish::Fresh);
        assert_eq!(tap.unchanged_ms(101 * s), Some(1_000));
        drop(rx);
    }

    #[test]
    fn the_first_picture_of_a_viewer_continues_what_the_pipeline_knew() {
        let tap = JpegTap::new();
        let s = 1_000_000u64;
        tap.begin_viewing(Some(20 * s));
        let _rx = tap.subscribe();
        assert_eq!(tap.publish(&jpeg(10), 100 * s), Publish::Fresh);
        assert_eq!(
            tap.unchanged_ms(101 * s),
            Some(81_000),
            "from the pipeline's time"
        );
        assert_eq!(tap.publish(&jpeg(10), 102 * s), Publish::Repeat);
        assert_eq!(tap.unchanged_ms(103 * s), Some(83_000));
        // A real change drops the seed.
        assert_eq!(tap.publish(&jpeg(200), 104 * s), Publish::Fresh);
        assert_eq!(tap.unchanged_ms(105 * s), Some(1_000));
        // A second viewer joining a running tap changes nothing.
        let _rx2 = tap.subscribe();
        tap.begin_viewing(Some(0));
        assert!(tap.latest().is_some());
        assert_eq!(tap.unchanged_ms(105 * s), Some(1_000));
    }

    #[test]
    fn publishes_only_with_viewers_and_skips_repeats() {
        let tap = JpegTap::new();
        let a = jpeg(10);
        assert_eq!(tap.publish(&a, 1), Publish::NoViewers);
        let mut rx = tap.subscribe();
        assert_eq!(tap.publish(&a, 2), Publish::Fresh);
        assert!(rx.has_changed().unwrap());
        let f = rx.borrow_and_update().clone().unwrap();
        assert_eq!((f.seq, f.width, f.height, f.captured_us), (1, 32, 16, 2));
        assert_eq!(tap.publish(&a, 3), Publish::Repeat);
        assert!(!rx.has_changed().unwrap(), "a repeat wakes nobody");
        assert_eq!(tap.last_repeat_us(), 3);
        // Held since 2 us, seen again at 3 us.
        assert_eq!(tap.unchanged_ms(12_002), Some(12));
        assert_eq!(tap.unchanged_ms(3 + 2_000_001), None, "frames stopped");
        assert_eq!(tap.publish(&jpeg(200), 4), Publish::Fresh);
        assert_eq!(rx.borrow_and_update().as_ref().unwrap().seq, 2);
        assert_eq!(tap.last_repeat_us(), 0);
        let s = tap.stats();
        assert_eq!((s.published, s.repeats, s.rejected), (2, 1, 0));
    }

    #[test]
    fn rejects_broken_and_oversized() {
        let tap = JpegTap::new();
        let _rx = tap.subscribe();
        let a = jpeg(10);
        assert_eq!(tap.publish(&a[..a.len() - 10], 1), Publish::Rejected);
        let mut big = a.clone();
        big.splice(2..2, std::iter::repeat_n(0u8, MAX_JPEG_BYTES));
        assert_eq!(tap.publish(&big, 2), Publish::Rejected);
        assert_eq!(tap.stats().rejected, 2);
    }

    #[test]
    fn frames_without_tables_get_them() {
        let a = jpeg(10);
        // Cut the DHT segments out (as some dongles send them).
        let at = a
            .windows(jpeg::STD_DHT.len())
            .position(|w| w == jpeg::STD_DHT)
            .unwrap();
        let mut bare = a.clone();
        bare.drain(at..at + jpeg::STD_DHT.len());
        let tap = JpegTap::new();
        let mut rx = tap.subscribe();
        assert_eq!(tap.publish(&bare, 1), Publish::Fresh);
        assert_eq!(&rx.borrow_and_update().as_ref().unwrap().data[..], &a[..]);
        assert_eq!(tap.publish(&bare, 2), Publish::Repeat);
    }
}
