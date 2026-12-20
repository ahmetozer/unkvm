// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Ahmet OZER

//! Byte budget for one MJPEG viewer: the bandwidth cap (`max_kbps`).
//!
//! A token bucket that is allowed to go into debt, because one JPEG
//! (100-300 KB) is often larger than a whole second of a low cap:
//!
//! - Tokens (bytes) are added at the cap's rate, `kbps * 125` bytes a
//!   second, and the bucket holds at most [`BURST`] of that (half a second).
//! - A picture may go out when the balance is not negative. Its whole size
//!   (header and JPEG) is subtracted, and the balance may become negative.
//! - So the next picture waits until the debt is repaid: the long-run rate
//!   is the cap, whatever the picture sizes are, and in any window of `t`
//!   seconds at most `cap * (t + BURST)` plus one picture goes out.
//! - The debt is limited to [`MIN_REFRESH`] seconds of budget. So after any
//!   picture the wait for the next one is at most `MIN_REFRESH`: a cap far
//!   below one picture per second still gives a picture every 4 s (and the
//!   rate is then `size / 4 s`, above the cap; that is the price of never
//!   starving the screen).
//!
//! Nothing is queued: when the budget allows, the caller sends the newest
//! picture; the ones in between are dropped (counted as "dropped by cap").
//! The clock is passed in, so tests run on a fake one.

use std::time::{Duration, Instant};

/// The bucket holds this much time of budget (a burst after a quiet spell).
pub const BURST: Duration = Duration::from_millis(500);
/// After a picture, the next one is never held back longer than this.
pub const MIN_REFRESH: Duration = Duration::from_secs(4);
/// Lowest cap accepted, kbit/s. Lower values are raised to it.
pub const MIN_KBPS: u32 = 50;
/// Highest cap accepted, kbit/s. Higher values are taken as this.
pub const MAX_KBPS: u32 = 1_000_000;

/// Normalise a requested cap: 0 stays "unlimited", others are clamped.
pub fn clamp_kbps(k: u32) -> u32 {
    if k == 0 {
        0
    } else {
        k.clamp(MIN_KBPS, MAX_KBPS)
    }
}

#[derive(Debug)]
pub struct Budget {
    /// Bytes per second.
    rate: f64,
    tokens: f64,
    at: Instant,
}

impl Budget {
    /// A budget for `kbps` (see [`clamp_kbps`]; not 0), full.
    pub fn new(kbps: u32, now: Instant) -> Self {
        let rate = f64::from(clamp_kbps(kbps).max(1)) * 125.0;
        Self {
            rate,
            tokens: rate * BURST.as_secs_f64(),
            at: now,
        }
    }

    pub fn kbps(&self) -> u32 {
        (self.rate / 125.0).round() as u32
    }

    fn max_tokens(&self) -> f64 {
        self.rate * BURST.as_secs_f64()
    }

    fn min_tokens(&self) -> f64 {
        -self.rate * MIN_REFRESH.as_secs_f64()
    }

    fn refill(&mut self, now: Instant) {
        let dt = now.saturating_duration_since(self.at).as_secs_f64();
        self.at = self.at.max(now);
        self.tokens = (self.tokens + dt * self.rate).min(self.max_tokens());
    }

    /// Change the cap, keeping the balance as far as the new limits allow.
    pub fn set_kbps(&mut self, kbps: u32, now: Instant) {
        self.refill(now);
        self.rate = f64::from(clamp_kbps(kbps).max(1)) * 125.0;
        self.tokens = self.tokens.clamp(self.min_tokens(), self.max_tokens());
    }

    /// When the next picture may go out: `now` or later.
    pub fn ready_at(&mut self, now: Instant) -> Instant {
        self.refill(now);
        if self.tokens >= 0.0 {
            now
        } else {
            // Rounded up to whole microseconds so it is ready at that time.
            now + Duration::from_micros((-self.tokens / self.rate * 1e6).ceil() as u64)
        }
    }

    /// A picture of `bytes` goes out now.
    pub fn spend(&mut self, bytes: usize, now: Instant) {
        self.refill(now);
        self.tokens = (self.tokens - bytes as f64).max(self.min_tokens());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const S: Duration = Duration::from_secs(1);

    /// Drive the budget like the socket loop does: a new picture of `size`
    /// every `every`, the newest one sent as soon as the budget allows.
    /// Returns (time offset ms, bytes) of each send over `secs` seconds.
    fn run(kbps: u32, size: usize, every: Duration, secs: u64) -> Vec<(u64, usize)> {
        let t0 = Instant::now();
        let mut b = Budget::new(kbps, t0);
        let mut sent = Vec::new();
        let mut now = t0;
        let end = t0 + Duration::from_secs(secs);
        while now < end {
            let ready = b.ready_at(now);
            if ready <= now {
                b.spend(size, now);
                sent.push(((now - t0).as_millis() as u64, size));
                // The next picture the camera makes after this one.
                now += every;
            } else {
                // Wait until ready; the newest picture is then sent (no queue).
                now = ready;
            }
        }
        sent
    }

    fn bytes_in(sent: &[(u64, usize)], from_ms: u64, len_ms: u64) -> usize {
        sent.iter()
            .filter(|(t, _)| *t >= from_ms && *t < from_ms + len_ms)
            .map(|x| x.1)
            .sum()
    }

    #[test]
    fn cap_is_respected_over_every_window() {
        // 2000 kbit/s = 250 000 B/s, 190 KB pictures offered at 30 fps.
        let sent = run(2000, 190_000, Duration::from_millis(33), 60);
        let rate = 250_000.0;
        let total: usize = sent.iter().map(|x| x.1).sum();
        // Long run: the cap, plus the opening burst and one picture.
        assert!(
            (total as f64) <= rate * 60.0 + rate * 0.5 + 190_000.0,
            "{total}"
        );
        assert!(
            (total as f64) >= rate * 60.0 * 0.9,
            "uses the budget, {total}"
        );
        // Any 5 s window: cap * (5 + burst) + one picture.
        for from in (0..55_000).step_by(250) {
            let b = bytes_in(&sent, from, 5000);
            assert!(
                (b as f64) <= rate * (5.0 + 0.5) + 190_000.0,
                "window at {from} ms: {b}"
            );
        }
    }

    #[test]
    fn small_pictures_pass_unthrottled_under_the_cap() {
        // 20 KB at 15 fps = 2400 kbit/s, under a 5000 kbit/s cap: all sent.
        let sent = run(5000, 20_000, Duration::from_millis(66), 10);
        assert!(sent.len() >= 150, "{}", sent.len());
        let gaps: Vec<u64> = sent.windows(2).map(|w| w[1].0 - w[0].0).collect();
        assert!(gaps.iter().all(|g| *g <= 67), "{gaps:?}");
    }

    #[test]
    fn a_cap_below_one_picture_a_second_still_refreshes_every_min_refresh() {
        // 100 kbit/s = 12.5 KB/s against 190 KB pictures: a picture needs
        // 15 s of budget, but one goes out at least every MIN_REFRESH.
        let sent = run(100, 190_000, Duration::from_millis(33), 60);
        let gaps: Vec<u64> = sent.windows(2).map(|w| w[1].0 - w[0].0).collect();
        assert!(!gaps.is_empty());
        let max = *gaps.iter().max().unwrap();
        assert!(max <= MIN_REFRESH.as_millis() as u64 + 1, "{gaps:?}");
        assert!(sent.len() >= 14, "{}", sent.len());
    }

    #[test]
    fn the_wait_after_a_picture_never_exceeds_min_refresh() {
        let t0 = Instant::now();
        let mut b = Budget::new(MIN_KBPS, t0);
        b.spend(4_000_000, t0);
        let ready = b.ready_at(t0);
        assert!(ready - t0 <= MIN_REFRESH + Duration::from_millis(1));
        assert!(ready - t0 >= MIN_REFRESH - Duration::from_millis(1));
    }

    #[test]
    fn idle_time_refills_only_up_to_the_burst() {
        let t0 = Instant::now();
        let mut b = Budget::new(1000, t0); // 125 000 B/s, bucket 62 500
        let later = t0 + 60 * S;
        assert_eq!(b.ready_at(later), later);
        b.spend(62_500, later);
        assert_eq!(b.ready_at(later), later, "exactly the bucket: balance 0");
        b.spend(125_000, later);
        // Debt 125 000 B at 125 000 B/s: one second.
        let r = b.ready_at(later);
        assert!(
            r - later >= Duration::from_millis(999) && r - later <= Duration::from_millis(1001)
        );
    }

    #[test]
    fn a_live_change_applies_to_the_next_picture() {
        let t0 = Instant::now();
        let mut b = Budget::new(1000, t0);
        b.spend(125_000, t0); // balance -62 500
        let wait_before = b.ready_at(t0) - t0;
        assert!(wait_before > Duration::from_millis(499));
        b.set_kbps(4000, t0); // 500 000 B/s
        let wait_after = b.ready_at(t0) - t0;
        assert!(wait_after < wait_before / 3, "{wait_after:?}");
        assert_eq!(b.kbps(), 4000);
        // Lowering clamps the debt limit and the bucket to the new rate.
        b.set_kbps(MIN_KBPS, t0);
        assert!(b.ready_at(t0) - t0 <= MIN_REFRESH + Duration::from_millis(1));
        assert_eq!(b.kbps(), MIN_KBPS);
    }

    #[test]
    fn caps_are_clamped() {
        assert_eq!(clamp_kbps(0), 0);
        assert_eq!(clamp_kbps(1), MIN_KBPS);
        assert_eq!(clamp_kbps(3000), 3000);
        assert_eq!(clamp_kbps(u32::MAX), MAX_KBPS);
    }
}
