// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Ahmet OZER

//! MJPEG decoding on several threads, one whole frame per thread.
//!
//! A dongle's JPEG has no restart markers, so one frame cannot be split
//! between cores; instead consecutive frames go to different workers. With
//! `n` workers the decode rate is up to `n / decode time` while the delay of
//! each frame stays one decode time.
//!
//! A new frame goes to the idle worker with the lowest number, so as long as
//! one thread keeps up only that one works. Spreading frames that one core
//! can handle over several made each frame slower on a Zero 2 W (measured:
//! 25 against 37-41 ms at 720p): the four cores share one clock, and the
//! kernel's `schedutil` governor clocks down when no single thread is busy.
//!
//! Queueing is bounded the same way as in the pipeline: a frame waits only
//! if every worker is busy, in a single slot where a newer frame replaces it
//! (the older one is dropped). Results come out newest first: when several
//! are ready only the newest is returned, and a frame older than one already
//! returned is dropped, so the output never goes back in time.
//!
//! Workers signal a finished frame on an `eventfd` that the capture thread
//! polls together with the capture device ([`DecodePool::wake_fd`]).
//!
//! With the hardware decoder ([`DecodePool::with_hardware`]) worker 0 owns
//! it and is the only one given frames; the others wait. When the hardware
//! fails (setup, error, no picture in time), worker 0 decodes that same
//! frame in software, logs one WARN, records the failure for the process
//! ([`hw_jpeg::set_failed`]) and from then on all workers decode in software
//! as without it. A picture the decoder flags as broken is decoded in
//! software too.

use super::hw_jpeg::{self, HwJpegDecoder, HwResult, HwSetup};
use super::jpeg::{Decoded, JpegError, MjpegDecoder};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread::JoinHandle;

/// One frame to decode.
struct Job {
    seq: u64,
    captured_us: u64,
    jpeg: Vec<u8>,
}

/// One decoded (or rejected) frame.
pub struct Done {
    pub captured_us: u64,
    /// The JPEG it came from (to recognise an identical next frame).
    pub jpeg: Vec<u8>,
    /// I420 planes and timing, or why the frame was rejected.
    pub result: Result<(Decoded, Vec<u8>), JpegError>,
    seq: u64,
    /// Which worker decoded it.
    worker: usize,
    /// Decoded by the hardware decoder.
    pub hw: bool,
}

/// What [`DecodePool::take`] found besides the frame it returns.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct TakeInfo {
    /// Decoded frames skipped because a newer one was ready too, or one
    /// newer had already been returned.
    pub stale: u32,
}

#[derive(Default)]
struct State {
    /// A job handed to one worker (by index).
    mailbox: Vec<Option<Job>>,
    /// Workers between taking a job and handing in its result.
    working: Vec<bool>,
    /// A job for whichever worker is free first (all were busy).
    pending: Option<Job>,
    done: Vec<Done>,
    busy: usize,
    stop: bool,
    /// JPEG buffers to reuse.
    spare: Vec<Vec<u8>>,
    /// Worker 0 decodes on the hardware decoder; the others idle.
    hw_active: bool,
}

struct Shared {
    m: Mutex<State>,
    cv: Condvar,
    wake: OwnedFd,
}

fn lock(m: &Mutex<State>) -> MutexGuard<'_, State> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

pub struct DecodePool {
    shared: Arc<Shared>,
    workers: Vec<JoinHandle<()>>,
    next_seq: u64,
    /// Sequence number of the last frame returned by `take`.
    last_out: Option<u64>,
}

impl DecodePool {
    /// Start `threads` (at least 1) decode threads.
    pub fn new(threads: usize) -> std::io::Result<Self> {
        Self::with_hardware(threads, None)
    }

    /// Like [`DecodePool::new`]; with `hw`, worker 0 decodes on the hardware
    /// decoder and the other workers only take over if it fails.
    pub fn with_hardware(threads: usize, hw: Option<HwSetup>) -> std::io::Result<Self> {
        // SAFETY: plain syscall; the fd is owned below.
        let fd = unsafe { libc::eventfd(0, libc::EFD_NONBLOCK | libc::EFD_CLOEXEC) };
        if fd < 0 {
            return Err(std::io::Error::last_os_error());
        }
        let shared = Arc::new(Shared {
            m: Mutex::default(),
            cv: Condvar::new(),
            // SAFETY: fd was just created and is owned by nobody else.
            wake: unsafe { OwnedFd::from_raw_fd(fd) },
        });
        let threads = threads.max(1);
        {
            let mut g = lock(&shared.m);
            g.mailbox.resize_with(threads, || None);
            g.working.resize(threads, false);
            g.hw_active = hw.is_some();
        }
        let mut hw = hw;
        let mut pool = Self {
            shared,
            workers: Vec::new(),
            next_seq: 0,
            last_out: None,
        };
        for i in 0..threads {
            let s = pool.shared.clone();
            let hw = if i == 0 { hw.take() } else { None };
            let h = std::thread::Builder::new()
                .name(format!("jpeg-decode-{i}"))
                .spawn(move || worker(&s, i, hw))?;
            pool.workers.push(h);
        }
        Ok(pool)
    }

    pub fn threads(&self) -> usize {
        self.workers.len()
    }

    /// Frames go to the hardware decoder (it has not failed).
    pub fn hardware_active(&self) -> bool {
        lock(&self.shared.m).hw_active
    }

    /// Readable when a decoded frame is waiting in [`DecodePool::take`].
    pub fn wake_fd(&self) -> RawFd {
        self.shared.wake.as_raw_fd()
    }

    /// Frames being decoded or waiting for a worker.
    pub fn in_flight(&self) -> usize {
        let g = lock(&self.shared.m);
        g.busy + g.mailbox.iter().filter(|m| m.is_some()).count() + usize::from(g.pending.is_some())
    }

    /// Queue a copy of `jpeg`. Returns true if this replaced a frame that
    /// was still waiting for a worker (that frame is dropped).
    pub fn submit(&mut self, jpeg: &[u8], captured_us: u64) -> bool {
        let seq = self.next_seq;
        self.next_seq += 1;
        let mut g = lock(&self.shared.m);
        let mut buf = g.spare.pop().unwrap_or_default();
        buf.clear();
        buf.extend_from_slice(jpeg);
        let job = Job {
            seq,
            captured_us,
            jpeg: buf,
        };
        let eligible = if g.hw_active { 1 } else { g.mailbox.len() };
        let free = (0..eligible).find(|&i| !g.working[i] && g.mailbox[i].is_none());
        let mut replaced = false;
        if let Some(i) = free {
            g.mailbox[i] = Some(job);
        } else if let Some(old) = g.pending.replace(job) {
            replaced = true;
            g.spare.push(old.jpeg);
        }
        drop(g);
        // Few workers: waking all and letting each check its mailbox is
        // simpler than a condvar per worker.
        self.shared.cv.notify_all();
        replaced
    }

    /// The newest finished frame not older than one already returned, if
    /// any. Older finished frames are dropped and counted in `TakeInfo`.
    /// Rejected frames are returned too (their `result` is the error), so
    /// the caller can count them.
    pub fn take(&mut self) -> (Option<Done>, TakeInfo) {
        let mut buf = [0u8; 8];
        // SAFETY: reads 8 bytes into a local buffer; EAGAIN when empty is fine.
        let _ = unsafe { libc::read(self.wake_fd(), buf.as_mut_ptr().cast(), 8) };
        let mut g = lock(&self.shared.m);
        let mut info = TakeInfo::default();
        if g.done.is_empty() {
            return (None, info);
        }
        let newest = g
            .done
            .iter()
            .enumerate()
            .max_by_key(|(_, d)| d.seq)
            .map(|(i, _)| i)
            .expect("not empty");
        let d = g.done.swap_remove(newest);
        let st = &mut *g;
        for o in st.done.drain(..) {
            info.stale += 1;
            st.spare.push(o.jpeg);
        }
        drop(g);
        if self.last_out.is_some_and(|l| d.seq < l) {
            info.stale += 1;
            self.recycle(d.jpeg);
            return (None, info);
        }
        self.last_out = Some(d.seq);
        (Some(d), info)
    }

    /// Give a JPEG buffer from [`Done`] back for reuse.
    pub fn recycle(&self, jpeg: Vec<u8>) {
        let mut g = lock(&self.shared.m);
        if g.spare.len() < 2 * self.workers.len() + 2 {
            g.spare.push(jpeg);
        }
    }
}

impl Drop for DecodePool {
    fn drop(&mut self) {
        lock(&self.shared.m).stop = true;
        self.shared.cv.notify_all();
        for h in self.workers.drain(..) {
            let _ = h.join();
        }
    }
}

fn worker(s: &Shared, me: usize, hw: Option<HwSetup>) {
    let mut dec = MjpegDecoder::new();
    let mut hw = hw.map(|h| (HwJpegDecoder::new(h.cfg, h.opener), h.label));
    loop {
        let job = {
            let mut g = lock(&s.m);
            loop {
                if g.stop {
                    return;
                }
                let may_take_pending = me == 0 || !g.hw_active;
                if let Some(j) = g.mailbox[me]
                    .take()
                    .or_else(|| g.pending.take_if(|_| may_take_pending))
                {
                    g.busy += 1;
                    g.working[me] = true;
                    break j;
                }
                g = s.cv.wait(g).unwrap_or_else(|e| e.into_inner());
            }
        };
        let mut out = Vec::new();
        let mut on_hw = false;
        let mut hw_result = None;
        if let Some((d, _)) = hw.as_mut() {
            hw_result = Some(d.decode_i420(&job.jpeg, &mut out));
        }
        let result = match hw_result {
            Some(HwResult::Ok(d)) => {
                on_hw = true;
                Ok((d, out))
            }
            Some(HwResult::Bad(e)) => Err(e),
            other => {
                if let Some(HwResult::Failed(e)) = other {
                    let (_, label) = hw.take().expect("hardware decoder in use");
                    tracing::warn!(
                        "video: hardware MJPEG decoder {label} failed ({e}); decoding in software \
                         from now on (until unkvm restarts)"
                    );
                    hw_jpeg::set_failed(e.to_string());
                    lock(&s.m).hw_active = false;
                    s.cv.notify_all();
                }
                dec.decode_i420(&job.jpeg, &mut out).map(|d| (d, out))
            }
        };
        {
            let mut g = lock(&s.m);
            g.busy -= 1;
            g.working[me] = false;
            g.done.push(Done {
                captured_us: job.captured_us,
                jpeg: job.jpeg,
                result,
                seq: job.seq,
                worker: me,
                hw: on_hw,
            });
        }
        let one: u64 = 1;
        // SAFETY: writes 8 bytes from a local; the eventfd only overflows
        // after 2^64 - 2 unread wakes.
        let _ = unsafe { libc::write(s.wake.as_raw_fd(), (&one as *const u64).cast(), 8) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    const P720_420: &[u8] = include_bytes!("fixtures/720p_420.jpg");
    const P720_422: &[u8] = include_bytes!("fixtures/720p_422.jpg");

    /// Wait for the next returned frame; `TakeInfo` sums every `take` made.
    fn wait_take(p: &mut DecodePool) -> (Done, TakeInfo) {
        let t = Instant::now();
        let mut sum = TakeInfo::default();
        loop {
            let mut fd = libc::pollfd {
                fd: p.wake_fd(),
                events: libc::POLLIN,
                revents: 0,
            };
            // SAFETY: one valid pollfd.
            unsafe { libc::poll(&mut fd, 1, 100) };
            let (d, i) = p.take();
            sum.stale += i.stale;
            if let Some(d) = d {
                return (d, sum);
            }
            assert!(t.elapsed() < Duration::from_secs(10), "no result");
        }
    }

    #[test]
    fn decodes_and_wakes() {
        let mut p = DecodePool::new(2).unwrap();
        assert_eq!(p.threads(), 2);
        assert!(!p.submit(P720_420, 7));
        let (d, _) = wait_take(&mut p);
        assert_eq!(d.captured_us, 7);
        assert_eq!(d.jpeg, P720_420);
        let (info, out) = d.result.unwrap();
        assert_eq!((info.width, info.height), (1280, 720));
        assert_eq!(out.len(), 1280 * 720 * 3 / 2);
        // Same output as a decoder on this thread.
        let mut own = Vec::new();
        MjpegDecoder::new().decode_i420(P720_420, &mut own).unwrap();
        assert_eq!(out, own);
        assert_eq!(p.in_flight(), 0);
    }

    #[test]
    fn errors_come_back_as_results() {
        let mut p = DecodePool::new(1).unwrap();
        p.submit(&P720_420[..P720_420.len() / 2], 1);
        let (d, _) = wait_take(&mut p);
        assert_eq!(d.result.unwrap_err(), JpegError::Incomplete);
    }

    #[test]
    fn output_never_goes_back_in_time() {
        // Many frames into two workers, taken as they come: the returned
        // capture times only increase, and every frame is either returned,
        // dropped as stale, or replaced while waiting.
        let mut p = DecodePool::new(2).unwrap();
        let (mut got, mut stale, mut replaced) = (Vec::new(), 0u32, 0u32);
        for i in 0..40u64 {
            let jpeg = if i % 3 == 0 { P720_422 } else { P720_420 };
            replaced += u32::from(p.submit(jpeg, i));
            std::thread::sleep(Duration::from_millis(2));
            let (d, info) = p.take();
            stale += info.stale;
            if let Some(d) = d {
                got.push(d.captured_us);
            }
        }
        while p.in_flight() > 0 || got.last() != Some(&39) {
            let (d, info) = wait_take(&mut p);
            stale += info.stale;
            got.push(d.captured_us);
        }
        let (d, info) = p.take();
        assert!(d.is_none());
        stale += info.stale;
        assert!(got.windows(2).all(|w| w[0] < w[1]), "{got:?}");
        assert_eq!(got.len() as u32 + stale + replaced, 40, "{got:?}");
        assert_eq!(*got.last().unwrap(), 39, "the newest frame comes out");
    }

    #[test]
    fn one_frame_at_a_time_stays_on_the_first_worker() {
        let mut p = DecodePool::new(3).unwrap();
        for i in 0..6 {
            p.submit(P720_420, i);
            let (d, _) = wait_take(&mut p);
            assert_eq!((d.captured_us, d.worker), (i, 0));
            // Let the worker go back to waiting.
            while p.in_flight() > 0 {
                std::thread::sleep(Duration::from_millis(1));
            }
        }
    }

    #[test]
    fn two_workers_decode_in_parallel() {
        // Feed both workers at once; with two cores both finish in about
        // one decode time. Only checks that both are used.
        if std::thread::available_parallelism().map_or(1, |n| n.get()) < 2 {
            return;
        }
        let mut p = DecodePool::new(2).unwrap();
        p.submit(P720_422, 1);
        std::thread::sleep(Duration::from_millis(1));
        p.submit(P720_422, 2);
        std::thread::sleep(Duration::from_millis(1));
        assert_eq!(p.in_flight(), 2);
        let mut seen = Vec::new();
        while seen.last() != Some(&2) {
            let (d, _) = wait_take(&mut p);
            seen.push(d.captured_us);
        }
    }

    fn hw_pool(mode: crate::video::hw_jpeg::tests::Mode, threads: usize) -> DecodePool {
        let (opener, _) = crate::video::hw_jpeg::tests::fake_opener(mode);
        let setup = HwSetup {
            opener,
            cfg: crate::video::hw_jpeg::tests::quick(),
            label: "fake".into(),
        };
        DecodePool::with_hardware(threads, Some(setup)).unwrap()
    }

    fn software(jpeg: &[u8]) -> Vec<u8> {
        let mut v = Vec::new();
        MjpegDecoder::new().decode_i420(jpeg, &mut v).unwrap();
        v
    }

    #[test]
    fn hardware_decodes_on_worker_0_only() {
        use crate::video::hw_jpeg::tests::Mode;
        let mut p = hw_pool(Mode::Works, 3);
        assert!(p.hardware_active());
        // Two frames at once: the second waits for worker 0 instead of
        // going to a software worker.
        p.submit(P720_422, 1);
        p.submit(P720_420, 2);
        let mut got = Vec::new();
        while got.last() != Some(&2) {
            let (d, _) = wait_take(&mut p);
            assert!(d.hw, "decoded on the hardware");
            assert_eq!(d.worker, 0);
            let jpeg = if d.captured_us == 1 {
                P720_422
            } else {
                P720_420
            };
            assert_eq!(d.result.unwrap().1, software(jpeg));
            got.push(d.captured_us);
        }
        assert!(p.hardware_active());
    }

    #[test]
    fn hardware_that_never_outputs_falls_back_on_the_same_frame() {
        use crate::video::hw_jpeg::tests::Mode;
        let mut p = hw_pool(Mode::NeverOutputs, 2);
        let t = Instant::now();
        p.submit(P720_420, 1);
        let (d, _) = wait_take(&mut p);
        assert_eq!(d.captured_us, 1, "the same frame comes back");
        assert!(!d.hw);
        assert_eq!(d.result.unwrap().1, software(P720_420));
        assert!(t.elapsed() < Duration::from_secs(3), "{:?}", t.elapsed());
        assert!(!p.hardware_active());
        // Both workers take frames again.
        p.submit(P720_422, 2);
        std::thread::sleep(Duration::from_millis(1));
        p.submit(P720_422, 3);
        let mut seen = Vec::new();
        while seen.last() != Some(&3) {
            let (d, _) = wait_take(&mut p);
            assert!(!d.hw);
            seen.push(d.captured_us);
        }
    }

    #[test]
    fn hardware_start_failure_falls_back() {
        use crate::video::hw_jpeg::tests::Mode;
        let mut p = hw_pool(Mode::StartFails, 1);
        p.submit(P720_422, 1);
        let (d, _) = wait_take(&mut p);
        assert!(!d.hw);
        assert!(d.result.is_ok());
        assert!(!p.hardware_active());
    }

    #[test]
    fn hardware_stall_or_error_mid_stream_falls_back_within_a_frame() {
        use crate::video::hw_jpeg::tests::Mode;
        for mode in [Mode::StallsAfter(3), Mode::ErrorsAfter(3)] {
            let mut p = hw_pool(mode, 2);
            for i in 0..3 {
                p.submit(P720_420, i);
                let (d, _) = wait_take(&mut p);
                assert!(d.hw, "{mode:?} frame {i}");
            }
            let t = Instant::now();
            p.submit(P720_422, 3);
            let (d, _) = wait_take(&mut p);
            assert_eq!(d.captured_us, 3, "{mode:?}");
            assert!(!d.hw, "{mode:?}");
            assert_eq!(d.result.unwrap().1, software(P720_422));
            assert!(
                t.elapsed() < Duration::from_secs(3),
                "{mode:?} {:?}",
                t.elapsed()
            );
            assert!(!p.hardware_active());
        }
    }

    #[test]
    fn flagged_hardware_pictures_are_decoded_in_software() {
        use crate::video::hw_jpeg::tests::Mode;
        let mut p = hw_pool(Mode::Flags, 1);
        for i in 0..5 {
            p.submit(P720_420, i);
            let (d, _) = wait_take(&mut p);
            assert!(!d.hw);
            assert_eq!(d.result.unwrap().1, software(P720_420));
        }
        // Three flagged in a row count as a failure.
        assert!(!p.hardware_active());
    }

    /// Not a test of correctness: frames arrive at 30 fps and go through
    /// pools of 1, 2 and 3 threads; prints the rate that comes out and the
    /// delay from arrival to decoded. Run with
    /// `cargo test --release decode_pool_timing -- --nocapture`; set
    /// `UNKVM_BENCH_JPEGS=a.jpg:b.jpg` to time other frames too.
    #[test]
    fn decode_pool_timing() {
        let mut inputs: Vec<(String, Vec<u8>)> =
            vec![("720p 4:2:2 fixture".into(), P720_422.to_vec())];
        if let Ok(list) = std::env::var("UNKVM_BENCH_JPEGS") {
            for p in list.split(':').filter(|p| !p.is_empty()) {
                inputs.push((p.to_string(), std::fs::read(p).unwrap()));
            }
        }
        let n = if cfg!(debug_assertions) { 6 } else { 90 };
        let interval = Duration::from_micros(33_333);
        for (name, jpeg) in &inputs {
            for threads in 1..=3 {
                let mut p = DecodePool::new(threads).unwrap();
                let start = Instant::now();
                let (mut out, mut delays, mut lost) = (0u32, Vec::new(), 0u32);
                let mut next = start;
                for i in 0..n {
                    while Instant::now() < next {
                        let (d, info) = p.take();
                        lost += info.stale;
                        if let Some(d) = d {
                            out += 1;
                            delays.push(start.elapsed().as_micros() as u64 - d.captured_us);
                        }
                        std::thread::sleep(Duration::from_micros(200));
                    }
                    let _ = i;
                    lost += u32::from(p.submit(jpeg, start.elapsed().as_micros() as u64));
                    next += interval;
                }
                while p.in_flight() > 0 {
                    std::thread::sleep(Duration::from_micros(200));
                }
                let (d, info) = p.take();
                lost += info.stale;
                if let Some(d) = d {
                    out += 1;
                    delays.push(start.elapsed().as_micros() as u64 - d.captured_us);
                }
                let secs = start.elapsed().as_secs_f64();
                delays.sort_unstable();
                println!(
                    "pool {name}: {threads} thread(s): {:.1} fps out of 30 ({out} of {n}, {lost} skipped), \
                     arrival to decoded median {:.1} ms max {:.1} ms",
                    f64::from(out) / secs,
                    delays[delays.len() / 2] as f64 / 1000.0,
                    *delays.last().unwrap() as f64 / 1000.0
                );
            }
        }
    }
}
