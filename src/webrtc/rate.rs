// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Ahmet OZER

//! Encoder rate control: the user's cap and the network estimate.
//!
//! One encoder serves every viewer, so with "Auto" on the encoder runs at
//! `min(cap, lowest viewer estimate x MARGIN)`. Bitrate changes are
//! rate-limited and need a minimum size (some encoders restart on a change,
//! and rate control needs time to settle):
//!
//! - a change smaller than [`MIN_CHANGE`] of the current rate is ignored,
//!   except to reach the cap exactly;
//! - a decrease waits at least [`DOWN_INTERVAL`] after the previous change,
//!   an increase at least [`UP_INTERVAL`] (down fast, up slowly);
//! - below the floor (`floor_kbps`, default 300) the frame rate drops with
//!   the bitrate, so each frame keeps the bits it would get at the floor.
//!
//! User changes (cap, fps limit, Auto) apply at once.
//!
//! Encoders do not always meet their target (on a picture that changes
//! completely every frame, by 10 to 30 %). While the
//! estimate limits the rate, the measured output is compared with the
//! setting once a second; the setting is divided by that ratio (smoothed,
//! 1 to [`MAX_OVERSHOOT`]) so the output, not only the setting, fits.

use std::time::{Duration, Instant};

/// Share of the estimate given to the encoder (room for RTP/SRTP overhead,
/// retransmissions and keyframe bursts).
pub const MARGIN: f64 = 0.85;
/// Relative change below which the encoder is left alone.
pub const MIN_CHANGE: f64 = 0.10;
pub const DOWN_INTERVAL: Duration = Duration::from_millis(500);
pub const UP_INTERVAL: Duration = Duration::from_secs(2);
/// Lowest frame rate the floor rule goes down to.
pub const MIN_FPS: u32 = 2;
/// Largest encoder overshoot corrected for.
pub const MAX_OVERSHOOT: f64 = 2.0;
/// Output is judged only this long after a change (the 1 s window must not
/// hold output from the previous setting).
const SETTLE: Duration = Duration::from_millis(1500);

/// What the user chose.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
pub struct Limits {
    pub cap_kbps: u32,
    /// 0 = no limit.
    pub fps_limit: u32,
    pub auto: bool,
}

/// What the encoder is set to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Decision {
    pub bitrate_kbps: u32,
    /// 0 = no limit.
    pub fps_limit: u32,
}

/// Why the encoder runs at its current rate.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Reason {
    /// At the user's cap (Auto off, or the network allows more).
    Cap,
    /// Auto is on but no viewer has an estimate yet.
    NoEstimate,
    /// Limited by the network estimate.
    Estimate,
    /// Below the floor: bitrate and frame rate both reduced.
    Floor,
}

#[derive(Debug)]
pub struct RateController {
    pub limits: Limits,
    floor_kbps: u32,
    nominal_fps: u32,
    applied: Option<Decision>,
    last_change: Option<Instant>,
    pub reason: Reason,
    /// Changes made because of the estimate (not by the user).
    pub auto_changes: u64,
    /// Smoothed encoder output / setting while limited by the estimate.
    pub overshoot: f64,
}

impl RateController {
    pub fn new(limits: Limits, floor_kbps: u32, nominal_fps: u32) -> Self {
        Self {
            limits,
            floor_kbps,
            nominal_fps: nominal_fps.max(1),
            applied: None,
            last_change: None,
            reason: Reason::Cap,
            auto_changes: 0,
            overshoot: 1.0,
        }
    }

    /// The encoder made `measured_kbps` over the last second.
    pub fn observe_output(&mut self, measured_kbps: f64, now: Instant) {
        let Some(cur) = self.applied else {
            return;
        };
        if !matches!(self.reason, Reason::Estimate | Reason::Floor)
            || self
                .last_change
                .is_some_and(|t| now.duration_since(t) < SETTLE)
            || measured_kbps <= 0.0
        {
            return;
        }
        // The encoder's own overshoot: output over what it was set to.
        let ratio = measured_kbps / f64::from(cur.bitrate_kbps.max(1));
        self.overshoot = (0.7 * self.overshoot + 0.3 * ratio).clamp(1.0, MAX_OVERSHOOT);
    }

    pub fn applied(&self) -> Option<Decision> {
        self.applied
    }

    pub fn floor_kbps(&self) -> u32 {
        self.floor_kbps
    }

    /// The setting for the lowest estimate `estimate_kbps`.
    pub fn target(&self, estimate_kbps: Option<f64>) -> (Decision, Reason) {
        let l = self.limits;
        let user = Decision {
            bitrate_kbps: l.cap_kbps,
            fps_limit: l.fps_limit,
        };
        if !l.auto {
            return (user, Reason::Cap);
        }
        let Some(est) = estimate_kbps else {
            return (user, Reason::NoEstimate);
        };
        let allowed = (est * MARGIN / self.overshoot).max(1.0);
        if allowed >= f64::from(l.cap_kbps) {
            return (user, Reason::Cap);
        }
        let allowed = allowed as u32;
        // A cap the user set below the floor is the user's choice.
        let floor = self.floor_kbps.min(l.cap_kbps);
        if allowed >= floor {
            let d = Decision {
                bitrate_kbps: allowed,
                fps_limit: l.fps_limit,
            };
            return (d, Reason::Estimate);
        }
        let base = if l.fps_limit > 0 {
            l.fps_limit
        } else {
            self.nominal_fps
        };
        let fps = (f64::from(base) * f64::from(allowed) / f64::from(floor.max(1))).round() as u32;
        let d = Decision {
            bitrate_kbps: allowed,
            fps_limit: fps.clamp(MIN_FPS.min(base), base),
        };
        (d, Reason::Floor)
    }

    /// The user changed something: apply at once.
    pub fn set_limits(
        &mut self,
        limits: Limits,
        estimate_kbps: Option<f64>,
        now: Instant,
    ) -> Decision {
        self.limits = limits;
        let (d, r) = self.target(estimate_kbps);
        self.reason = r;
        self.applied = Some(d);
        self.last_change = Some(now);
        d
    }

    /// Called whenever the lowest estimate may have changed (and regularly).
    /// Returns the new setting when the encoder should change.
    pub fn update(&mut self, estimate_kbps: Option<f64>, now: Instant) -> Option<Decision> {
        let (t, r) = self.target(estimate_kbps);
        let Some(cur) = self.applied else {
            self.reason = r;
            self.applied = Some(t);
            self.last_change = Some(now);
            return Some(t);
        };
        if t == cur {
            self.reason = r;
            return None;
        }
        let up = t.bitrate_kbps > cur.bitrate_kbps
            || (t.bitrate_kbps == cur.bitrate_kbps
                && fps_value(t.fps_limit) > fps_value(cur.fps_limit));
        let wait = if up { UP_INTERVAL } else { DOWN_INTERVAL };
        if self
            .last_change
            .is_some_and(|t0| now.duration_since(t0) < wait)
        {
            return None;
        }
        let rel = (f64::from(t.bitrate_kbps) - f64::from(cur.bitrate_kbps)).abs()
            / f64::from(cur.bitrate_kbps.max(1));
        let to_cap = t.bitrate_kbps == self.limits.cap_kbps;
        if rel <= MIN_CHANGE && !to_cap {
            return None;
        }
        self.reason = r;
        self.applied = Some(t);
        self.last_change = Some(now);
        self.auto_changes += 1;
        Some(t)
    }
}

/// An fps limit as a comparable number (0 = no limit = highest).
fn fps_value(f: u32) -> u32 {
    if f == 0 {
        u32::MAX
    } else {
        f
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ctl(auto: bool) -> RateController {
        RateController::new(
            Limits {
                cap_kbps: 8000,
                fps_limit: 0,
                auto,
            },
            300,
            30,
        )
    }

    #[test]
    fn auto_off_stays_at_cap() {
        let mut c = ctl(false);
        let t0 = Instant::now();
        assert_eq!(c.update(Some(500.0), t0).unwrap().bitrate_kbps, 8000);
        for i in 1..20 {
            assert_eq!(c.update(Some(100.0), t0 + Duration::from_secs(i)), None);
        }
        assert_eq!(c.reason, Reason::Cap);
    }

    #[test]
    fn follows_lowest_estimate_with_margin_and_cap() {
        let c = ctl(true);
        assert_eq!(c.target(Some(1000.0)).0.bitrate_kbps, 850);
        assert_eq!(c.target(Some(20000.0)).0.bitrate_kbps, 8000);
        assert_eq!(
            c.target(None),
            (
                Decision {
                    bitrate_kbps: 8000,
                    fps_limit: 0
                },
                Reason::NoEstimate
            )
        );
    }

    #[test]
    fn hysteresis_and_intervals() {
        let mut c = ctl(true);
        let t0 = Instant::now();
        let ms = Duration::from_millis;
        assert_eq!(c.update(Some(2000.0), t0).unwrap().bitrate_kbps, 1700);
        // Down again too soon: wait for the interval.
        assert_eq!(c.update(Some(1000.0), t0 + ms(100)), None);
        assert_eq!(
            c.update(Some(1000.0), t0 + ms(500)).unwrap().bitrate_kbps,
            850
        );
        // A change under 10 % is ignored.
        assert_eq!(c.update(Some(950.0), t0 + ms(1500)), None);
        // Up waits 2 s after the last change.
        assert_eq!(c.update(Some(3000.0), t0 + ms(2000)), None);
        assert_eq!(
            c.update(Some(3000.0), t0 + ms(2500)).unwrap().bitrate_kbps,
            2550
        );
        // Reaching the cap exactly is allowed even within 10 %.
        assert_eq!(
            c.update(Some(9000.0), t0 + ms(5000)).unwrap().bitrate_kbps,
            7650
        );
        assert_eq!(
            c.update(Some(9500.0), t0 + ms(8000)).unwrap().bitrate_kbps,
            8000
        );
        assert_eq!(c.reason, Reason::Cap);
    }

    #[test]
    fn below_floor_fps_drops_with_bitrate() {
        let mut c = ctl(true);
        let (d, r) = c.target(Some(200.0)); // 170 kbps allowed, floor 300
        assert_eq!(r, Reason::Floor);
        assert_eq!(d.bitrate_kbps, 170);
        assert_eq!(d.fps_limit, 17); // 30 * 170 / 300
        c.limits.fps_limit = 15;
        assert_eq!(c.target(Some(200.0)).0.fps_limit, 9); // 15 * 170 / 300 = 8.5
        assert_eq!(c.target(Some(10.0)).0.fps_limit, MIN_FPS);
        // A user cap under the floor: the cap is the floor. No fps reduction
        // for being at the cap, only below it.
        c.limits = Limits {
            cap_kbps: 200,
            fps_limit: 0,
            auto: true,
        };
        assert_eq!(
            c.target(Some(5000.0)),
            (
                Decision {
                    bitrate_kbps: 200,
                    fps_limit: 0
                },
                Reason::Cap
            )
        );
        assert_eq!(
            c.target(Some(220.0)),
            (
                Decision {
                    bitrate_kbps: 187,
                    fps_limit: 28
                },
                Reason::Floor
            )
        );
    }

    #[test]
    fn corrects_encoder_overshoot() {
        let mut c = ctl(true);
        let t0 = Instant::now();
        let s = Duration::from_secs;
        assert_eq!(c.update(Some(1000.0), t0).unwrap().bitrate_kbps, 850);
        // Too soon after the change: ignored.
        c.observe_output(1300.0, t0 + Duration::from_millis(500));
        assert_eq!(c.overshoot, 1.0);
        // An encoder that makes 1.3 x its setting, every second.
        let mut set = 850.0;
        for i in 2..30 {
            c.observe_output(set * 1.3, t0 + s(i * 3));
            if let Some(d) = c.update(Some(1000.0), t0 + s(i * 3) + Duration::from_millis(1)) {
                set = f64::from(d.bitrate_kbps);
            }
        }
        println!("overshoot {:.2}, setting {set}", c.overshoot);
        assert!((1.2..=1.35).contains(&c.overshoot), "{}", c.overshoot);
        assert!(
            set * 1.3 < 900.0,
            "output {} still over the allowed 850",
            set * 1.3
        );
        // Under the cap it plays no part.
        assert_eq!(c.target(Some(20000.0)).1, Reason::Cap);
    }

    #[test]
    fn user_change_is_immediate() {
        let mut c = ctl(true);
        let t0 = Instant::now();
        c.update(Some(2000.0), t0);
        let d = c.set_limits(
            Limits {
                cap_kbps: 1000,
                fps_limit: 15,
                auto: true,
            },
            Some(2000.0),
            t0 + Duration::from_millis(10),
        );
        assert_eq!(
            d,
            Decision {
                bitrate_kbps: 1000,
                fps_limit: 15
            }
        );
        assert_eq!(c.reason, Reason::Cap);
    }
}
