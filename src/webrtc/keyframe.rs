// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Ahmet OZER

//! Merges keyframe requests so the encoder is asked at most once per interval.
//!
//! Two kinds of callers:
//! - [`KeyframeGate::request`]: a PLI/FIR from a viewer (or the page's own
//!   `POST .../keyframe`). Outside the interval the encoder is asked at once.
//!   Inside it the request is merged into the ask already made, unless that
//!   ask's keyframe left before the request could have seen it: a request
//!   that arrives more than [`IN_FLIGHT`] after the last keyframe was written
//!   means that keyframe did not help (lost, or not decodable), so it is kept
//!   and served when the interval ends ([`KeyframeGate::take_due`]).
//! - [`KeyframeGate::retry`]: a session that is waiting for a keyframe (new
//!   viewer, skipped frames). The engine calls it on every turn while such a
//!   session exists, so the wait ends at the latest one interval later.

use std::time::{Duration, Instant};

pub const MIN_INTERVAL: Duration = Duration::from_millis(500);
/// A keyframe written this long before a request may still be on its way to
/// the viewer: the request is answered by it.
pub const IN_FLIGHT: Duration = Duration::from_millis(150);

#[derive(Debug)]
pub struct KeyframeGate {
    interval: Duration,
    last_ask: Option<Instant>,
    /// Times the encoder was asked.
    pub asks: u64,
    /// Viewer requests dropped because an ask was made less than `interval` ago.
    pub merged: u64,
    /// Merged requests that no keyframe answered, served when the interval ended.
    pub deferred: u64,
    /// The earliest request not answered by a keyframe yet.
    pending: Option<Instant>,
    last_written: Option<Instant>,
}

impl KeyframeGate {
    pub fn new(interval: Duration) -> Self {
        Self {
            interval,
            last_ask: None,
            asks: 0,
            merged: 0,
            deferred: 0,
            pending: None,
            last_written: None,
        }
    }

    fn allowed(&self, now: Instant) -> bool {
        self.last_ask
            .is_none_or(|t| now.saturating_duration_since(t) >= self.interval)
    }

    fn ask(&mut self, now: Instant) -> bool {
        self.last_ask = Some(now);
        self.asks += 1;
        self.pending = None;
        true
    }

    /// A viewer asked for a keyframe. Returns true if the encoder must be asked now.
    pub fn request(&mut self, now: Instant) -> bool {
        if self.allowed(now) {
            self.ask(now)
        } else {
            self.merged += 1;
            let answered = self
                .last_written
                .is_some_and(|w| w + IN_FLIGHT >= now && self.last_ask.is_some_and(|a| w >= a));
            if !answered && self.pending.is_none() {
                self.pending = Some(now);
            }
            false
        }
    }

    /// A keyframe was written to the viewers at `at`.
    pub fn keyframe_written(&mut self, at: Instant) {
        self.last_written = Some(at);
        if self.pending.is_some_and(|p| at + IN_FLIGHT >= p) {
            self.pending = None;
        }
    }

    /// A merged request is still unanswered and the interval has ended.
    /// Returns true if the encoder must be asked now.
    pub fn take_due(&mut self, now: Instant) -> bool {
        if self.pending.is_some() && self.allowed(now) {
            self.deferred += 1;
            self.ask(now)
        } else {
            false
        }
    }

    /// A merged request waits for the interval to end.
    pub fn has_pending(&self) -> bool {
        self.pending.is_some()
    }

    /// A session is waiting for a keyframe. Returns true if the encoder must be asked now.
    pub fn retry(&mut self, now: Instant) -> bool {
        self.allowed(now) && self.ask(now)
    }

    /// When the next ask becomes possible (for the engine's wake-up deadline).
    pub fn next_allowed(&self) -> Option<Instant> {
        self.last_ask.map(|t| t + self.interval)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn requests_inside_interval_are_merged() {
        let t0 = Instant::now();
        let mut g = KeyframeGate::new(MIN_INTERVAL);
        assert!(g.request(t0));
        assert!(!g.request(t0 + Duration::from_millis(50)));
        assert!(!g.retry(t0 + Duration::from_millis(499)));
        assert!(g.retry(t0 + Duration::from_millis(500)));
        assert!(!g.request(t0 + Duration::from_millis(600)));
        assert!(g.request(t0 + Duration::from_millis(1000)));
        assert_eq!((g.asks, g.merged), (3, 2));
        assert_eq!(g.next_allowed(), Some(t0 + Duration::from_millis(1500)));
    }

    fn ms(t0: Instant, n: u64) -> Instant {
        t0 + Duration::from_millis(n)
    }

    #[test]
    fn a_request_the_last_keyframe_did_not_answer_is_served_after_the_interval() {
        let t0 = Instant::now();
        let mut g = KeyframeGate::new(MIN_INTERVAL);
        // New viewer: ask, keyframe written 40 ms later, lost on the way.
        assert!(g.retry(t0));
        g.keyframe_written(ms(t0, 40));
        // The browser's PLI 300 ms later is inside the interval: merged but kept.
        assert!(!g.request(ms(t0, 300)));
        assert!(g.has_pending());
        assert!(!g.take_due(ms(t0, 499)));
        assert!(g.take_due(ms(t0, 500)), "served when the interval ends");
        assert!(!g.has_pending());
        assert_eq!((g.asks, g.merged, g.deferred), (2, 1, 1));
    }

    #[test]
    fn a_request_answered_by_a_keyframe_in_flight_is_dropped() {
        let t0 = Instant::now();
        let mut g = KeyframeGate::new(MIN_INTERVAL);
        assert!(g.request(t0));
        // Second PLI 50 ms later; the keyframe for the first left at 40 ms
        // and is still on its way.
        g.keyframe_written(ms(t0, 40));
        assert!(!g.request(ms(t0, 50)));
        assert!(!g.has_pending());
        // A PLI before the keyframe is written is answered by it too.
        assert!(g.request(ms(t0, 1000)));
        assert!(!g.request(ms(t0, 1010)));
        assert!(g.has_pending());
        g.keyframe_written(ms(t0, 1030));
        assert!(!g.has_pending());
        assert!(!g.take_due(ms(t0, 1600)));
        assert_eq!((g.asks, g.deferred), (2, 0));
    }
}
