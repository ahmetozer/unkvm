// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Ahmet OZER

//! A debug bottleneck on the outgoing UDP side (`--throttle-kbps`), so
//! bandwidth adaptation can be tested without a bad network.
//!
//! It behaves like a slow link behind a router with a drop-tail buffer: each
//! datagram takes `len x 8 / kbps` to "serialise", one after the other; a
//! datagram that would wait longer than [`QUEUE_LIMIT`] is dropped; every
//! datagram arrives [`DELAY`] after it has been serialised. The queue lives
//! in the WebRTC thread; the engine sends what is due on each pass.

use std::collections::VecDeque;
use std::net::SocketAddr;
use std::time::{Duration, Instant};

/// Most time a datagram may wait in the bottleneck's buffer.
pub const QUEUE_LIMIT: Duration = Duration::from_millis(300);
/// One-way delay added to every datagram.
pub const DELAY: Duration = Duration::from_millis(20);

pub struct Pending {
    pub at: Instant,
    pub from: SocketAddr,
    pub to: SocketAddr,
    pub data: Vec<u8>,
}

pub struct Throttle {
    kbps: u32,
    q: VecDeque<Pending>,
    busy_until: Option<Instant>,
    pub dropped: u64,
}

impl Throttle {
    pub fn new(kbps: u32) -> Self {
        Self {
            kbps: kbps.max(1),
            q: VecDeque::new(),
            busy_until: None,
            dropped: 0,
        }
    }

    pub fn kbps(&self) -> u32 {
        self.kbps
    }

    /// Queue a datagram. Returns false if the buffer is full and it was dropped.
    pub fn push(&mut self, now: Instant, from: SocketAddr, to: SocketAddr, data: &[u8]) -> bool {
        let start = self.busy_until.map_or(now, |b| b.max(now));
        if start.duration_since(now) > QUEUE_LIMIT {
            self.dropped += 1;
            return false;
        }
        // Bits / (kbit/s) = ms; use microseconds to keep small packets exact.
        let us = data.len() as u64 * 8 * 1000 / u64::from(self.kbps);
        let done = start + Duration::from_micros(us);
        self.busy_until = Some(done);
        self.q.push_back(Pending {
            at: done + DELAY,
            from,
            to,
            data: data.to_vec(),
        });
        true
    }

    /// When the next datagram is due.
    pub fn next_due(&self) -> Option<Instant> {
        self.q.front().map(|p| p.at)
    }

    /// Take the datagrams due at `now`, in order.
    pub fn due(&mut self, now: Instant) -> Vec<Pending> {
        let mut out = Vec::new();
        while self.q.front().is_some_and(|p| p.at <= now) {
            out.extend(self.q.pop_front());
        }
        out
    }

    /// Everything still queued (when the throttle is removed).
    pub fn drain(&mut self) -> Vec<Pending> {
        self.q.drain(..).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rate_delay_and_drop_tail() {
        let a: SocketAddr = "127.0.0.1:1".parse().unwrap();
        let t0 = Instant::now();
        let mut t = Throttle::new(1000); // 1 Mbit/s: 1250 bytes take 10 ms
        let pkt = vec![0u8; 1250];
        assert!(t.push(t0, a, a, &pkt));
        assert!(t.push(t0, a, a, &pkt));
        assert_eq!(t.next_due(), Some(t0 + Duration::from_millis(10) + DELAY));
        assert!(t.due(t0 + Duration::from_millis(29)).is_empty());
        assert_eq!(t.due(t0 + Duration::from_millis(30)).len(), 1);
        assert_eq!(t.due(t0 + Duration::from_millis(40)).len(), 1);
        // Fill 300 ms of buffer at once: the rest is dropped.
        let mut ok = 0;
        for _ in 0..100 {
            ok += u32::from(t.push(t0 + Duration::from_millis(40), a, a, &pkt));
        }
        assert_eq!(
            ok, 31,
            "300 ms of queue at 10 ms per packet, plus the one being sent"
        );
        assert_eq!(t.dropped, 69);
        assert_eq!(t.drain().len(), 31);
    }
}
