// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Ahmet OZER

//! The microphone's jitter buffer, without I/O: where each packet's samples go
//! ([`Sequencer`]) and what the sound card gets each period ([`Playout`]).
//!
//! - Packets carry their RTP timestamp (48 kHz). A packet before the expected one is late (or a
//!   duplicate) and dropped, however late it is, unless its sequence number says the stream
//!   started again (see [`Sequencer::place`]); a gap of up to [`MAX_CONCEAL`] is filled by the
//!   decoder's loss concealment; a larger jump (the browser paused sending) starts afresh.
//! - Decoded samples wait in a FIFO. Playback starts once [`Playout::target`] samples are there
//!   (prebuffer); when the FIFO runs dry the card gets silence and the FIFO fills to the target
//!   again (an underrun, counted).
//! - Drift between the browser's clock and the USB host's: the FIFO's average level is kept
//!   near the target by dropping or repeating one sample per period (at most 1/480, about
//!   2000 ppm; real clocks differ by well under 200 ppm). A burst far above the target (after a
//!   network stall) is cut back to the target at once. Nothing grows without bound.

use std::collections::VecDeque;

/// Samples per second (RTP clock and playback).
pub const RATE: u32 = 48_000;
/// Largest gap filled by concealment: 100 ms.
pub const MAX_CONCEAL: u32 = RATE / 10;
/// A packet more than this far behind the expected time is "very late".
pub const VERY_LATE: u32 = RATE;
/// This many very late packets in a row, none with a newer sequence number: a new stream whose
/// numbers happen to lie behind the old one's (another sender), not stragglers.
pub const RESTART_AFTER: u32 = 3;

/// What to do with a packet of RTP time `ts`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Place {
    /// The expected packet (or the first one).
    Next,
    /// `n` samples were lost before it: conceal them, then decode it.
    AfterGap(u32),
    /// Older than expected: drop it.
    Late,
    /// A jump: decode it without concealment and play on from here.
    Restart,
}

/// Tracks the RTP time of the next expected sample.
#[derive(Debug, Default)]
pub struct Sequencer {
    next: Option<u32>,
    /// Sequence number of the last packet played.
    last_seq: Option<u16>,
    /// Very late packets in a row.
    very_late: u32,
}

impl Sequencer {
    pub fn reset(&mut self) {
        *self = Self::default();
    }

    /// Where a packet with sequence number `seq` and time `ts` goes. Call
    /// [`Sequencer::played`] after decoding it.
    ///
    /// A packet behind the expected time is late, also when it is more than [`VERY_LATE`]
    /// behind (a straggler held up in a stalled link): it must not pull the stream back by
    /// seconds. Only when its sequence number is newer than the last one played (the sender's
    /// time jumped back: a new stream), or after [`RESTART_AFTER`] very late packets in a row
    /// (another sender), the stream starts again from it.
    pub fn place(&mut self, seq: u16, ts: u32) -> Place {
        let Some(next) = self.next else {
            return Place::Next;
        };
        let d = ts.wrapping_sub(next) as i32;
        let p = if d == 0 {
            Place::Next
        } else if d > 0 && d as u32 <= MAX_CONCEAL {
            Place::AfterGap(d as u32)
        } else if d > 0 {
            Place::Restart
        } else if d.unsigned_abs() <= VERY_LATE {
            Place::Late
        } else {
            let newer = self.last_seq.is_some_and(|l| {
                let s = seq.wrapping_sub(l);
                s != 0 && s < 0x8000
            });
            self.very_late += 1;
            if newer || self.very_late >= RESTART_AFTER {
                Place::Restart
            } else {
                return Place::Late;
            }
        };
        if p != Place::Late {
            self.very_late = 0;
        }
        p
    }

    /// The packet `seq` at `ts` gave `samples` samples.
    pub fn played(&mut self, seq: u16, ts: u32, samples: u32) {
        self.next = Some(ts.wrapping_add(samples));
        self.last_seq = Some(seq);
        self.very_late = 0;
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Phase {
    /// Filling to the target; the card gets silence.
    Buffering,
    Playing,
}

/// Counters since the player started.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Counts {
    /// Periods that ran out of samples while playing.
    pub underruns: u64,
    /// Samples dropped (drift correction) and repeated.
    pub drift_dropped: u64,
    pub drift_inserted: u64,
    /// Samples thrown away because the FIFO was far above the target.
    pub overflow_dropped: u64,
    /// Samples played from the FIFO (not silence).
    pub played: u64,
    /// Silent samples given to the card (buffering, underruns, no stream).
    pub silence: u64,
}

/// The FIFO between the decoder and the sound card.
#[derive(Debug)]
pub struct Playout {
    fifo: VecDeque<i16>,
    phase: Phase,
    /// FIFO level the drift control aims at, samples.
    target: usize,
    /// Above `target + overflow` the FIFO is cut back to `target`.
    overflow: usize,
    /// Average FIFO level (exponential, after each period), samples.
    avg: f64,
    pub counts: Counts,
}

/// Deadband of the drift control around the target, samples (10 ms: half a packet, the
/// sawtooth of 20 ms packets played in 10 ms periods stays inside it).
const DEADBAND: f64 = (RATE / 100) as f64;
/// Weight of each period in the average level (about 0.5 s with 10 ms periods).
const AVG_WEIGHT: f64 = 1.0 / 50.0;

impl Playout {
    /// `target`: the FIFO level to keep, samples (the jitter allowance); `overflow`: how far
    /// above it a burst may go before it is cut.
    pub fn new(target: usize, overflow: usize) -> Self {
        Self {
            fifo: VecDeque::with_capacity(target + overflow + RATE as usize / 10),
            phase: Phase::Buffering,
            target,
            overflow,
            avg: target as f64,
            counts: Counts::default(),
        }
    }

    pub fn target(&self) -> usize {
        self.target
    }

    /// Samples waiting.
    pub fn level(&self) -> usize {
        self.fifo.len()
    }

    pub fn playing(&self) -> bool {
        self.phase == Phase::Playing
    }

    /// Decoded samples arrived.
    pub fn push(&mut self, pcm: &[i16]) {
        self.fifo.extend(pcm.iter().copied());
        let cap = self.target + self.overflow;
        if self.fifo.len() > cap {
            let cut = self.fifo.len() - self.target;
            self.fifo.drain(..cut);
            self.counts.overflow_dropped += cut as u64;
            self.avg = self.target as f64;
        }
    }

    /// The next `n` samples for the card, into `out` (cleared first).
    pub fn period(&mut self, n: usize, out: &mut Vec<i16>) {
        out.clear();
        if self.phase == Phase::Buffering {
            if self.fifo.len() >= self.target && !self.fifo.is_empty() {
                self.phase = Phase::Playing;
                self.avg = self.fifo.len() as f64;
            } else {
                out.resize(n, 0);
                self.counts.silence += n as u64;
                return;
            }
        }
        // Drift: one sample more or less from the FIFO for this period.
        let take = if self.avg > self.target as f64 + DEADBAND && self.fifo.len() > n + 1 {
            n + 1
        } else if self.avg < self.target as f64 - DEADBAND && n > 2 {
            n - 1
        } else {
            n
        };
        if self.fifo.len() < take {
            // Underrun: what is there, then silence; fill to the target again.
            let have = self.fifo.len();
            out.extend(self.fifo.drain(..));
            out.resize(n, 0);
            self.counts.played += have as u64;
            self.counts.silence += (n - have) as u64;
            self.counts.underruns += 1;
            self.phase = Phase::Buffering;
            return;
        }
        out.extend(self.fifo.drain(..take));
        self.counts.played += take as u64;
        match take.cmp(&n) {
            std::cmp::Ordering::Greater => {
                // Merge two neighbours in the middle into their mean.
                let m = take / 2;
                out[m] = ((i32::from(out[m]) + i32::from(out[m + 1])) / 2) as i16;
                out.remove(m + 1);
                self.counts.drift_dropped += 1;
            }
            std::cmp::Ordering::Less => {
                // Put the mean of two neighbours between them.
                let m = take / 2;
                let v = ((i32::from(out[m - 1]) + i32::from(out[m])) / 2) as i16;
                out.insert(m, v);
                self.counts.drift_inserted += 1;
            }
            std::cmp::Ordering::Equal => {}
        }
        self.avg += (self.fifo.len() as f64 - self.avg) * AVG_WEIGHT;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sequencer_places_packets() {
        let mut s = Sequencer::default();
        assert_eq!(s.place(10, 1000), Place::Next);
        s.played(10, 1000, 960);
        assert_eq!(s.place(11, 1960), Place::Next);
        assert_eq!(s.place(10, 1000), Place::Late);
        assert_eq!(s.place(12, 1960 + 960), Place::AfterGap(960));
        assert_eq!(
            s.place(16, 1960 + MAX_CONCEAL),
            Place::AfterGap(MAX_CONCEAL)
        );
        assert_eq!(s.place(17, 1960 + MAX_CONCEAL + 960), Place::Restart);
        // Across the 32-bit wrap.
        s.played(20, u32::MAX - 100, 960);
        assert_eq!(s.place(21, 859), Place::Next);
        s.reset();
        assert_eq!(s.place(0, 5), Place::Next);
    }

    #[test]
    fn a_very_late_packet_is_late_unless_the_stream_restarted() {
        let mut s = Sequencer::default();
        let base = 10 * RATE;
        s.played(500, base, 960);
        let next = base + 960;
        // A straggler 2 s old (an older sequence number): dropped, the stream goes on.
        assert_eq!(s.place(400, next - 2 * RATE), Place::Late);
        assert_eq!(s.place(501, next), Place::Next);
        s.played(501, next, 960);
        let next = next + 960;
        // Time 2 s back but a newer sequence number: the sender's clock jumped, a new stream.
        assert_eq!(s.place(502, next - 2 * RATE), Place::Restart);
        // Another sender whose numbers lie behind: a few packets are dropped, then it plays.
        let mut s = Sequencer::default();
        s.played(500, base, 960);
        let other = base - 5 * RATE;
        for k in 0..RESTART_AFTER - 1 {
            assert_eq!(s.place(100 + k as u16, other + k * 960), Place::Late);
        }
        let k = RESTART_AFTER - 1;
        assert_eq!(s.place(100 + k as u16, other + k * 960), Place::Restart);
        // Stragglers between on-time packets never add up to a restart.
        let mut s = Sequencer::default();
        let mut ts = base;
        for i in 0..10u16 {
            s.played(500 + i, ts, 960);
            ts += 960;
            assert_eq!(s.place(400, base - 2 * RATE), Place::Late);
        }
    }

    /// Feed 20 ms packets with `ppm` more samples per second than the card takes in 10 ms
    /// periods, for `secs`; the FIFO's level at the end and the counts.
    fn run(ppm: f64, secs: u32, jitter: impl Fn(u32) -> u32) -> (Playout, Vec<usize>) {
        let mut p = Playout::new(1440, 4800);
        let mut out = Vec::new();
        let mut levels = Vec::new();
        // Time in µs; packets of 960 samples come every 20 ms * (1 - ppm) (a faster sender).
        let pkt_us = 20_000.0 * (1.0 - ppm / 1e6);
        let mut next_pkt = 0.0f64;
        let mut i = 0u32;
        let mut due: Vec<(f64, u32)> = Vec::new();
        for period in 0..(secs * 100) {
            let now = f64::from(period) * 10_000.0;
            while next_pkt <= now + 10_000.0 {
                due.push((next_pkt + f64::from(jitter(i)), i));
                next_pkt += pkt_us;
                i += 1;
            }
            due.sort_by(|a, b| a.0.total_cmp(&b.0));
            while due.first().is_some_and(|d| d.0 <= now) {
                let (_, k) = due.remove(0);
                let v = (k % 100) as i16;
                p.push(&[v; 960]);
            }
            p.period(480, &mut out);
            assert_eq!(out.len(), 480);
            levels.push(p.level());
        }
        (p, levels)
    }

    #[test]
    fn steady_stream_plays_at_the_target_without_corrections() {
        let (p, levels) = run(0.0, 20, |_| 0);
        assert_eq!(p.counts.underruns, 0);
        assert_eq!(p.counts.overflow_dropped, 0);
        assert!(
            p.counts.drift_dropped + p.counts.drift_inserted < 5,
            "{:?}",
            p.counts
        );
        let max = *levels[100..].iter().max().unwrap();
        assert!(max <= 1440 + 960, "max level {max}");
    }

    #[test]
    fn clock_drift_is_absorbed_both_ways() {
        for ppm in [800.0, -800.0] {
            let (p, levels) = run(ppm, 120, |_| 0);
            let tail = &levels[levels.len() - 1000..];
            let avg = tail.iter().sum::<usize>() as f64 / tail.len() as f64;
            assert!(
                (avg - 1440.0).abs() < 700.0,
                "{ppm} ppm: average level {avg}, {:?}",
                p.counts
            );
            assert_eq!(p.counts.overflow_dropped, 0, "{ppm}: {:?}", p.counts);
            assert!(p.counts.underruns <= 1, "{ppm}: {:?}", p.counts);
            if ppm > 0.0 {
                assert!(p.counts.drift_dropped > 1000, "{:?}", p.counts);
            } else {
                assert!(p.counts.drift_inserted > 1000, "{:?}", p.counts);
            }
        }
    }

    #[test]
    fn jitter_within_the_target_causes_no_underrun() {
        // Up to 25 ms late, pseudo-random.
        let (p, _) = run(0.0, 30, |i| (i.wrapping_mul(2_654_435_761) >> 7) % 25_000);
        assert_eq!(p.counts.underruns, 0, "{:?}", p.counts);
    }

    #[test]
    fn a_stall_underruns_then_a_burst_is_cut_back() {
        let mut p = Playout::new(1440, 4800);
        let mut out = Vec::new();
        p.push(&[1; 1920]);
        p.period(480, &mut out);
        assert!(p.playing() && out.iter().all(|&s| s == 1));
        for _ in 0..3 {
            p.period(480, &mut out);
        }
        // 1920 - 4 * 480 = 0 left: the next period is silent and counted.
        p.period(480, &mut out);
        assert!(out.iter().all(|&s| s == 0));
        assert_eq!(p.counts.underruns, 1);
        assert!(!p.playing());
        // Below the target: still silence.
        p.push(&[2; 960]);
        p.period(480, &mut out);
        assert!(out.iter().all(|&s| s == 0) && !p.playing());
        // A burst of 200 ms: cut to the target.
        p.push(&[3; 9600]);
        assert_eq!(p.level(), 1440);
        assert!(p.counts.overflow_dropped > 0);
        p.period(480, &mut out);
        assert!(p.playing() && out.iter().all(|&s| s == 3));
    }

    #[test]
    fn drift_steps_keep_the_waveform_continuous() {
        let mut p = Playout::new(1440, 4800);
        let ramp: Vec<i16> = (0..4000).map(|i| i as i16).collect();
        p.push(&ramp);
        p.avg = 10_000.0; // far above: drop one
        let mut out = Vec::new();
        p.period(480, &mut out);
        assert_eq!(out.len(), 480);
        assert_eq!(p.counts.drift_dropped, 1);
        assert!(out.windows(2).all(|w| (w[1] - w[0]).abs() <= 2), "{out:?}");
        p.avg = 0.0; // far below: repeat one
        p.period(480, &mut out);
        assert_eq!(p.counts.drift_inserted, 1);
        assert!(out.windows(2).all(|w| (w[1] - w[0]).abs() <= 1));
    }
}
