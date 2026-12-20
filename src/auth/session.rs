// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Ahmet OZER

//! Login sessions: sealed tokens, with nothing on disk but `session-secret` (see `persist.rs`).
//!
//! The token is the session. It is an AEAD-sealed (ChaCha20-Poly1305) record, hex-encoded in
//! the cookie:
//!
//! ```text
//! version 1 (1 byte, authenticated) | nonce (12, random) |
//!   seal(id 16 | issued u64 | last activity u64 | expires u64 | password binding 16) | tag (16)
//! ```
//!
//! Times are unix seconds, big-endian. The sealing key is HKDF-SHA256 of the session secret;
//! the password binding is a truncated HMAC of the stored password record under another key
//! from the same secret, so a new password (or a new secret) rejects every earlier token.
//!
//! Nothing is written on login, activity or logout. The idle timeout slides: a request whose
//! token's last activity is older than [`Store::refresh_step`] gets a resealed token (the guard
//! sets it as the cookie). A token is refused once its idle time or its absolute expiry
//! ([`MAX_AGE`] after login) has passed, or when its times lie more than a minute in the future.
//!
//! In memory, each login seen since the start has a [`Session`] (keyed by the token id) that
//! the transports watch and touch; a live one also counts as activity for a token whose own
//! last activity is older (a page only on its control socket). Logout and the idle timeout end
//! it and put its id on a denylist kept until the restart. A copied token therefore stays
//! valid in a new process until its idle time or expiry runs out; ending every login means a
//! new secret (delete `session-secret` and restart).

use super::persist;
use aws_lc_rs::aead::{self, Aad, LessSafeKey, Nonce, UnboundKey, CHACHA20_POLY1305};
use aws_lc_rs::rand::{SecureRandom, SystemRandom};
use aws_lc_rs::{hkdf, hmac};
use std::collections::HashMap;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::watch;

/// Most in-memory sessions kept at once; one more drops the least recently used (its
/// transports close; the token itself stays valid).
const MAX_SESSIONS: usize = 64;
/// Most denied ids kept; when full, the one expiring first is dropped.
const MAX_DENIED: usize = 4096;

/// A login ends this long after it was made, active or not.
pub const MAX_AGE: Duration = Duration::from_secs(7 * 24 * 3600);
/// A token issued or last used this far in the future means the clock is not to be trusted.
const CLOCK_SLACK_SECS: u64 = 60;

const VERSION: u8 = 1;
type Id = [u8; 16];
const BIND_LEN: usize = 16;
const PLAIN_LEN: usize = 16 + 3 * 8 + BIND_LEN;
const TAG_LEN: usize = 16;
const TOKEN_LEN: usize = 1 + aead::NONCE_LEN + PLAIN_LEN + TAG_LEN;
/// Length of a token in the cookie (hex).
#[cfg(test)]
pub const TOKEN_HEX_LEN: usize = 2 * TOKEN_LEN;

const SALT: &[u8] = b"unkvm login session v1";
const INFO_SEAL: &[u8] = b"unkvm login session seal key";
const INFO_BIND: &[u8] = b"unkvm login session password binding";

/// One login session. Cheap to clone. Handlers get it with the
/// [`Session`](crate::auth::Session) extractor.
#[derive(Clone)]
pub struct Session {
    inner: Arc<Inner>,
}

struct Inner {
    last_seen: Mutex<Instant>,
    closed: watch::Sender<bool>,
}

impl Session {
    fn new() -> Self {
        Self {
            inner: Arc::new(Inner {
                last_seen: Mutex::new(Instant::now()),
                closed: watch::Sender::new(false),
            }),
        }
    }

    /// A session that belongs to no login: it never times out and ends only when dropped.
    /// For a helper's control loop, whose input comes from its primary over the link
    /// (docs/link.md) and is not a browser login.
    pub fn standalone() -> Self {
        Self::new()
    }

    /// Identifies this login among the live ones (equal for clones of the
    /// same session). Only unique while a clone is held.
    pub fn id(&self) -> usize {
        Arc::as_ptr(&self.inner) as usize
    }

    /// Mark activity so the idle timeout restarts. Long-lived transports
    /// (control WebSocket, WebRTC) call this when the browser sends anything.
    pub fn touch(&self) {
        *self.inner.last_seen.lock().unwrap() = Instant::now();
    }

    fn idle_for(&self) -> Duration {
        self.inner.last_seen.lock().unwrap().elapsed()
    }

    #[allow(dead_code)] // called by the transport tasks
    /// Resolves once the session has ended (logout, idle timeout, eviction).
    /// Transports `select!` on this and close their socket / peer connection.
    pub async fn closed(&self) {
        let mut rx = self.inner.closed.subscribe();
        // The sender lives in `inner`, which `self` keeps alive.
        let _ = rx.wait_for(|c| *c).await;
    }

    #[allow(dead_code)] // called by the transport tasks
    pub fn is_closed(&self) -> bool {
        *self.inner.closed.borrow()
    }

    fn close(&self) {
        self.inner.closed.send_replace(true);
    }
}

/// What a token holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Claims {
    id: Id,
    issued: u64,
    last: u64,
    expires: u64,
    bind: [u8; BIND_LEN],
}

impl Claims {
    fn encode(&self) -> [u8; PLAIN_LEN] {
        let mut b = [0u8; PLAIN_LEN];
        b[..16].copy_from_slice(&self.id);
        b[16..24].copy_from_slice(&self.issued.to_be_bytes());
        b[24..32].copy_from_slice(&self.last.to_be_bytes());
        b[32..40].copy_from_slice(&self.expires.to_be_bytes());
        b[40..].copy_from_slice(&self.bind);
        b
    }

    fn decode(b: &[u8]) -> Option<Self> {
        if b.len() != PLAIN_LEN {
            return None;
        }
        let u = |r: std::ops::Range<usize>| u64::from_be_bytes(b[r].try_into().unwrap());
        Some(Self {
            id: b[..16].try_into().ok()?,
            issued: u(16..24),
            last: u(24..32),
            expires: u(32..40),
            bind: b[40..].try_into().ok()?,
        })
    }
}

/// An in-memory login and when its token expires.
struct Live {
    session: Session,
    expires: u64,
}

pub struct Store {
    idle: Duration,
    rng: SystemRandom,
    seal: LessSafeKey,
    bind_key: hmac::Key,
    /// The binding of the current password record.
    bind: Mutex<[u8; BIND_LEN]>,
    live: Mutex<HashMap<Id, Live>>,
    /// Ended logins (logout, idle timeout) and when their tokens expire anyway.
    denied: Mutex<HashMap<Id, u64>>,
    /// Added to the clock (tests: "time passed", "the clock is wrong").
    #[cfg(test)]
    skew: std::sync::atomic::AtomicI64,
}

fn hkdf32(secret: &[u8; 32], info: &[u8]) -> [u8; 32] {
    let prk = hkdf::Salt::new(hkdf::HKDF_SHA256, SALT).extract(secret);
    let mut k = [0u8; 32];
    prk.expand(&[info], hkdf::HKDF_SHA256)
        .and_then(|o| o.fill(&mut k))
        .expect("32 bytes is a valid HKDF-SHA256 length");
    k
}

fn binding(key: &hmac::Key, password_record: &[u8]) -> [u8; BIND_LEN] {
    hmac::sign(key, password_record).as_ref()[..BIND_LEN]
        .try_into()
        .unwrap()
}

impl Store {
    /// Sessions keyed by a secret in memory (tests).
    #[cfg(test)]
    pub fn new(idle: Duration) -> Self {
        Self::open(idle, None, b"")
    }

    /// The store, keyed by the session secret in `dir` (the config directory). `None`, or a
    /// directory the secret cannot be kept in: a secret in memory, logins end with the process.
    pub fn open(idle: Duration, dir: Option<&Path>, password_record: &[u8]) -> Self {
        let rng = SystemRandom::new();
        let secret = match dir.map(|d| (d, persist::load_or_create_secret(d, &rng))) {
            Some((d, Ok(s))) => {
                persist::remove_leftover_sessions(d);
                s
            }
            other => {
                if let Some((_, Err(e))) = other {
                    tracing::warn!(
                        "login sessions are kept in memory only and end with a restart: {e}"
                    );
                }
                persist::random32(&rng).unwrap_or([0; 32])
            }
        };
        let mut k = hkdf32(&secret, INFO_SEAL);
        let seal = LessSafeKey::new(
            UnboundKey::new(&CHACHA20_POLY1305, &k).expect("32-byte ChaCha20-Poly1305 key"),
        );
        k.fill(0);
        let mut k = hkdf32(&secret, INFO_BIND);
        let bind_key = hmac::Key::new(hmac::HMAC_SHA256, &k);
        k.fill(0);
        Self {
            idle,
            rng,
            seal,
            bind: Mutex::new(binding(&bind_key, password_record)),
            bind_key,
            live: Mutex::new(HashMap::new()),
            denied: Mutex::new(HashMap::new()),
            #[cfg(test)]
            skew: Default::default(),
        }
    }

    fn now(&self) -> u64 {
        #[cfg(test)]
        {
            let s = self.skew.load(std::sync::atomic::Ordering::Relaxed);
            persist::unix_now().saturating_add_signed(s)
        }
        #[cfg(not(test))]
        persist::unix_now()
    }

    #[cfg(test)]
    pub fn advance_clock(&self, secs: i64) {
        self.skew
            .fetch_add(secs, std::sync::atomic::Ordering::Relaxed);
    }

    /// How old a token's last activity may get before a request is answered with a resealed
    /// token: a restart may end a login up to this much earlier than its idle timeout.
    pub fn refresh_step(&self) -> Duration {
        (self.idle / 6)
            .clamp(Duration::from_secs(30), Duration::from_secs(300))
            .min(self.idle / 2)
    }

    fn seal(&self, c: &Claims) -> anyhow::Result<String> {
        let mut nonce = [0u8; aead::NONCE_LEN];
        self.rng
            .fill(&mut nonce)
            .map_err(|_| anyhow::anyhow!("OS random number generator failed"))?;
        let mut buf = c.encode().to_vec();
        self.seal
            .seal_in_place_append_tag(
                Nonce::assume_unique_for_key(nonce),
                Aad::from([VERSION]),
                &mut buf,
            )
            .map_err(|_| anyhow::anyhow!("sealing the session token failed"))?;
        let mut out = Vec::with_capacity(TOKEN_LEN);
        out.push(VERSION);
        out.extend_from_slice(&nonce);
        out.extend_from_slice(&buf);
        Ok(persist::hex(&out))
    }

    /// The claims of a token this secret sealed, whatever their times say.
    fn unseal(&self, token: &str) -> Option<Claims> {
        if token.len() != 2 * TOKEN_LEN {
            return None;
        }
        let mut b = persist::parse_hex(token)?;
        if b[0] != VERSION {
            return None;
        }
        let nonce = Nonce::try_assume_unique_for_key(&b[1..1 + aead::NONCE_LEN]).ok()?;
        let plain = self
            .seal
            .open_in_place(nonce, Aad::from([VERSION]), &mut b[1 + aead::NONCE_LEN..])
            .ok()?;
        Claims::decode(plain)
    }

    /// The claims of a token that may be used now: this password, not expired, not from the
    /// future, not ended. Its idle time is judged by the caller.
    fn valid(&self, token: &str, now: u64) -> Option<Claims> {
        let c = self.unseal(token)?;
        let bind = *self.bind.lock().unwrap();
        let ok = aws_lc_rs::constant_time::verify_slices_are_equal(&c.bind, &bind).is_ok()
            && c.issued <= now + CLOCK_SLACK_SECS
            && c.last <= now + CLOCK_SLACK_SECS
            && now < c.expires
            && c.expires <= c.issued.saturating_add(MAX_AGE.as_secs())
            && !self.denied.lock().unwrap().contains_key(&c.id);
        ok.then_some(c)
    }

    /// Keep `s` in memory, making room as needed.
    fn insert(&self, id: Id, s: Session, expires: u64) {
        let mut dropped = Vec::new();
        {
            let mut m = self.live.lock().unwrap();
            while m.len() >= MAX_SESSIONS {
                let oldest = m
                    .iter()
                    .max_by_key(|(_, v)| v.session.idle_for())
                    .map(|(k, _)| *k)
                    .expect("map is not empty");
                dropped.extend(m.remove(&oldest).map(|l| l.session));
            }
            m.insert(
                id,
                Live {
                    session: s,
                    expires,
                },
            );
        }
        dropped.iter().for_each(Session::close);
    }

    fn deny(&self, id: Id, expires: u64) {
        let now = self.now();
        let mut d = self.denied.lock().unwrap();
        if d.len() >= MAX_DENIED {
            d.retain(|_, e| *e > now);
        }
        if d.len() >= MAX_DENIED {
            if let Some(k) = d.iter().min_by_key(|(_, e)| **e).map(|(k, _)| *k) {
                d.remove(&k);
            }
        }
        d.insert(id, expires);
    }

    /// Create a login; returns the token for the cookie.
    pub fn create(&self) -> anyhow::Result<(String, Session)> {
        let mut id = [0u8; 16];
        self.rng
            .fill(&mut id)
            .map_err(|_| anyhow::anyhow!("OS random number generator failed"))?;
        let now = self.now();
        let c = Claims {
            id,
            issued: now,
            last: now,
            expires: now + MAX_AGE.as_secs(),
            bind: *self.bind.lock().unwrap(),
        };
        let token = self.seal(&c)?;
        let s = Session::new();
        self.insert(id, s.clone(), c.expires);
        Ok((token, s))
    }

    /// The live login of a token, marked active, and a resealed token when its last activity
    /// is older than the refresh step. An idle one is ended.
    pub fn check(&self, token: &str) -> Option<(Session, Option<String>)> {
        let now = self.now();
        let c = self.valid(token, now)?;
        let age = Duration::from_secs(now.saturating_sub(c.last));
        let known = self
            .live
            .lock()
            .unwrap()
            .get(&c.id)
            .map(|l| l.session.clone());
        let s = match known {
            Some(s) if s.idle_for() >= self.idle => {
                self.end(&c);
                return None;
            }
            Some(s) => s,
            // Not seen since the start (or dropped for room): the token's own time decides.
            None if age >= self.idle => return None,
            None => {
                let s = Session::new();
                self.insert(c.id, s.clone(), c.expires);
                s
            }
        };
        s.touch();
        let refresh = (age >= self.refresh_step())
            .then(|| self.seal(&Claims { last: now, ..c }).ok())
            .flatten();
        Some((s, refresh))
    }

    /// The live login of a token, marked active (no refresh: for transports that carry the
    /// token themselves).
    pub fn get(&self, token: &str) -> Option<Session> {
        self.check(token).map(|(s, _)| s)
    }

    fn end(&self, c: &Claims) {
        self.deny(c.id, c.expires);
        let l = self.live.lock().unwrap().remove(&c.id);
        if let Some(l) = l {
            l.session.close();
        }
    }

    /// End a login (logout) until the restart. Returns whether it was a usable token.
    pub fn remove(&self, token: &str) -> bool {
        let Some(c) = self.valid(token, self.now()) else {
            return false;
        };
        self.end(&c);
        true
    }

    /// Two tokens of the same login (a refresh), and usable.
    pub fn same_login(&self, a: &str, b: &str) -> bool {
        match (self.unseal(a), self.unseal(b)) {
            (Some(x), Some(y)) => x.id == y.id,
            _ => false,
        }
    }

    /// The password changed: every login ends, and only tokens bound to the new record work.
    pub fn set_password(&self, password_record: &[u8]) {
        *self.bind.lock().unwrap() = binding(&self.bind_key, password_record);
        self.denied.lock().unwrap().clear();
        let ended: Vec<Session> = self
            .live
            .lock()
            .unwrap()
            .drain()
            .map(|(_, l)| l.session)
            .collect();
        if !ended.is_empty() {
            tracing::info!("password changed: {} login session(s) ended", ended.len());
        }
        ended.iter().for_each(Session::close);
    }

    /// End every idle or expired login; run periodically.
    pub fn reap(&self) {
        let now = self.now();
        let mut ended = Vec::new();
        self.live.lock().unwrap().retain(|id, l| {
            let keep = l.session.idle_for() < self.idle && now < l.expires;
            if !keep {
                ended.push((*id, l.expires, l.session.clone()));
            }
            keep
        });
        if !ended.is_empty() {
            tracing::info!("{} login session(s) ended (idle or expired)", ended.len());
        }
        for (id, expires, s) in ended {
            self.deny(id, expires);
            s.close();
        }
        self.denied.lock().unwrap().retain(|_, e| *e > now);
    }

    #[cfg(test)]
    pub fn len(&self) -> usize {
        self.live.lock().unwrap().len()
    }

    /// A token with chosen times, sealed with this store's key and password (tests).
    #[cfg(test)]
    pub fn mint(&self, issued: u64, last: u64, expires: u64) -> String {
        let mut id = [0u8; 16];
        self.rng.fill(&mut id).unwrap();
        self.seal(&Claims {
            id,
            issued,
            last,
            expires,
            bind: *self.bind.lock().unwrap(),
        })
        .unwrap()
    }

    #[cfg(test)]
    pub fn clock(&self) -> u64 {
        self.now()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tokens_are_unique_and_long() {
        let st = Store::new(Duration::from_secs(60));
        let (a, _) = st.create().unwrap();
        let (b, _) = st.create().unwrap();
        assert_eq!(a.len(), 2 * TOKEN_LEN);
        assert_ne!(a, b);
        assert!(st.get(&a).is_some());
        assert!(st.get("00").is_none());
        assert!(st.get(&"0".repeat(2 * TOKEN_LEN)).is_none());
    }

    #[tokio::test]
    async fn remove_closes() {
        let st = Store::new(Duration::from_secs(60));
        let (t, s) = st.create().unwrap();
        assert!(!s.is_closed());
        assert!(st.remove(&t));
        s.closed().await;
        assert!(st.get(&t).is_none());
    }

    #[tokio::test]
    async fn idle_timeout_closes() {
        let st = Store::new(Duration::from_millis(30));
        let (t, s) = st.create().unwrap();
        tokio::time::sleep(Duration::from_millis(60)).await;
        st.reap();
        assert!(s.is_closed());
        assert!(st.get(&t).is_none());
    }

    #[test]
    fn capped() {
        let st = Store::new(Duration::from_secs(60));
        let (_, first) = st.create().unwrap();
        for _ in 0..MAX_SESSIONS {
            st.create().unwrap();
        }
        assert_eq!(st.len(), MAX_SESSIONS);
        assert!(first.is_closed());
    }
}
