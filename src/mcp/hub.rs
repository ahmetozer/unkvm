// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Ahmet OZER

//! MCP sessions, pairing requests and the tool-call log, all in memory.
//!
//! A session is created by `initialize` and named by its `Mcp-Session-Id`. It is authorised
//! either by the bearer token it was created with (and every later request must carry the same
//! token), or by a pairing a logged-in user approved, or not at all (then it sees only
//! `unkvm_login`). A pairing request is a short one-time code bound to one session; approving
//! it authorises that session with the chosen scopes until the chosen time (or until restart),
//! denying or letting it expire ends it. Nothing here is written to disk.

use super::config::Scopes;
use super::token::{Digest, TokenId};
use aws_lc_rs::rand::{SecureRandom, SystemRandom};
use serde::Serialize;
use std::collections::{BTreeSet, HashMap, VecDeque};
use std::net::SocketAddr;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};
use tokio::sync::watch;

/// Sessions kept at once; a new one evicts the least recently used unauthorised one.
pub const MAX_SESSIONS: usize = 64;
/// Pairing requests pending at once.
pub const MAX_PENDING: usize = 16;
/// An unauthorised session unused this long is removed.
pub const IDLE_UNAUTHORISED: Duration = Duration::from_secs(30 * 60);
/// A token session unused this long is removed (its client starts a new one with the token).
pub const IDLE_TOKEN: Duration = Duration::from_secs(24 * 3600);
/// The longest approval of a pairing (besides "until restart").
pub const MAX_APPROVAL: Duration = Duration::from_secs(30 * 24 * 3600);
/// Code alphabet: no 0/O, 1/I/L.
const CODE_ALPHABET: &[u8] = b"ABCDEFGHJKMNPQRSTUVWXYZ23456789";

/// The time source (tests move it).
pub type Clock = Arc<dyn Fn() -> Instant + Send + Sync>;

fn unix_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

fn random_bytes<const N: usize>() -> [u8; N] {
    let mut b = [0u8; N];
    // The OS generator does not fail on Linux; a zero id would only collide, never leak.
    let _ = SystemRandom::new().fill(&mut b);
    b
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

/// A new code such as `K7M-4Q2`.
fn new_code() -> String {
    let mut out = String::new();
    while out.len() < 7 {
        for b in random_bytes::<16>() {
            // Rejection sampling: 248 = 8 * 31.
            if b < 248 && out.len() < 7 {
                if out.len() == 3 {
                    out.push('-');
                }
                out.push(CODE_ALPHABET[(b % 31) as usize] as char);
            }
        }
    }
    out
}

/// A code as the user may type it: upper case, the dash optional.
pub fn normalise_code(c: &str) -> String {
    let s: String = c
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .map(|c| c.to_ascii_uppercase())
        .collect();
    if s.len() == 6 {
        format!("{}-{}", &s[..3], &s[3..])
    } else {
        s
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct ClientInfo {
    pub name: String,
    pub version: String,
}

#[derive(Debug, Clone, PartialEq)]
pub enum SessAuth {
    None,
    Token {
        name: String,
        scopes: Scopes,
        digest: Digest,
    },
    Paired {
        scopes: Scopes,
        /// `None`: until restart.
        until: Option<Instant>,
        /// Unix seconds of the approval.
        since_unix: u64,
    },
}

impl SessAuth {
    pub fn scopes(&self) -> Option<&Scopes> {
        match self {
            Self::None => None,
            Self::Token { scopes, .. } | Self::Paired { scopes, .. } => Some(scopes),
        }
    }
    fn digest(&self) -> Option<&Digest> {
        match self {
            Self::Token { digest, .. } => Some(digest),
            _ => None,
        }
    }
}

struct Sess {
    /// Shown in the UI and used to disconnect; not the `Mcp-Session-Id`.
    ui: String,
    client: ClientInfo,
    peer: Option<SocketAddr>,
    created_unix: u64,
    last: Instant,
    auth: SessAuth,
    /// Bumped when the tools this session may call change (`notifications/tools/list_changed`).
    tools: watch::Sender<u64>,
    /// Set when the session ends (its event streams close).
    closed: watch::Sender<bool>,
    /// The last pairing request of this session was denied (reported once by `unkvm_login`).
    denied: bool,
    /// The last pairing request expired (reported once).
    expired: bool,
    /// The last screenshot: the mouse tools' coordinates are in it.
    screen: Option<super::pointer::Screen>,
}

impl Sess {
    fn close(&self) {
        self.closed.send_replace(true);
    }
}

struct Pairing {
    code: String,
    session: String,
    client: ClientInfo,
    peer: Option<SocketAddr>,
    created_unix: u64,
    expires: Instant,
}

#[derive(Debug, Clone, Serialize)]
pub struct LogEntry {
    /// Unix milliseconds.
    pub at_ms: u64,
    /// The session's UI id.
    pub session: String,
    pub client: String,
    pub tool: String,
    pub ok: bool,
    /// What it did, in a few words (never typed text).
    pub detail: String,
}

#[derive(Default)]
struct State {
    sessions: HashMap<String, Sess>,
    pairings: Vec<Pairing>,
    log: VecDeque<LogEntry>,
    /// Token names disconnected from the UI: refused until restart (or resumed).
    suspended: BTreeSet<String>,
}

pub struct Settings {
    pub pairing: bool,
    pub code_ttl: Duration,
    pub log_size: usize,
}

struct Inner {
    settings: Settings,
    clock: Clock,
    state: Mutex<State>,
    /// Bumped on every change the UI shows (sessions, pairings, log).
    changed: watch::Sender<u64>,
}

/// The shared MCP state; cheap to clone.
#[derive(Clone)]
pub struct Hub(Arc<Inner>);

/// Why a request for a session is refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refusal {
    /// No such session (never was, ended, or the server restarted): 404, start a new one.
    NotFound,
    /// The request's credentials are not the session's: 403.
    Forbidden,
}

/// What `unkvm_login` reports.
#[derive(Debug, Clone, PartialEq)]
pub enum LoginState {
    /// Authorised already.
    Authorised(Scopes),
    /// A code waits for approval; seconds left.
    Pending { code: String, left_s: u64 },
    /// The last request was denied (a new call asks again).
    Denied,
    /// The last code expired (a new call asks again).
    Expired,
    /// Pairing is off (`mcp.pairing = false`).
    Off,
    /// Too many requests pending.
    Full,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DecideError {
    /// No pending request with this code (wrong, expired, or used).
    NoSuchCode,
    /// The session that asked is gone.
    SessionGone,
}

/// For the UI (`GET /api/mcp`).
#[derive(Debug, Clone, Serialize)]
pub struct PendingView {
    pub code: String,
    pub client: ClientInfo,
    pub peer: Option<String>,
    pub created_unix: u64,
    pub expires_in_s: u64,
}

#[derive(Debug, Clone, Serialize)]
pub struct SessionView {
    pub id: String,
    pub client: ClientInfo,
    pub peer: Option<String>,
    /// "token", "pairing" or "none".
    pub auth: &'static str,
    pub token: Option<String>,
    pub scopes: Vec<&'static str>,
    pub since_unix: u64,
    pub idle_s: u64,
    /// Pairing approvals: seconds until it ends; `None` until restart (or not paired).
    pub expires_in_s: Option<u64>,
}

#[derive(Debug, Clone, Serialize)]
pub struct Snapshot {
    pub pairing: bool,
    pub pending: Vec<PendingView>,
    pub sessions: Vec<SessionView>,
    pub suspended: Vec<String>,
    pub log: Vec<LogEntry>,
}

impl Hub {
    pub fn new(settings: Settings) -> Self {
        Self::with_clock(settings, Arc::new(Instant::now))
    }

    pub fn with_clock(settings: Settings, clock: Clock) -> Self {
        Self(Arc::new(Inner {
            settings,
            clock,
            state: Mutex::new(State::default()),
            changed: watch::channel(0).0,
        }))
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.0.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn now(&self) -> Instant {
        (self.0.clock)()
    }

    fn bump(&self) {
        self.0.changed.send_modify(|n| *n = n.wrapping_add(1));
    }

    /// Wakes on every change the UI shows.
    pub fn changes(&self) -> watch::Receiver<u64> {
        self.0.changed.subscribe()
    }

    /// Whether this token is suspended (disconnected from the UI).
    pub fn suspended(&self, name: &str) -> bool {
        self.lock().suspended.contains(name)
    }

    /// A new session (`initialize`); its `Mcp-Session-Id`. `None` when the table is full of
    /// authorised sessions.
    pub fn create(
        &self,
        client: ClientInfo,
        peer: Option<SocketAddr>,
        token: Option<TokenId>,
    ) -> Option<String> {
        let now = self.now();
        let mut st = self.lock();
        self.reap_locked(&mut st, now);
        if st.sessions.len() >= MAX_SESSIONS {
            // The least recently used unauthorised session makes room, else a token one (its
            // client can start again with the token); paired ones are kept.
            let victim = st
                .sessions
                .iter()
                .filter(|(_, s)| s.auth == SessAuth::None)
                .min_by_key(|(_, s)| s.last)
                .or_else(|| {
                    st.sessions
                        .iter()
                        .filter(|(_, s)| matches!(s.auth, SessAuth::Token { .. }))
                        .min_by_key(|(_, s)| s.last)
                })
                .map(|(k, _)| k.clone());
            let k = victim?;
            if let Some(s) = st.sessions.remove(&k) {
                s.close();
            }
            st.pairings.retain(|p| p.session != k);
        }
        let id = hex(&random_bytes::<16>());
        let auth = match token {
            Some(t) => SessAuth::Token {
                name: t.name,
                scopes: t.scopes,
                digest: t.digest,
            },
            None => SessAuth::None,
        };
        st.sessions.insert(
            id.clone(),
            Sess {
                ui: hex(&random_bytes::<6>()),
                client,
                peer,
                created_unix: unix_now(),
                last: now,
                auth,
                tools: watch::channel(0).0,
                closed: watch::channel(false).0,
                denied: false,
                expired: false,
                screen: None,
            },
        );
        drop(st);
        self.bump();
        Some(id)
    }

    /// Check that `id` is a live session whose credentials are `digest` (the bearer token's, or
    /// none), and mark it used. Returns its authorisation now.
    pub fn check(&self, id: &str, digest: Option<&Digest>) -> Result<SessAuth, Refusal> {
        let now = self.now();
        let mut st = self.lock();
        let changed = self.reap_locked(&mut st, now);
        let s = st.sessions.get_mut(id).ok_or(Refusal::NotFound)?;
        if s.auth.digest() != digest {
            // A token session needs its token; a session without one must not bring one
            // (a token starts its own session).
            return Err(Refusal::Forbidden);
        }
        s.last = now;
        let a = s.auth.clone();
        if let SessAuth::Token { name, .. } = &a {
            if st.suspended.contains(name) {
                return Err(Refusal::Forbidden);
            }
        }
        drop(st);
        if changed {
            self.bump();
        }
        Ok(a)
    }

    /// The session's client and UI id (for the log).
    pub fn describe(&self, id: &str) -> Option<(String, ClientInfo)> {
        let st = self.lock();
        st.sessions
            .get(id)
            .map(|s| (s.ui.clone(), s.client.clone()))
    }

    /// End a session (DELETE /mcp). False when there was none.
    pub fn remove(&self, id: &str) -> bool {
        let mut st = self.lock();
        let Some(s) = st.sessions.remove(id) else {
            return false;
        };
        s.close();
        st.pairings.retain(|p| p.session != id);
        drop(st);
        self.bump();
        true
    }

    /// Receivers for the session's event stream: the tools generation and the end.
    pub fn watch(&self, id: &str) -> Option<(watch::Receiver<u64>, watch::Receiver<bool>)> {
        let st = self.lock();
        st.sessions
            .get(id)
            .map(|s| (s.tools.subscribe(), s.closed.subscribe()))
    }

    pub fn set_screen(&self, id: &str, screen: super::pointer::Screen) {
        if let Some(s) = self.lock().sessions.get_mut(id) {
            s.screen = Some(screen);
        }
    }

    pub fn screen(&self, id: &str) -> Option<super::pointer::Screen> {
        self.lock().sessions.get(id).and_then(|s| s.screen)
    }

    /// `unkvm_login`: the session's state, asking for a new code when it has none pending.
    pub fn login(&self, id: &str) -> Option<LoginState> {
        let now = self.now();
        let mut st = self.lock();
        let changed = self.reap_locked(&mut st, now);
        let s = st.sessions.get_mut(id)?;
        if let Some(sc) = s.auth.scopes() {
            return Some(LoginState::Authorised(sc.clone()));
        }
        if std::mem::take(&mut s.denied) {
            drop(st);
            self.bump();
            return Some(LoginState::Denied);
        }
        if std::mem::take(&mut s.expired) {
            drop(st);
            self.bump();
            return Some(LoginState::Expired);
        }
        let (client, peer) = (s.client.clone(), s.peer);
        if let Some(p) = st.pairings.iter().find(|p| p.session == id) {
            let left_s = p.expires.saturating_duration_since(now).as_secs().max(1);
            let code = p.code.clone();
            drop(st);
            if changed {
                self.bump();
            }
            return Some(LoginState::Pending { code, left_s });
        }
        if !self.0.settings.pairing {
            return Some(LoginState::Off);
        }
        if st.pairings.len() >= MAX_PENDING {
            return Some(LoginState::Full);
        }
        let code = loop {
            let c = new_code();
            if !st.pairings.iter().any(|p| p.code == c) {
                break c;
            }
        };
        let ttl = self.0.settings.code_ttl;
        st.pairings.push(Pairing {
            code: code.clone(),
            session: id.to_owned(),
            client,
            peer,
            created_unix: unix_now(),
            expires: now + ttl,
        });
        drop(st);
        tracing::info!(
            "mcp: pairing code {code} asked for by {}",
            peer.map_or("?".into(), |p| p.ip().to_string())
        );
        self.bump();
        Some(LoginState::Pending {
            code,
            left_s: ttl.as_secs().max(1),
        })
    }

    /// The session's login state without asking for a code.
    pub fn login_state(&self, id: &str) -> Option<LoginState> {
        let now = self.now();
        let mut st = self.lock();
        self.reap_locked(&mut st, now);
        let s = st.sessions.get(id)?;
        if let Some(sc) = s.auth.scopes() {
            return Some(LoginState::Authorised(sc.clone()));
        }
        if s.denied {
            return Some(LoginState::Denied);
        }
        if s.expired {
            return Some(LoginState::Expired);
        }
        st.pairings
            .iter()
            .find(|p| p.session == id)
            .map(|p| LoginState::Pending {
                code: p.code.clone(),
                left_s: p.expires.saturating_duration_since(now).as_secs().max(1),
            })
    }

    /// Approve the request with `code`: its session gets `scopes` for `duration` (`None`: until
    /// restart). The code is used up.
    pub fn approve(
        &self,
        code: &str,
        scopes: Scopes,
        duration: Option<Duration>,
    ) -> Result<String, DecideError> {
        let now = self.now();
        let code = normalise_code(code);
        let mut st = self.lock();
        self.reap_locked(&mut st, now);
        let i = st
            .pairings
            .iter()
            .position(|p| p.code == code)
            .ok_or(DecideError::NoSuchCode)?;
        let p = st.pairings.remove(i);
        let s = st
            .sessions
            .get_mut(&p.session)
            .ok_or(DecideError::SessionGone)?;
        s.auth = SessAuth::Paired {
            until: duration.map(|d| now + d.min(MAX_APPROVAL)),
            scopes: scopes.clone(),
            since_unix: unix_now(),
        };
        s.tools.send_modify(|n| *n += 1);
        let name = s.client.name.clone();
        drop(st);
        tracing::info!(
            "mcp: pairing {code} of {name:?} approved ({}, {})",
            scopes.text(),
            duration.map_or("until restart".into(), |d| format!("{} s", d.as_secs()))
        );
        self.bump();
        Ok(name)
    }

    /// Deny the request with `code`. The code is used up.
    pub fn deny(&self, code: &str) -> Result<(), DecideError> {
        let now = self.now();
        let code = normalise_code(code);
        let mut st = self.lock();
        self.reap_locked(&mut st, now);
        let i = st
            .pairings
            .iter()
            .position(|p| p.code == code)
            .ok_or(DecideError::NoSuchCode)?;
        let p = st.pairings.remove(i);
        if let Some(s) = st.sessions.get_mut(&p.session) {
            s.denied = true;
        }
        drop(st);
        tracing::info!("mcp: pairing {code} denied");
        self.bump();
        Ok(())
    }

    /// Disconnect the session with UI id `ui`: it ends (its client gets 404 and must start
    /// again). A token session's token is suspended until restart, else its client would be
    /// back at once. The token name, if any; `None` when there is no such session.
    pub fn disconnect(&self, ui: &str) -> Option<Option<String>> {
        let mut st = self.lock();
        let id = st
            .sessions
            .iter()
            .find(|(_, s)| s.ui == ui)
            .map(|(k, _)| k.clone())?;
        let s = st.sessions.remove(&id)?;
        s.close();
        st.pairings.retain(|p| p.session != id);
        let token = match &s.auth {
            SessAuth::Token { name, .. } => Some(name.clone()),
            _ => None,
        };
        if let Some(n) = &token {
            st.suspended.insert(n.clone());
            // Every session of that token ends.
            let others: Vec<String> = st
                .sessions
                .iter()
                .filter(|(_, x)| matches!(&x.auth, SessAuth::Token { name, .. } if name == n))
                .map(|(k, _)| k.clone())
                .collect();
            for k in others {
                if let Some(x) = st.sessions.remove(&k) {
                    x.close();
                }
            }
        }
        drop(st);
        tracing::info!(
            "mcp: session {ui} disconnected from the web UI{}",
            token.as_ref().map_or(String::new(), |n| format!(
                " (token {n:?} suspended until restart)"
            ))
        );
        self.bump();
        Some(token)
    }

    /// Allow a suspended token again. False when it was not suspended.
    pub fn resume_token(&self, name: &str) -> bool {
        let ok = self.lock().suspended.remove(name);
        if ok {
            self.bump();
        }
        ok
    }

    /// Record a tool call.
    pub fn log(&self, id: &str, tool: &str, ok: bool, detail: String) {
        let (ui, client) = self
            .describe(id)
            .map_or((String::new(), String::new()), |(u, c)| (u, c.name));
        let at_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_millis() as u64);
        let mut st = self.lock();
        let n = self.0.settings.log_size;
        if n == 0 {
            return;
        }
        while st.log.len() >= n {
            st.log.pop_front();
        }
        st.log.push_back(LogEntry {
            at_ms,
            session: ui,
            client,
            tool: tool.to_owned(),
            ok,
            detail,
        });
        drop(st);
        self.bump();
    }

    /// Expire pairing codes and approvals, remove idle sessions. Also done on every use.
    pub fn reap(&self) {
        let now = self.now();
        let changed = {
            let mut st = self.lock();
            self.reap_locked(&mut st, now)
        };
        if changed {
            self.bump();
        }
    }

    fn reap_locked(&self, st: &mut State, now: Instant) -> bool {
        let mut changed = false;
        let State {
            sessions, pairings, ..
        } = st;
        pairings.retain(|p| {
            let live = p.expires > now;
            if !live {
                changed = true;
                if let Some(s) = sessions.get_mut(&p.session) {
                    s.expired = true;
                }
                tracing::info!("mcp: pairing code {} expired", p.code);
            }
            live
        });
        for s in sessions.values_mut() {
            if let SessAuth::Paired { until: Some(u), .. } = s.auth {
                if u <= now {
                    tracing::info!("mcp: the approval of {:?} ended", s.client.name);
                    s.auth = SessAuth::None;
                    s.tools.send_modify(|n| *n += 1);
                    s.last = now;
                    changed = true;
                }
            }
        }
        let before = sessions.len();
        sessions.retain(|_, s| {
            let idle = now.saturating_duration_since(s.last);
            let keep = match s.auth {
                SessAuth::None => idle < IDLE_UNAUTHORISED,
                SessAuth::Token { .. } => idle < IDLE_TOKEN,
                SessAuth::Paired { .. } => true,
            };
            if !keep {
                s.close();
            }
            keep
        });
        if sessions.len() != before {
            pairings.retain(|p| sessions.contains_key(&p.session));
            changed = true;
        }
        changed
    }

    /// Everything the UI shows.
    pub fn snapshot(&self) -> Snapshot {
        let now = self.now();
        let mut st = self.lock();
        self.reap_locked(&mut st, now);
        let peer = |p: Option<SocketAddr>| p.map(|a| a.ip().to_string());
        let mut pending: Vec<PendingView> = st
            .pairings
            .iter()
            .map(|p| PendingView {
                code: p.code.clone(),
                client: p.client.clone(),
                peer: peer(p.peer),
                created_unix: p.created_unix,
                expires_in_s: p.expires.saturating_duration_since(now).as_secs(),
            })
            .collect();
        pending.sort_by_key(|p| p.created_unix);
        let mut sessions: Vec<SessionView> = st
            .sessions
            .values()
            .map(|s| {
                let (auth, token, expires_in_s) = match &s.auth {
                    SessAuth::None => ("none", None, None),
                    SessAuth::Token { name, .. } => ("token", Some(name.clone()), None),
                    SessAuth::Paired { until, .. } => (
                        "pairing",
                        None,
                        until.map(|u| u.saturating_duration_since(now).as_secs()),
                    ),
                };
                SessionView {
                    id: s.ui.clone(),
                    client: s.client.clone(),
                    peer: peer(s.peer),
                    auth,
                    token,
                    scopes: s.auth.scopes().map(|x| x.names()).unwrap_or_default(),
                    since_unix: match &s.auth {
                        SessAuth::Paired { since_unix, .. } => *since_unix,
                        _ => s.created_unix,
                    },
                    idle_s: now.saturating_duration_since(s.last).as_secs(),
                    expires_in_s,
                }
            })
            .collect();
        sessions.sort_by_key(|s| std::cmp::Reverse(s.since_unix));
        Snapshot {
            pairing: self.0.settings.pairing,
            pending,
            sessions,
            suspended: st.suspended.iter().cloned().collect(),
            log: st.log.iter().rev().cloned().collect(),
        }
    }
}
