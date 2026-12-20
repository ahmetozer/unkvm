// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Ahmet OZER

//! How long written frames wait inside str0m before their packets leave.
//!
//! str0m 0.26 does not expose its pacer queue. What we can see is every
//! datagram it hands us to send, and SRTP leaves the RTP header in clear: the
//! payload type and the RTP timestamp tell which written frame a packet
//! belongs to. Comparing the time a frame was written with the time each of
//! its packets is handed out gives the wait. Without bandwidth estimation
//! str0m does not pace (its null pacer), so the wait is close to zero; once
//! pacing is on this is what detects a viewer whose send side cannot
//! keep up.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

/// A session whose packets wait longer than this skips frames until the next keyframe.
pub const MAX_WAIT: Duration = Duration::from_millis(200);
const MAX_TRACKED: usize = 128;
/// A frame that waits this long in the send queue means the pacer, not the
/// application, limits what is sent ([`EgressTracker::queued`]).
pub const QUEUED: Duration = Duration::from_millis(80);
/// How long such a wait counts.
const QUEUED_MEMORY: Duration = Duration::from_secs(1);

/// RTP payload type and timestamp of an (S)RTP packet, `None` for anything
/// else (STUN, DTLS, RTCP).
pub fn rtp_pt_ts(pkt: &[u8]) -> Option<(u8, u32)> {
    if pkt.len() < 12 || pkt[0] >> 6 != 2 {
        return None;
    }
    // RFC 5761: second byte 192..=223 is RTCP.
    if (192..=223).contains(&pkt[1]) {
        return None;
    }
    let ts = u32::from_be_bytes([pkt[4], pkt[5], pkt[6], pkt[7]]);
    Some((pkt[1] & 0x7f, ts))
}

/// An RTP packet with the padding bit set: BWE padding or a probe (str0m
/// sends padding-only packets this way). Media packets never carry padding.
pub fn is_rtp_padding(pkt: &[u8]) -> bool {
    rtp_pt_ts(pkt).is_some() && pkt[0] & 0x20 != 0
}

#[derive(Debug, Default)]
struct Written {
    ts: u32,
    at: Option<Instant>,
    seen: bool,
}

#[derive(Debug, Default)]
pub struct EgressTracker {
    frames: VecDeque<Written>,
    worst: Duration,
    /// Longest wait since the last [`take_interval`](Self::take_interval).
    interval_worst: Duration,
    /// When a frame last left after waiting at least [`QUEUED`].
    last_queued: Option<Instant>,
}

impl EgressTracker {
    /// A frame with RTP timestamp `ts` was written at `now`.
    pub fn on_write(&mut self, ts: u32, now: Instant) {
        if self.frames.len() == MAX_TRACKED {
            self.frames.pop_front();
        }
        self.frames.push_back(Written {
            ts,
            at: Some(now),
            seen: false,
        });
    }

    /// A datagram is being sent. `pt` is the media payload type of this session.
    pub fn on_transmit(&mut self, pkt: &[u8], pt: u8, now: Instant) {
        let Some((p, ts)) = rtp_pt_ts(pkt) else {
            return;
        };
        if p != pt {
            return; // RTX, padding or another stream
        }
        let Some(i) = self.frames.iter().position(|w| w.ts == ts) else {
            return; // a resend of something we no longer track
        };
        // Packets go out in order: every earlier frame is done.
        self.frames.drain(..i);
        let w = &mut self.frames[0];
        w.seen = true;
        if let Some(at) = w.at {
            let waited = now.saturating_duration_since(at);
            self.worst = self.worst.max(waited);
            self.interval_worst = self.interval_worst.max(waited);
            if waited >= QUEUED {
                self.last_queued = Some(now);
            }
        }
    }

    /// A frame waits in the send queue for [`QUEUED`] or longer, or one left
    /// after such a wait within the last second.
    pub fn queued(&self, now: Instant) -> bool {
        self.unsent_wait(now) >= QUEUED
            || self
                .last_queued
                .is_some_and(|t| now.saturating_duration_since(t) <= QUEUED_MEMORY)
    }

    /// Longest wait since the previous call (frames still unsent count with
    /// their wait so far), for the periodic statistics. Independent of
    /// [`reset`](Self::reset).
    pub fn take_interval(&mut self, now: Instant) -> Duration {
        let unsent = self.unsent_wait(now);
        std::mem::take(&mut self.interval_worst).max(unsent)
    }

    fn unsent_wait(&self, now: Instant) -> Duration {
        self.frames
            .iter()
            .find(|w| !w.seen)
            .and_then(|w| w.at)
            .map(|at| now.saturating_duration_since(at))
            .unwrap_or_default()
    }

    /// Longest wait seen since the last [`reset`](Self::reset), counting
    /// frames that have not had a single packet sent yet.
    pub fn wait(&self, now: Instant) -> Duration {
        self.worst.max(self.unsent_wait(now))
    }

    pub fn reset(&mut self, now: Instant) {
        // What was waiting still counts for the interval statistics.
        let unsent = self.unsent_wait(now);
        self.interval_worst = self.interval_worst.max(unsent);
        self.frames.clear();
        self.worst = Duration::ZERO;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rtp(pt: u8, marker: bool, ts: u32) -> Vec<u8> {
        let mut p = vec![0x80, pt | if marker { 0x80 } else { 0 }, 0, 1];
        p.extend(ts.to_be_bytes());
        p.extend([0, 0, 0, 7, 0xde, 0xad]);
        p
    }

    #[test]
    fn parses_rtp_and_skips_others() {
        assert_eq!(rtp_pt_ts(&rtp(102, true, 9000)), Some((102, 9000)));
        assert_eq!(rtp_pt_ts(&rtp(102, false, 1)), Some((102, 1)));
        let mut rtcp = rtp(0, false, 0);
        rtcp[1] = 200; // SR
        assert_eq!(rtp_pt_ts(&rtcp), None);
        assert_eq!(
            rtp_pt_ts(&[0, 1, 0, 0, 0x21, 0x12, 0xa4, 0x42, 0, 0, 0, 0]),
            None
        ); // STUN
        assert_eq!(rtp_pt_ts(&[22, 254, 253]), None); // DTLS
        let mut pad = rtp(102, false, 1);
        assert!(!is_rtp_padding(&pad));
        pad[0] |= 0x20;
        assert!(is_rtp_padding(&pad));
        assert!(!is_rtp_padding(&rtcp));
    }

    #[test]
    fn measures_wait_per_frame() {
        let t0 = Instant::now();
        let ms = Duration::from_millis;
        let mut e = EgressTracker::default();
        e.on_write(100, t0);
        e.on_transmit(&rtp(96, false, 100), 96, t0 + ms(1));
        e.on_transmit(&rtp(96, true, 100), 96, t0 + ms(2));
        assert_eq!(
            e.wait(t0 + ms(500)),
            ms(2),
            "a fully sent frame does not age"
        );
        // A frame with packets queued for long.
        e.on_write(200, t0 + ms(33));
        e.on_transmit(&rtp(97, false, 200), 96, t0 + ms(40)); // RTX: ignored
        assert_eq!(e.wait(t0 + ms(133)), ms(100), "unsent frame ages");
        e.on_transmit(&rtp(96, true, 200), 96, t0 + ms(300));
        assert!(e.wait(t0 + ms(300)) > MAX_WAIT);
        e.reset(t0 + ms(300));
        assert_eq!(e.wait(t0 + ms(400)), Duration::ZERO);
    }

    #[test]
    fn queued_while_a_frame_waits_and_for_a_second_after() {
        let t0 = Instant::now();
        let ms = Duration::from_millis;
        let mut e = EgressTracker::default();
        e.on_write(100, t0);
        e.on_transmit(&rtp(96, true, 100), 96, t0 + ms(10));
        assert!(!e.queued(t0 + ms(20)));
        e.on_write(200, t0 + ms(33));
        assert!(!e.queued(t0 + ms(100)));
        assert!(e.queued(t0 + ms(113)), "unsent for 80 ms");
        e.on_transmit(&rtp(96, true, 200), 96, t0 + ms(150));
        assert!(e.queued(t0 + ms(1100)));
        assert!(!e.queued(t0 + ms(1200)));
    }

    #[test]
    fn interval_maximum_survives_reset_and_restarts_when_taken() {
        let t0 = Instant::now();
        let ms = Duration::from_millis;
        let mut e = EgressTracker::default();
        e.on_write(100, t0);
        e.on_transmit(&rtp(96, true, 100), 96, t0 + ms(30));
        e.on_write(200, t0 + ms(33));
        // Frame 200 never leaves; the stall rule resets the tracker at 250 ms.
        e.reset(t0 + ms(250));
        assert_eq!(e.wait(t0 + ms(260)), Duration::ZERO);
        assert_eq!(e.take_interval(t0 + ms(1000)), ms(217));
        assert_eq!(e.take_interval(t0 + ms(2000)), Duration::ZERO);
        // An unsent frame counts with its wait so far.
        e.on_write(300, t0 + ms(2000));
        assert_eq!(e.take_interval(t0 + ms(2050)), ms(50));
    }
}
