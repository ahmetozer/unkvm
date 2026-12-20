// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Ahmet OZER

//! The usable rate: str0m's estimate, minus the decreases it computed while
//! we were sending far less than the link had carried (application-limited).
//!
//! str0m 0.26 (like libwebrtc's GoogCC) lowers its estimate on a delay
//! overuse signal to 0.85 x the *acknowledged* rate. On a still screen unkvm
//! sends almost nothing (unchanged frames are skipped), so the acknowledged
//! rate is mostly str0m's own ~50 kbit/s padding and the estimate falls to
//! about 40 kbit/s, str0m's lower bound, although the link carried several
//! Mbit/s seconds earlier. Such a sample says how little we sent, not what
//! the link can carry. str0m does not tell which samples are like that, and
//! offers no way to keep its decrease from using them, so this is decided
//! here, from what we wrote and whether it had to wait:
//!
//! - An estimate at or above the proven rate (the last estimate measured
//!   under load, or a rise) becomes the proven rate.
//! - A lower estimate is application-limited when, over the last second, we
//!   wrote less than [`APP_LIMITED_FRACTION`] of `min(proven, cap)` and no
//!   frame waited in the send queue (pacer) for [`QUEUED`]
//!   ([`EgressTracker::queued`](super::egress::EgressTracker::queued)). It is
//!   then ignored: the usable rate stays at the proven rate.
//! - Any other lower estimate was measured under load: it is followed at
//!   once and becomes the proven rate. A truly constrained link is followed
//!   as before, because a sender that fills the link, or whose frames queue
//!   behind the pacer, is not application-limited.
//! - The proven rate is held for [`HOLD`] after it was last confirmed, then
//!   halves every [`HALF_LIFE`], toward the current estimate, so a network
//!   that got worse while the screen was still is followed in the end. It
//!   never decays below `keep_kbps` (the floor of the frame-rate rule, over
//!   the encoder margin) that way: application-limited samples alone never
//!   cut the frame rate.
//!
//! Since str0m paces at 1.1 x its own estimate, the engine also resets
//! str0m's estimator to the usable rate when a frame is about to be written
//! that would otherwise wait in the pacer ([`Usable::reset_to`]).

use std::time::{Duration, Instant};

/// Below this share of `min(proven, cap)` sent over the last second, the
/// sender is application-limited.
pub const APP_LIMITED_FRACTION: f64 = 0.5;
/// A proven rate counts in full this long after it was last confirmed.
pub const HOLD: Duration = Duration::from_secs(10);
/// Then it halves this often.
pub const HALF_LIFE: Duration = Duration::from_secs(10);
/// str0m's estimator is reset to the usable rate when a frame would take
/// longer than this to leave at 1.1 x str0m's estimate...
pub const RESET_DRAIN: Duration = Duration::from_millis(50);
/// ...and the usable rate is at least this many times str0m's estimate...
pub const RESET_RATIO: f64 = 2.0;
/// ...and the last reset is at least this long ago.
pub const RESET_INTERVAL: Duration = Duration::from_secs(2);
/// str0m's pacing factor (`pacer/control.rs`).
const PACING_FACTOR: f64 = 1.1;

/// What the sender did recently.
#[derive(Debug, Clone, Copy)]
pub struct Load {
    /// Encoded video written to the session over the last second, kbit/s.
    pub sent_kbps: f64,
    /// A frame waited in str0m's send queue recently, or waits now.
    pub queued: bool,
    /// The user's cap: sending it is not application-limited.
    pub cap_kbps: f64,
}

#[derive(Debug)]
pub struct Usable {
    keep_kbps: f64,
    /// str0m's start value: shown until the first measurement, never proven.
    initial: Option<f64>,
    /// Last estimate measured under load (or a rise), and when it was confirmed.
    proven: Option<(f64, Instant)>,
    last_reset: Option<Instant>,
    /// The last estimate given was application-limited and ignored.
    pub app_limited: bool,
    /// Times str0m's estimator was reset to the usable rate.
    pub resets: u64,
}

impl Usable {
    /// `initial_kbps`: the estimator's start value.
    pub fn new(keep_kbps: f64, initial_kbps: f64) -> Self {
        Self {
            keep_kbps,
            initial: Some(initial_kbps),
            proven: None,
            last_reset: None,
            app_limited: false,
            resets: 0,
        }
    }

    /// The proven rate at `now`, after hold and decay.
    fn proven_at(&self, now: Instant) -> Option<f64> {
        let (p, at) = self.proven?;
        let age = now.saturating_duration_since(at);
        if age <= HOLD {
            return Some(p);
        }
        let halvings = (age - HOLD).as_secs_f64() / HALF_LIFE.as_secs_f64();
        let decayed = p * 0.5f64.powf(halvings);
        Some(decayed.max(p.min(self.keep_kbps)))
    }

    /// The usable rate for str0m's estimate `est`, kbit/s. Called on every
    /// estimate and regularly (the decay moves with time).
    pub fn update(&mut self, est: f64, load: Load, now: Instant) -> f64 {
        if self.proven.is_none() && self.initial == Some(est) {
            return est; // the configured start value, not a measurement
        }
        let proven = match self.proven_at(now) {
            Some(p) if est < p => p,
            _ => {
                self.proven = Some((est, now));
                self.app_limited = false;
                return est;
            }
        };
        let reference = proven.min(load.cap_kbps);
        if !load.queued && load.sent_kbps < APP_LIMITED_FRACTION * reference {
            self.app_limited = true;
            // Keep the decayed value (and its age) as it is.
            return proven;
        }
        self.proven = Some((est, now));
        self.app_limited = false;
        est
    }

    /// Whether str0m's estimator should be reset before writing a frame of
    /// `frame_bytes`: its estimate `est` is an application-limited one well
    /// below `usable`, and the pacer would hold the frame back. Returns the
    /// rate to reset to and counts the reset.
    pub fn reset_to(
        &mut self,
        est: f64,
        usable: f64,
        frame_bytes: usize,
        now: Instant,
    ) -> Option<f64> {
        if !self.app_limited || usable < RESET_RATIO * est || est <= 0.0 {
            return None;
        }
        let drain = frame_bytes as f64 * 8.0 / (est * 1000.0 * PACING_FACTOR);
        if drain < RESET_DRAIN.as_secs_f64() {
            return None;
        }
        if self
            .last_reset
            .is_some_and(|t| now.saturating_duration_since(t) < RESET_INTERVAL)
        {
            return None;
        }
        self.last_reset = Some(now);
        self.resets += 1;
        // The estimator now starts from the usable rate: that is the rate
        // proven last, no longer an application-limited one.
        self.proven = Some((usable, now));
        self.app_limited = false;
        Some(usable)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const S: fn(u64) -> Duration = Duration::from_secs;
    const MS: fn(u64) -> Duration = Duration::from_millis;

    fn idle() -> Load {
        Load {
            sent_kbps: 5.0,
            queued: false,
            cap_kbps: 4000.0,
        }
    }

    fn busy(sent: f64) -> Load {
        Load {
            sent_kbps: sent,
            queued: false,
            cap_kbps: 4000.0,
        }
    }

    #[test]
    fn app_limited_decrease_is_ignored_then_decays_to_the_keep_rate() {
        let t0 = Instant::now();
        let mut u = Usable::new(353.0, 1500.0);
        assert_eq!(u.update(6000.0, busy(3500.0), t0), 6000.0);
        // Still screen: str0m's estimate falls to 0.85 x the padding.
        assert_eq!(u.update(41.0, idle(), t0 + S(1)), 6000.0);
        assert!(u.app_limited);
        assert_eq!(u.update(41.0, idle(), t0 + S(10)), 6000.0, "held");
        let half = u.update(41.0, idle(), t0 + S(20));
        assert!((half - 3000.0).abs() < 1.0, "{half}");
        // Long idle: down to the keep rate, never to 41.
        assert_eq!(u.update(41.0, idle(), t0 + S(300)), 353.0);
    }

    #[test]
    fn the_start_value_is_not_proven() {
        let t0 = Instant::now();
        let mut u = Usable::new(353.0, 1500.0);
        assert_eq!(u.update(1500.0, idle(), t0), 1500.0);
        assert_eq!(u.update(1500.0, idle(), t0 + MS(100)), 1500.0);
        // The first measurement, lower, is followed although nothing was sent yet.
        assert_eq!(u.update(685.0, idle(), t0 + MS(500)), 685.0);
        assert!(!u.app_limited);
    }

    #[test]
    fn confirmed_by_a_rise_while_idle() {
        let t0 = Instant::now();
        let mut u = Usable::new(353.0, 1500.0);
        u.update(2000.0, busy(1800.0), t0);
        u.update(41.0, idle(), t0 + S(1));
        // An ALR probe result: a rise is always taken and restarts the hold.
        assert_eq!(u.update(5000.0, idle(), t0 + S(15)), 5000.0);
        assert!(!u.app_limited);
        assert_eq!(u.update(48.0, idle(), t0 + S(24)), 5000.0);
    }

    #[test]
    fn decrease_under_load_is_followed() {
        let t0 = Instant::now();
        let mut u = Usable::new(353.0, 1500.0);
        u.update(6000.0, busy(3500.0), t0);
        // Filling the link (sent at least half of min(proven, cap)).
        assert_eq!(u.update(2500.0, busy(2100.0), t0 + MS(500)), 2500.0);
        assert!(!u.app_limited);
        // Sending little, but frames queue behind the pacer: not app-limited.
        let queued = Load {
            sent_kbps: 300.0,
            queued: true,
            cap_kbps: 4000.0,
        };
        assert_eq!(u.update(700.0, queued, t0 + S(1)), 700.0);
        // The followed value is the new proven rate.
        assert_eq!(u.update(300.0, idle(), t0 + S(2)), 700.0);
    }

    #[test]
    fn sending_at_a_low_cap_is_not_app_limited() {
        let t0 = Instant::now();
        let mut u = Usable::new(353.0, 1500.0);
        u.update(6000.0, busy(900.0), t0);
        let at_cap = Load {
            sent_kbps: 900.0,
            queued: false,
            cap_kbps: 1000.0,
        };
        assert_eq!(u.update(800.0, at_cap, t0 + S(1)), 800.0);
    }

    #[test]
    fn reset_only_for_a_frame_the_pacer_would_hold_back() {
        let t0 = Instant::now();
        let mut u = Usable::new(353.0, 1500.0);
        u.update(6000.0, busy(3500.0), t0);
        let usable = u.update(41.0, idle(), t0 + S(1));
        // A 200-byte keep-alive frame leaves at once even at 45 kbit/s.
        assert_eq!(u.reset_to(41.0, usable, 200, t0 + S(2)), None);
        // A 20 kB moving frame would wait 3.5 s.
        assert_eq!(u.reset_to(41.0, usable, 20_000, t0 + S(2)), Some(6000.0));
        assert_eq!(u.resets, 1);
        assert!(!u.app_limited);
        // Not again right away.
        u.update(41.0, idle(), t0 + S(3));
        assert_eq!(u.reset_to(41.0, 6000.0, 20_000, t0 + S(3)), None);
        assert!(u.reset_to(41.0, 6000.0, 20_000, t0 + S(5)).is_some());
    }

    #[test]
    fn no_reset_when_the_estimate_was_measured_under_load() {
        let t0 = Instant::now();
        let mut u = Usable::new(353.0, 1500.0);
        u.update(6000.0, busy(3500.0), t0);
        let usable = u.update(500.0, busy(3000.0), t0 + S(1));
        assert_eq!(usable, 500.0);
        assert_eq!(u.reset_to(500.0, usable, 100_000, t0 + S(2)), None);
    }
}
