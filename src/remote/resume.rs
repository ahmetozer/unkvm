// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Ahmet OZER

//! Resume tokens: log a new tunnel (or a direct HTTPS client) in again without
//! the password (docs/remote.md, "Resuming a login").
//!
//! Stateless, so they survive a restart on a read-only root:
//!
//! ```text
//! "ukr1." + B64(version 1 | id 16 bytes | issued ms u64 BE | expires ms u64 BE | HMAC-SHA256 32 bytes)
//! ```
//!
//! The HMAC key is HKDF-SHA256 of the identity's `resume_root` (itself from the
//! TLS private key) and the stored password record, so a new password or a
//! new TLS key invalidates every token. Revocation without disk: an in-memory
//! "not before" time and a set of blocked ids, both lost at restart.

use super::dial::Clock;
use super::identity::{b64, b64_decode};
use crate::auth::Auth;
use aws_lc_rs::{hkdf, hmac, rand::SecureRandom};
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;

pub const PREFIX: &str = "ukr1.";
const VERSION: u8 = 1;
const BODY_LEN: usize = 1 + 16 + 8 + 8;
const TAG_LEN: usize = 32;
const SALT: &[u8] = b"unkvm remote resume v1";
const INFO_KEY: &[u8] = b"unkvm remote resume token key";
/// Prefix of the HMAC input, so a tag is never valid for anything else.
const LABEL: &[u8] = b"unkvm resume token v1\0";
/// A token issued this far in the future (clock stepped back) is refused.
const FUTURE_SKEW_MS: u64 = 5 * 60 * 1000;
/// Blocked ids kept for this run; when full, revocation widens to all tokens.
const MAX_BLOCKED: usize = 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Token {
    pub id: [u8; 16],
    pub issued_ms: u64,
    pub expires_ms: u64,
}

impl Token {
    pub fn id_hex(&self) -> String {
        self.id.iter().map(|b| format!("{b:02x}")).collect()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refusal {
    /// `resume_days = 0`, or dial-in is off.
    Disabled,
    /// Not a token of this device, tampered, or signed before the password or
    /// TLS key changed.
    Invalid,
    Expired,
    Revoked,
    /// The clock is not synchronised: expiry cannot be judged.
    ClockUnsynchronized,
    /// No password set (setup pending).
    NoPassword,
}

impl Refusal {
    pub fn code(self) -> &'static str {
        match self {
            Refusal::Disabled => "resume_disabled",
            Refusal::Invalid => "invalid_token",
            Refusal::Expired => "expired",
            Refusal::Revoked => "revoked",
            Refusal::ClockUnsynchronized => "clock_unsynchronized",
            Refusal::NoPassword => "setup_required",
        }
    }

    /// Counts as a failed login attempt.
    pub fn counts(self) -> bool {
        matches!(self, Refusal::Invalid | Refusal::Expired | Refusal::Revoked)
    }
}

#[derive(Default)]
struct Revoked {
    not_before_ms: u64,
    /// id -> when it may be forgotten (its latest possible expiry).
    blocked: HashMap<[u8; 16], u64>,
}

pub struct Resume {
    root: [u8; 32],
    /// `resume_days` in ms; changed at run time by `PUT /api/remote/settings`.
    lifetime_ms: AtomicU64,
    /// The longest lifetime this run had: how long a blocked id must be remembered.
    max_lifetime_ms: AtomicU64,
    clock: Box<dyn Clock + Sync>,
    revoked: Mutex<Revoked>,
}

impl Resume {
    pub fn new(root: [u8; 32], days: u32, clock: Box<dyn Clock + Sync>) -> Self {
        let ms = u64::from(days) * 86_400_000;
        Self {
            root,
            lifetime_ms: AtomicU64::new(ms),
            max_lifetime_ms: AtomicU64::new(ms),
            clock,
            revoked: Mutex::default(),
        }
    }

    pub fn enabled(&self) -> bool {
        self.lifetime() > 0
    }

    pub(crate) fn lifetime(&self) -> u64 {
        self.lifetime_ms.load(Ordering::Relaxed)
    }

    /// A new `resume_days`: new tokens get it; a lower value also shortens every older token
    /// (0 turns resume off).
    pub fn set_days(&self, days: u32) {
        let ms = u64::from(days) * 86_400_000;
        self.lifetime_ms.store(ms, Ordering::Relaxed);
        self.max_lifetime_ms.fetch_max(ms, Ordering::Relaxed);
    }

    fn now_ms(&self) -> Result<u64, Refusal> {
        if self.clock.synchronized() == Some(false) {
            return Err(Refusal::ClockUnsynchronized);
        }
        Ok(self.clock.unix_ms())
    }

    fn key(&self, auth: &Auth) -> Result<hmac::Key, Refusal> {
        auth.with_password_record(|pw| {
            let mut ikm = Vec::with_capacity(32 + 4 + pw.len());
            ikm.extend_from_slice(&self.root);
            ikm.extend_from_slice(&(pw.len() as u32).to_be_bytes());
            ikm.extend_from_slice(pw);
            let prk = hkdf::Salt::new(hkdf::HKDF_SHA256, SALT).extract(&ikm);
            ikm.fill(0);
            let mut k = [0u8; 32];
            prk.expand(&[INFO_KEY], hkdf::HKDF_SHA256)
                .and_then(|o| o.fill(&mut k))
                .expect("32 bytes is a valid HKDF-SHA256 length");
            let key = hmac::Key::new(hmac::HMAC_SHA256, &k);
            k.fill(0);
            key
        })
        .ok_or(Refusal::NoPassword)
    }

    /// A new token, valid for the configured lifetime from now.
    pub fn issue(&self, auth: &Auth) -> Result<(String, Token), Refusal> {
        if !self.enabled() {
            return Err(Refusal::Disabled);
        }
        let now = self.now_ms()?;
        let key = self.key(auth)?;
        let mut id = [0u8; 16];
        aws_lc_rs::rand::SystemRandom::new()
            .fill(&mut id)
            .map_err(|_| Refusal::Disabled)?;
        let t = Token {
            id,
            issued_ms: now,
            expires_ms: now + self.lifetime(),
        };
        let mut v = body(&t).to_vec();
        v.extend_from_slice(hmac::sign(&key, &[LABEL, &v].concat()).as_ref());
        Ok((format!("{PREFIX}{}", b64(&v, false)), t))
    }

    /// Check a token; never logs it.
    pub fn verify(&self, auth: &Auth, text: &str) -> Result<Token, Refusal> {
        if !self.enabled() {
            return Err(Refusal::Disabled);
        }
        let raw = text
            .strip_prefix(PREFIX)
            .and_then(b64_decode)
            .filter(|v| v.len() == BODY_LEN + TAG_LEN && v[0] == VERSION)
            .ok_or(Refusal::Invalid)?;
        let (b, tag) = raw.split_at(BODY_LEN);
        let key = self.key(auth)?;
        // Constant-time comparison.
        hmac::verify(&key, &[LABEL, b].concat(), tag).map_err(|_| Refusal::Invalid)?;
        let t = parse_body(b);
        let now = self.now_ms()?;
        // The current lifetime caps old tokens too (resume_days lowered).
        let end = t
            .expires_ms
            .min(t.issued_ms.saturating_add(self.lifetime()));
        if now >= end || t.issued_ms > now + FUTURE_SKEW_MS {
            return Err(Refusal::Expired);
        }
        let r = self.revoked.lock().unwrap();
        if t.issued_ms <= r.not_before_ms || r.blocked.contains_key(&t.id) {
            return Err(Refusal::Revoked);
        }
        Ok(t)
    }

    /// The id of a token this device signed (whatever its age), e.g. to revoke
    /// it at logout.
    pub fn id_of(&self, auth: &Auth, text: &str) -> Option<[u8; 16]> {
        let raw = text
            .strip_prefix(PREFIX)
            .and_then(b64_decode)
            .filter(|v| v.len() == BODY_LEN + TAG_LEN && v[0] == VERSION)?;
        let (b, tag) = raw.split_at(BODY_LEN);
        let key = self.key(auth).ok()?;
        hmac::verify(&key, &[LABEL, b].concat(), tag).ok()?;
        Some(parse_body(b).id)
    }

    /// "Sign out everywhere": every token issued until now stops working (for
    /// this run of the server).
    pub fn revoke_all(&self) {
        let now = self.clock.unix_ms();
        let mut r = self.revoked.lock().unwrap();
        r.not_before_ms = r.not_before_ms.max(now);
        r.blocked.clear();
    }

    /// Block one token id (for this run of the server).
    pub fn revoke_id(&self, id: [u8; 16]) {
        let now = self.clock.unix_ms();
        let mut r = self.revoked.lock().unwrap();
        r.blocked.retain(|_, until| *until > now);
        if r.blocked.len() >= MAX_BLOCKED {
            // Never forget a revocation: widen it instead.
            drop(r);
            self.revoke_all();
            return;
        }
        r.blocked.insert(
            id,
            now + self.max_lifetime_ms.load(Ordering::Relaxed) + FUTURE_SKEW_MS,
        );
    }
}

fn body(t: &Token) -> [u8; BODY_LEN] {
    let mut b = [0u8; BODY_LEN];
    b[0] = VERSION;
    b[1..17].copy_from_slice(&t.id);
    b[17..25].copy_from_slice(&t.issued_ms.to_be_bytes());
    b[25..33].copy_from_slice(&t.expires_ms.to_be_bytes());
    b
}

fn parse_body(b: &[u8]) -> Token {
    let u = |r: std::ops::Range<usize>| u64::from_be_bytes(b[r].try_into().unwrap());
    Token {
        id: b[1..17].try_into().unwrap(),
        issued_ms: u(17..25),
        expires_ms: u(25..33),
    }
}

/// 32 hex digits to a token id.
pub fn parse_id(s: &str) -> Option<[u8; 16]> {
    if s.len() != 32 || !s.bytes().all(|c| c.is_ascii_hexdigit()) {
        return None;
    }
    let mut id = [0u8; 16];
    for (i, b) in id.iter_mut().enumerate() {
        *b = u8::from_str_radix(s.get(2 * i..2 * i + 2)?, 16).ok()?;
    }
    Some(id)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::auth::password;
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
    use std::sync::Arc;

    /// A clock tests can move and mark unsynchronised.
    #[derive(Clone)]
    pub struct TestClock(pub Arc<(AtomicU64, AtomicBool)>);
    impl TestClock {
        pub fn new(ms: u64) -> Self {
            Self(Arc::new((AtomicU64::new(ms), AtomicBool::new(true))))
        }
        pub fn advance(&self, ms: u64) {
            self.0 .0.fetch_add(ms, Ordering::Relaxed);
        }
        pub fn set_synced(&self, s: bool) {
            self.0 .1.store(s, Ordering::Relaxed);
        }
    }
    impl Clock for TestClock {
        fn unix(&self) -> u64 {
            self.unix_ms() / 1000
        }
        fn unix_ms(&self) -> u64 {
            self.0 .0.load(Ordering::Relaxed)
        }
        fn synchronized(&self) -> Option<bool> {
            Some(self.0 .1.load(Ordering::Relaxed))
        }
    }

    const NOW: u64 = 1_800_000_000_000;
    const DAY: u64 = 86_400_000;

    pub fn auth(pw: &str) -> Auth {
        let cheap = argon2::Params::new(256, 1, 1, None).unwrap();
        Auth::with_params(
            &crate::config::Auth {
                password_hash: password::hash(pw, &cheap).unwrap(),
                ..Default::default()
            },
            None,
            cheap,
        )
    }

    fn setup(days: u32) -> (Resume, TestClock, Auth) {
        let c = TestClock::new(NOW);
        (
            Resume::new([9; 32], days, Box::new(c.clone())),
            c,
            auth("pw one two three"),
        )
    }

    #[test]
    fn issue_and_verify() {
        let (r, _, a) = setup(30);
        let (text, t) = r.issue(&a).unwrap();
        assert!(text.starts_with(PREFIX));
        assert_eq!(
            text.len(),
            PREFIX.len() + (BODY_LEN + TAG_LEN).div_ceil(3) * 4 - 1
        );
        assert_eq!(t.expires_ms, NOW + 30 * DAY);
        assert_eq!(r.verify(&a, &text).unwrap(), t);
        assert_eq!(parse_id(&t.id_hex()), Some(t.id));
        let (text2, t2) = r.issue(&a).unwrap();
        assert_ne!(t.id, t2.id);
        assert_ne!(text, text2);
    }

    #[test]
    fn tampering_is_invalid() {
        let (r, _, a) = setup(30);
        let (text, _) = r.issue(&a).unwrap();
        let raw = b64_decode(&text[PREFIX.len()..]).unwrap();
        for i in 0..raw.len() {
            let mut v = raw.clone();
            v[i] ^= 1;
            let t = format!("{PREFIX}{}", b64(&v, false));
            assert!(
                matches!(r.verify(&a, &t), Err(Refusal::Invalid)),
                "byte {i}"
            );
        }
        for bad in [
            "",
            "ukr1.",
            "ukr2.AAAA",
            &text[1..],
            &text[..text.len() - 1],
        ] {
            assert_eq!(r.verify(&a, bad), Err(Refusal::Invalid), "{bad}");
        }
        // Another device (another TLS key) signs differently.
        let other = Resume::new([8; 32], 30, Box::new(TestClock::new(NOW)));
        assert_eq!(other.verify(&a, &text), Err(Refusal::Invalid));
    }

    #[test]
    fn password_change_invalidates() {
        let (r, _, a) = setup(30);
        let (text, _) = r.issue(&a).unwrap();
        let b = auth("another password entirely");
        assert_eq!(r.verify(&b, &text), Err(Refusal::Invalid));
        // The same password hashed again (new salt) is a new record, too.
        let c = auth("pw one two three");
        assert_eq!(r.verify(&c, &text), Err(Refusal::Invalid));
    }

    #[test]
    fn expiry_and_lifetime_cap() {
        let (r, c, a) = setup(30);
        let (text, _) = r.issue(&a).unwrap();
        c.advance(30 * DAY - 1);
        assert!(r.verify(&a, &text).is_ok());
        c.advance(1);
        assert_eq!(r.verify(&a, &text), Err(Refusal::Expired));
        // resume_days lowered: older tokens are capped too.
        let (r, c, a) = setup(30);
        let (text, _) = r.issue(&a).unwrap();
        let short = Resume::new([9; 32], 1, Box::new(c.clone()));
        c.advance(DAY);
        assert_eq!(short.verify(&a, &text), Err(Refusal::Expired));
        assert!(r.verify(&a, &text).is_ok());
        // Issued in the future (clock stepped back after issue).
        let (r, c, a) = setup(30);
        c.advance(10 * 60_000);
        let (text, _) = r.issue(&a).unwrap();
        c.0 .0.store(NOW, Ordering::Relaxed);
        assert_eq!(r.verify(&a, &text), Err(Refusal::Expired));
    }

    #[test]
    fn unsynchronized_clock_refuses() {
        let (r, c, a) = setup(30);
        let (text, _) = r.issue(&a).unwrap();
        c.set_synced(false);
        assert_eq!(r.verify(&a, &text), Err(Refusal::ClockUnsynchronized));
        assert_eq!(r.issue(&a).unwrap_err(), Refusal::ClockUnsynchronized);
        // A forged token is still a forged token.
        assert_eq!(r.verify(&a, "ukr1.AAAA"), Err(Refusal::Invalid));
        c.set_synced(true);
        assert!(r.verify(&a, &text).is_ok());
    }

    #[test]
    fn disabled() {
        let (r, _, a) = setup(0);
        assert_eq!(r.issue(&a).unwrap_err(), Refusal::Disabled);
        let (on, _, _) = setup(30);
        let (text, _) = on.issue(&a).unwrap();
        assert_eq!(r.verify(&a, &text), Err(Refusal::Disabled));
    }

    #[test]
    fn revocation() {
        let (r, c, a) = setup(30);
        let (t1, k1) = r.issue(&a).unwrap();
        let (t2, _) = r.issue(&a).unwrap();
        assert_eq!(r.id_of(&a, &t1), Some(k1.id));
        assert_eq!(r.id_of(&a, &t1[..t1.len() - 2]), None);
        r.revoke_id(k1.id);
        assert_eq!(r.verify(&a, &t1), Err(Refusal::Revoked));
        assert!(r.verify(&a, &t2).is_ok());
        c.advance(1);
        r.revoke_all();
        assert_eq!(r.verify(&a, &t2), Err(Refusal::Revoked));
        assert_eq!(r.verify(&a, &t1), Err(Refusal::Revoked));
        // Tokens issued after the revocation work.
        c.advance(1);
        let (t3, _) = r.issue(&a).unwrap();
        assert!(r.verify(&a, &t3).is_ok());
        // The block list never forgets silently: when full, all are revoked.
        for i in 0..MAX_BLOCKED as u32 {
            let mut id = [0u8; 16];
            id[..4].copy_from_slice(&i.to_be_bytes());
            r.revoke_id(id);
        }
        assert!(r.verify(&a, &t3).is_ok());
        r.revoke_id([0xff; 16]);
        assert_eq!(r.verify(&a, &t3), Err(Refusal::Revoked));
    }

    #[test]
    fn no_password() {
        let r = Resume::new([9; 32], 30, Box::new(TestClock::new(NOW)));
        let a = Auth::with_params(
            &crate::config::Auth::default(),
            None,
            argon2::Params::new(256, 1, 1, None).unwrap(),
        );
        assert_eq!(r.issue(&a).unwrap_err(), Refusal::NoPassword);
    }

    #[test]
    fn ids() {
        assert_eq!(
            parse_id("00112233445566778899aabbccddeeff").unwrap()[15],
            0xff
        );
        assert!(parse_id("00112233445566778899aabbccddeef").is_none());
        assert!(parse_id("00112233445566778899aabbccddeefg").is_none());
        assert!(parse_id("+0112233445566778899aabbccddeeff").is_none());
    }
}
