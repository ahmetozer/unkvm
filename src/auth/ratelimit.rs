// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Ahmet OZER

//! Login rate limit per client address.
//!
//! The address is the TCP peer address only. Headers such as
//! `X-Forwarded-For` are never consulted, since any client can set them. IPv6
//! clients are grouped by /64, because one host usually controls a whole /64.
//! Behind a reverse proxy every client shares the proxy's address and limit.
//!
//! Policy: 5 failures are free; each further failure locks the address out for
//! 30 s, doubling per failure up to 15 min. While locked out every attempt is
//! refused before the password is checked, the right password included. A
//! success clears the record; a record with no failure for 15 min is forgotten.

use std::collections::HashMap;
use std::net::IpAddr;
use std::time::{Duration, Instant};

const FREE_FAILURES: u32 = 5;
const BASE_LOCKOUT: Duration = Duration::from_secs(30);
const MAX_LOCKOUT: Duration = Duration::from_secs(15 * 60);
const FORGET_AFTER: Duration = Duration::from_secs(15 * 60);
const MAX_ENTRIES: usize = 4096;

#[derive(Clone, Copy)]
struct Entry {
    failures: u32,
    last_failure: Instant,
    locked_until: Option<Instant>,
}

#[derive(Default)]
pub struct Limiter {
    map: HashMap<IpAddr, Entry>,
}

/// The address used as the rate-limit key.
pub fn client_key(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V4(_) => ip,
        IpAddr::V6(v6) => match v6.to_ipv4_mapped() {
            Some(v4) => IpAddr::V4(v4),
            None => {
                let s = v6.segments();
                IpAddr::V6(std::net::Ipv6Addr::new(s[0], s[1], s[2], s[3], 0, 0, 0, 0))
            }
        },
    }
}

impl Limiter {
    /// `Err(retry_after)` if the address is locked out now.
    pub fn check(&mut self, ip: IpAddr, now: Instant) -> Result<(), Duration> {
        match self.map.get(&client_key(ip)).and_then(|e| e.locked_until) {
            Some(t) if t > now => Err(t - now),
            _ => Ok(()),
        }
    }

    /// Record a failure; returns the lockout it started, if any.
    pub fn failure(&mut self, ip: IpAddr, now: Instant) -> Option<Duration> {
        if self.map.len() >= MAX_ENTRIES {
            self.prune(now);
        }
        let e = self.map.entry(client_key(ip)).or_insert(Entry {
            failures: 0,
            last_failure: now,
            locked_until: None,
        });
        if now.duration_since(e.last_failure) >= FORGET_AFTER {
            e.failures = 0;
        }
        e.failures += 1;
        e.last_failure = now;
        if e.failures > FREE_FAILURES {
            let n = (e.failures - FREE_FAILURES - 1).min(10);
            let lock = (BASE_LOCKOUT * 2u32.pow(n)).min(MAX_LOCKOUT);
            e.locked_until = Some(now + lock);
            Some(lock)
        } else {
            None
        }
    }

    pub fn success(&mut self, ip: IpAddr) {
        self.map.remove(&client_key(ip));
    }

    fn prune(&mut self, now: Instant) {
        self.map.retain(|_, e| {
            e.locked_until.is_some_and(|t| t > now)
                || now.duration_since(e.last_failure) < FORGET_AFTER
        });
        // Still full (a flood from many addresses): drop the oldest half
        // rather than grow without bound.
        if self.map.len() >= MAX_ENTRIES {
            let mut v: Vec<_> = self.map.iter().map(|(k, e)| (e.last_failure, *k)).collect();
            v.sort();
            for (_, k) in v.into_iter().take(MAX_ENTRIES / 2) {
                self.map.remove(&k);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn locks_after_free_failures_and_backs_off() {
        let mut l = Limiter::default();
        let ip: IpAddr = "192.0.2.1".parse().unwrap();
        let t = Instant::now();
        for _ in 0..FREE_FAILURES {
            assert!(l.check(ip, t).is_ok());
            assert_eq!(l.failure(ip, t), None);
        }
        assert_eq!(l.failure(ip, t), Some(BASE_LOCKOUT));
        assert!(l.check(ip, t).is_err());
        assert!(l.check(ip, t + BASE_LOCKOUT).is_ok());
        assert_eq!(l.failure(ip, t + BASE_LOCKOUT), Some(BASE_LOCKOUT * 2));
        // Another address is unaffected.
        assert!(l.check("192.0.2.2".parse().unwrap(), t).is_ok());
        l.success(ip);
        assert!(l.check(ip, t).is_ok());
    }

    #[test]
    fn ipv6_grouped_by_64() {
        let mut l = Limiter::default();
        let t = Instant::now();
        for i in 0..=FREE_FAILURES {
            let ip: IpAddr = format!("2001:db8::{i:x}").parse().unwrap();
            l.failure(ip, t);
        }
        assert!(l.check("2001:db8::ffff".parse().unwrap(), t).is_err());
        assert!(l.check("2001:db8:0:1::1".parse().unwrap(), t).is_ok());
        assert_eq!(
            client_key("::ffff:192.0.2.1".parse().unwrap()),
            "192.0.2.1".parse::<IpAddr>().unwrap()
        );
    }
}
