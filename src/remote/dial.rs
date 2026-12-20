// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Ahmet OZER

//! The dial-in gate: the server's ICE username fragment, built by the
//! browser, carries what the server needs to rebuild the browser's offer and
//! a tag that only a holder of the gate key can make. Packets that do not
//! pass are dropped without a reply (the port stays silent to scanners).
//!
//! Wire format (docs/remote.md, "ICE username"):
//!
//! ```text
//! uk1+<F:43>+<T:8>+<G:22>        79 characters, all ice-char (RFC 8839)
//! F  SHA-256 of the browser's DTLS certificate, base64 (standard, no padding)
//! T  dial time, Unix seconds, 8 lowercase hex digits
//! G  tag: the first 16 bytes of HMAC-SHA256(gate_key, M), base64 no padding
//! M  "unkvm dial v1" 0x00 || F (32 bytes) || T (u32 big-endian) || browser ufrag (UTF-8)
//! ```
//!
//! A helper (docs/link.md) dials the same way with prefix `ul1+`, label
//! `"unkvm link v1"` and the link secret instead of the gate key ([`Kind::Helper`]). Its dial
//! time is not checked against the clock (a helper may have no clock), only replays.

use super::identity::{b64, b64_decode};
use aws_lc_rs::{constant_time, hmac};
use std::collections::{HashMap, HashSet, VecDeque};
use std::net::IpAddr;
use std::time::{Duration, Instant};

pub const PREFIX: &str = "uk1+";
/// The prefix of a helper's dial.
pub const LINK_PREFIX: &str = "ul1+";
pub const UFRAG_LEN: usize = 79;
pub const TAG_LEN: usize = 16;
pub const LABEL: &[u8] = b"unkvm dial v1";
/// The tag label of a helper's dial.
pub const LINK_LABEL: &[u8] = b"unkvm link v1";

/// Who dials: a browser (remote access) or a helper instance (the link).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    Browser,
    Helper,
}

impl Kind {
    pub fn prefix(self) -> &'static str {
        match self {
            Kind::Browser => PREFIX,
            Kind::Helper => LINK_PREFIX,
        }
    }
    pub fn label(self) -> &'static [u8] {
        match self {
            Kind::Browser => LABEL,
            Kind::Helper => LINK_LABEL,
        }
    }
    fn of(ufrag: &str) -> Option<Kind> {
        if ufrag.starts_with(PREFIX) {
            Some(Kind::Browser)
        } else if ufrag.starts_with(LINK_PREFIX) {
            Some(Kind::Helper)
        } else {
            None
        }
    }
}
/// How far the dial time may be from the server's clock (when it is synchronised).
pub const WINDOW: Duration = Duration::from_secs(300);
/// Accepted tags are remembered this long (more than twice the window).
pub const REPLAY_KEEP: Duration = Duration::from_secs(15 * 60);
/// At most this many remembered tags (only accepted dials are remembered,
/// so only gate-key holders fill it).
pub const REPLAY_MAX: usize = 512;
/// Dial attempts with a well-formed username, per source IP and minute.
pub const PER_IP_PER_MIN: usize = 20;
const PER_IP_MAX_ADDRS: usize = 1024;
/// The browser's own ufrag: RFC 8839 allows 4 to 256 ice-chars.
const BROWSER_UFRAG_MAX: usize = 256;

/// The parts of a server ufrag.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Parts {
    pub fingerprint: [u8; 32],
    pub t: u32,
    pub tag: [u8; TAG_LEN],
}

/// Parse a browser's server ufrag; `None` when it is not one (wrong prefix, length,
/// characters, or non-canonical base64).
#[cfg_attr(not(test), allow(dead_code))] // tests and docs/remote.md
pub fn parse(ufrag: &str) -> Option<Parts> {
    parse_kind(Kind::Browser, ufrag)
}

/// [`parse`] for either kind.
pub fn parse_kind(kind: Kind, ufrag: &str) -> Option<Parts> {
    if ufrag.len() != UFRAG_LEN || !ufrag.starts_with(kind.prefix()) {
        return None;
    }
    let b = ufrag.as_bytes();
    if b[47] != b'+' || b[56] != b'+' {
        return None;
    }
    let fp = b64_decode(&ufrag[4..47])?;
    let th = &ufrag[48..56];
    if !th
        .bytes()
        .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c))
    {
        return None;
    }
    let t = u32::from_str_radix(th, 16).ok()?;
    let tag = b64_decode(&ufrag[57..])?;
    Some(Parts {
        fingerprint: fp.try_into().ok()?,
        t,
        tag: tag.try_into().ok()?,
    })
}

/// The tag's message M (its label depends on the kind).
pub fn message_kind(kind: Kind, fingerprint: &[u8; 32], t: u32, browser_ufrag: &str) -> Vec<u8> {
    let label = kind.label();
    let mut m = Vec::with_capacity(label.len() + 1 + 32 + 4 + browser_ufrag.len());
    m.extend_from_slice(label);
    m.push(0);
    m.extend_from_slice(fingerprint);
    m.extend_from_slice(&t.to_be_bytes());
    m.extend_from_slice(browser_ufrag.as_bytes());
    m
}

#[cfg_attr(not(test), allow(dead_code))] // the browser's side; tests and docs/remote.md
pub fn tag(gate_key: &[u8], fingerprint: &[u8; 32], t: u32, browser_ufrag: &str) -> [u8; TAG_LEN] {
    tag_kind(Kind::Browser, gate_key, fingerprint, t, browser_ufrag)
}

/// The tag of either kind (`key`: the gate key or the link secret).
pub fn tag_kind(
    kind: Kind,
    key: &[u8],
    fingerprint: &[u8; 32],
    t: u32,
    ufrag: &str,
) -> [u8; TAG_LEN] {
    let k = hmac::Key::new(hmac::HMAC_SHA256, key);
    let full = hmac::sign(&k, &message_kind(kind, fingerprint, t, ufrag));
    let mut out = [0u8; TAG_LEN];
    out.copy_from_slice(&full.as_ref()[..TAG_LEN]);
    out
}

/// Build the server ufrag (what the browser does; used by tests and the doc).
#[cfg_attr(not(test), allow(dead_code))] // the browser's side; tests and docs/remote.md
pub fn build(gate_key: &[u8], fingerprint: &[u8; 32], t: u32, browser_ufrag: &str) -> String {
    build_kind(Kind::Browser, gate_key, fingerprint, t, browser_ufrag)
}

/// Build the server ufrag of either kind (the helper's dialer uses [`Kind::Helper`]).
pub fn build_kind(kind: Kind, key: &[u8], fingerprint: &[u8; 32], t: u32, ufrag: &str) -> String {
    let g = tag_kind(kind, key, fingerprint, t, ufrag);
    format!(
        "{}{}+{t:08x}+{}",
        kind.prefix(),
        b64(fingerprint, false),
        b64(&g, false)
    )
}

fn is_ice_char(c: u8) -> bool {
    c.is_ascii_alphanumeric() || c == b'+' || c == b'/'
}

/// Whether the system clock is synchronised (NTP): `Some(false)` while the
/// kernel reports it unsynchronised (`adjtimex` status `STA_UNSYNC`, as on a
/// Pi without an RTC before NTP has set the time), `None` if unknown.
pub fn clock_synchronized() -> Option<bool> {
    // SAFETY: adjtimex with modes = 0 only reads; `tx` is a valid, zeroed struct.
    let mut tx: libc::timex = unsafe { std::mem::zeroed() };
    let r = unsafe { libc::adjtimex(&mut tx) };
    if r < 0 {
        return None;
    }
    Some(r != libc::TIME_ERROR && tx.status & libc::STA_UNSYNC == 0)
}

/// A dial that passed the gate.
#[derive(Debug, Clone)]
pub struct Dial {
    pub kind: Kind,
    /// The server ufrag (also the server's ICE password).
    pub local_ufrag: String,
    /// The browser's ufrag, from the USERNAME attribute.
    pub browser_ufrag: String,
    /// SHA-256 of the browser's DTLS certificate.
    pub fingerprint: [u8; 32],
    pub tag: [u8; TAG_LEN],
    /// The dial time was not checked (clock not synchronised, or a helper's dial).
    pub time_unchecked: bool,
}

/// Why a dial was dropped (counted, logged once a minute; never answered).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Drop {
    /// Not ours: not a binding request with our prefix. Not counted.
    NotDial,
    Malformed,
    RateLimited,
    BadTag,
    Stale,
    Replay,
    /// Passed the gate, but the tunnel limits were full.
    Busy,
}

impl Drop {
    pub fn as_str(self) -> &'static str {
        match self {
            Drop::NotDial => "not a dial",
            Drop::Malformed => "malformed",
            Drop::RateLimited => "rate limited",
            Drop::BadTag => "bad tag",
            Drop::Stale => "time out of window",
            Drop::Replay => "replay",
            Drop::Busy => "busy",
        }
    }
}

/// Wall clock and its synchronisation, replaceable in tests.
pub trait Clock: Send {
    /// Unix seconds.
    fn unix(&self) -> u64;
    /// Unix milliseconds.
    fn unix_ms(&self) -> u64 {
        self.unix() * 1000
    }
    /// Whether the time can be trusted; `None` (unknown) counts as yes.
    fn synchronized(&self) -> Option<bool>;
}

pub struct SystemClock;
impl Clock for SystemClock {
    fn unix(&self) -> u64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0)
    }
    fn unix_ms(&self) -> u64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0)
    }
    fn synchronized(&self) -> Option<bool> {
        clock_synchronized()
    }
}

pub struct Gate {
    key: hmac::Key,
    /// Browser dials are admitted (remote access is on).
    browsers: bool,
    /// The link secret: helper dials are admitted (`link.accept`).
    link: Option<hmac::Key>,
    clock: Box<dyn Clock>,
    seen: HashSet<[u8; TAG_LEN]>,
    seen_order: VecDeque<([u8; TAG_LEN], Instant)>,
    per_ip: HashMap<IpAddr, VecDeque<Instant>>,
    /// Drops by reason since the last [`Gate::take_drops`].
    drops: HashMap<Drop, u64>,
    /// Logged that the clock is unsynchronised (once per change).
    unsync_logged: bool,
}

impl Gate {
    pub fn new(gate_key: &[u8], clock: Box<dyn Clock>) -> Self {
        Self {
            key: hmac::Key::new(hmac::HMAC_SHA256, gate_key),
            browsers: true,
            link: None,
            clock,
            seen: HashSet::new(),
            seen_order: VecDeque::new(),
            per_ip: HashMap::new(),
            drops: HashMap::new(),
            unsync_logged: false,
        }
    }

    /// Also admit helper dials tagged with this link secret.
    pub fn with_link(mut self, link_secret: &[u8]) -> Self {
        self.link = Some(hmac::Key::new(hmac::HMAC_SHA256, link_secret));
        self
    }

    /// Admit browser dials or not (remote access on or off). Refused ones are not counted
    /// and not answered, like any foreign packet.
    pub fn set_browsers(&mut self, yes: bool) {
        self.browsers = yes;
    }

    /// Count a drop.
    pub fn dropped(&mut self, why: Drop) {
        if why != Drop::NotDial {
            *self.drops.entry(why).or_default() += 1;
        }
    }

    /// Drop counts since the last call.
    pub fn take_drops(&mut self) -> HashMap<Drop, u64> {
        std::mem::take(&mut self.drops)
    }

    /// Check a STUN USERNAME (`<server ufrag>:<browser ufrag>`) from `src`.
    /// Nothing is remembered: call [`Gate::commit`] once the dial is admitted
    /// (a dial refused for capacity is retransmitted by the browser with the
    /// same username and must not then count as a replay).
    pub fn check(&mut self, username: &str, src: IpAddr, now: Instant) -> Result<Dial, Drop> {
        let r = self.check_inner(username, src, now);
        if let Err(d) = r {
            self.dropped(d);
        }
        r
    }

    fn check_inner(&mut self, username: &str, src: IpAddr, now: Instant) -> Result<Dial, Drop> {
        let (local, browser) = username.split_once(':').ok_or(Drop::NotDial)?;
        let kind = Kind::of(local).ok_or(Drop::NotDial)?;
        let key = match kind {
            Kind::Browser if self.browsers => &self.key,
            Kind::Helper => self.link.as_ref().ok_or(Drop::NotDial)?,
            Kind::Browser => return Err(Drop::NotDial),
        };
        let parts = parse_kind(kind, local).ok_or(Drop::Malformed)?;
        if browser.len() < 4
            || browser.len() > BROWSER_UFRAG_MAX
            || !browser.bytes().all(is_ice_char)
        {
            return Err(Drop::Malformed);
        }
        let want = hmac::sign(
            key,
            &message_kind(kind, &parts.fingerprint, parts.t, browser),
        );
        self.rate(src, now)?;
        if constant_time::verify_slices_are_equal(&want.as_ref()[..TAG_LEN], &parts.tag).is_err() {
            return Err(Drop::BadTag);
        }
        // A helper may have no clock (a Pi without RTC dials before NTP): its time is not
        // checked. A replay still cannot finish DTLS without the helper's private key.
        let synced = kind == Kind::Browser && self.clock.synchronized() != Some(false);
        if synced {
            self.unsync_logged = false;
            let now_s = self.clock.unix() as i64;
            if (now_s - i64::from(parts.t)).unsigned_abs() > WINDOW.as_secs() {
                return Err(Drop::Stale);
            }
        } else if kind == Kind::Browser && !self.unsync_logged {
            self.unsync_logged = true;
            tracing::warn!(
                "remote: system clock not synchronised (no NTP yet): dial times are not checked, \
                 only replays are refused"
            );
        }
        self.prune(now);
        if self.seen.contains(&parts.tag) {
            return Err(Drop::Replay);
        }
        Ok(Dial {
            kind,
            local_ufrag: local.to_owned(),
            browser_ufrag: browser.to_owned(),
            fingerprint: parts.fingerprint,
            tag: parts.tag,
            time_unchecked: !synced,
        })
    }

    /// Remember an admitted dial's tag: the same username is refused from now on
    /// (once its tunnel is gone; while it lives, its packets go to the tunnel).
    pub fn commit(&mut self, d: &Dial, now: Instant) {
        if self.seen.insert(d.tag) {
            self.seen_order.push_back((d.tag, now));
        }
        while self.seen_order.len() > REPLAY_MAX {
            if let Some((t, _)) = self.seen_order.pop_front() {
                self.seen.remove(&t);
            }
        }
    }

    fn prune(&mut self, now: Instant) {
        while let Some((t, at)) = self.seen_order.front() {
            if now.saturating_duration_since(*at) < REPLAY_KEEP {
                break;
            }
            self.seen.remove(t);
            self.seen_order.pop_front();
        }
    }

    fn rate(&mut self, ip: IpAddr, now: Instant) -> Result<(), Drop> {
        let minute = Duration::from_secs(60);
        if self.per_ip.len() >= PER_IP_MAX_ADDRS && !self.per_ip.contains_key(&ip) {
            self.per_ip.retain(|_, v| {
                v.back()
                    .is_some_and(|t| now.saturating_duration_since(*t) < minute)
            });
            if self.per_ip.len() >= PER_IP_MAX_ADDRS {
                return Err(Drop::RateLimited);
            }
        }
        let q = self.per_ip.entry(ip).or_default();
        while q
            .front()
            .is_some_and(|t| now.saturating_duration_since(*t) >= minute)
        {
            q.pop_front();
        }
        if q.len() >= PER_IP_PER_MIN {
            return Err(Drop::RateLimited);
        }
        q.push_back(now);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
    use std::sync::Arc;

    #[derive(Clone)]
    struct FakeClock(Arc<(AtomicU64, AtomicBool)>);
    impl Clock for FakeClock {
        fn unix(&self) -> u64 {
            self.0 .0.load(Ordering::Relaxed)
        }
        fn synchronized(&self) -> Option<bool> {
            Some(self.0 .1.load(Ordering::Relaxed))
        }
    }

    const KEY: [u8; 32] = [7; 32];
    const NOW: u64 = 1_800_000_000;

    fn gate() -> (Gate, FakeClock) {
        let c = FakeClock(Arc::new((AtomicU64::new(NOW), AtomicBool::new(true))));
        (Gate::new(&KEY, Box::new(c.clone())), c)
    }

    fn fp() -> [u8; 32] {
        std::array::from_fn(|i| (i * 13) as u8)
    }

    fn user(t: u64, browser: &str) -> String {
        format!("{}:{browser}", build(&KEY, &fp(), t as u32, browser))
    }

    fn ip() -> IpAddr {
        "203.0.113.5".parse().unwrap()
    }

    #[test]
    fn ufrag_layout() {
        let u = build(&KEY, &fp(), 0x1234abcd, "abcd");
        assert_eq!(u.len(), UFRAG_LEN);
        assert!(u.starts_with("uk1+"));
        assert_eq!(&u[48..56], "1234abcd");
        assert!(u.bytes().all(is_ice_char), "only ice-chars: {u}");
        let p = parse(&u).unwrap();
        assert_eq!(p.fingerprint, fp());
        assert_eq!(p.t, 0x1234abcd);
        assert_eq!(p.tag, tag(&KEY, &fp(), 0x1234abcd, "abcd"));
    }

    #[test]
    fn parse_rejects_variants() {
        let u = build(&KEY, &fp(), 5, "abcd");
        assert!(parse(&u[..78]).is_none());
        assert!(parse(&format!("uk2{}", &u[3..])).is_none());
        assert!(parse(&u.replace("+00000005+", "+0000000G+")).is_none());
        assert!(
            parse(&u.replace("+00000005+", "+0000000A+")).is_none(),
            "uppercase hex"
        );
        let mut b = u.clone().into_bytes();
        b[47] = b'/';
        assert!(parse(std::str::from_utf8(&b).unwrap()).is_none());
    }

    #[test]
    fn accepts_a_good_dial_once() {
        let (mut g, _) = gate();
        let now = Instant::now();
        let u = user(NOW, "Ab3/");
        let d = g.check(&u, ip(), now).expect("passes");
        assert_eq!(d.browser_ufrag, "Ab3/");
        assert_eq!(d.fingerprint, fp());
        assert!(!d.time_unchecked);
        // Not yet committed: a retransmission passes again.
        assert!(g.check(&u, ip(), now).is_ok());
        g.commit(&d, now);
        assert_eq!(g.check(&u, ip(), now).unwrap_err(), Drop::Replay);
    }

    #[test]
    fn bad_tag_wrong_key_or_changed_fields() {
        let (mut g, _) = gate();
        let now = Instant::now();
        let other = format!("{}:abcd", build(&[8; 32], &fp(), NOW as u32, "abcd"));
        assert_eq!(g.check(&other, ip(), now).unwrap_err(), Drop::BadTag);
        // The tag covers the browser ufrag.
        let u = build(&KEY, &fp(), NOW as u32, "abcd");
        assert_eq!(
            g.check(&format!("{u}:abce"), ip(), now).unwrap_err(),
            Drop::BadTag
        );
        // ... and the fingerprint.
        let mut fp2 = fp();
        fp2[0] ^= 1;
        let swapped = format!("uk1+{}{}", b64(&fp2, false), &u[47..]);
        assert_eq!(
            g.check(&format!("{swapped}:abcd"), ip(), now).unwrap_err(),
            Drop::BadTag
        );
        assert_eq!(g.take_drops()[&Drop::BadTag], 3);
    }

    #[test]
    fn not_ours_and_malformed() {
        let (mut g, _) = gate();
        let now = Instant::now();
        assert_eq!(g.check("abcd:efgh", ip(), now).unwrap_err(), Drop::NotDial);
        assert_eq!(g.check("nocolon", ip(), now).unwrap_err(), Drop::NotDial);
        assert_eq!(
            g.check("uk1+zz:abcd", ip(), now).unwrap_err(),
            Drop::Malformed
        );
        let u = build(&KEY, &fp(), NOW as u32, "ab");
        assert_eq!(
            g.check(&format!("{u}:ab"), ip(), now).unwrap_err(),
            Drop::Malformed,
            "browser ufrag shorter than 4"
        );
        let u = build(&KEY, &fp(), NOW as u32, "ab-d");
        assert_eq!(
            g.check(&format!("{u}:ab-d"), ip(), now).unwrap_err(),
            Drop::Malformed
        );
        let drops = g.take_drops();
        assert!(
            !drops.contains_key(&Drop::NotDial),
            "foreign traffic is not counted"
        );
    }

    #[test]
    fn time_window_when_synchronised() {
        let (mut g, c) = gate();
        let now = Instant::now();
        let w = WINDOW.as_secs();
        assert!(g.check(&user(NOW - w, "abcd"), ip(), now).is_ok());
        assert!(g.check(&user(NOW + w, "abcd"), ip(), now).is_ok());
        assert_eq!(
            g.check(&user(NOW - w - 1, "abcd"), ip(), now).unwrap_err(),
            Drop::Stale
        );
        assert_eq!(
            g.check(&user(NOW + w + 1, "abcd"), ip(), now).unwrap_err(),
            Drop::Stale
        );
        // The Pi boots at a fixed old date before NTP: unsynchronised, so the
        // time is not checked, only replays.
        c.0 .0.store(1_735_689_600, Ordering::Relaxed);
        c.0 .1.store(false, Ordering::Relaxed);
        let u = user(NOW, "wxyz");
        let d = g.check(&u, ip(), now).expect("time not checked");
        assert!(d.time_unchecked);
        g.commit(&d, now);
        assert_eq!(g.check(&u, ip(), now).unwrap_err(), Drop::Replay);
    }

    #[test]
    fn replay_cache_is_bounded_and_expires() {
        let (mut g, c) = gate();
        c.0 .1.store(false, Ordering::Relaxed);
        let t0 = Instant::now();
        let first = user(NOW, "aaaa");
        let d = g.check(&first, ip(), t0).unwrap();
        g.commit(&d, t0);
        let t1 = t0 + REPLAY_KEEP + Duration::from_secs(1);
        assert!(g.check(&first, ip(), t1).is_ok(), "expired from the cache");
        let mut gb = gate().0;
        for i in 0..=REPLAY_MAX {
            let u = user(NOW, &format!("b{i:05}"));
            let ipi = IpAddr::from([10, 0, (i / 256) as u8, (i % 256) as u8]);
            let d = gb.check(&u, ipi, t0).unwrap();
            gb.commit(&d, t0);
        }
        assert_eq!(gb.seen.len(), REPLAY_MAX);
        assert!(
            gb.check(&user(NOW, "b00000"), "10.9.9.9".parse().unwrap(), t0)
                .is_ok(),
            "oldest evicted"
        );
    }

    #[test]
    fn per_ip_rate() {
        let (mut g, _) = gate();
        let now = Instant::now();
        for i in 0..PER_IP_PER_MIN {
            assert!(g.check(&user(NOW, &format!("r{i:04}")), ip(), now).is_ok());
        }
        assert_eq!(
            g.check(&user(NOW, "zzzz"), ip(), now).unwrap_err(),
            Drop::RateLimited
        );
        // Another address is not affected; the first recovers after a minute.
        assert!(g
            .check(&user(NOW, "zzzz"), "198.51.100.1".parse().unwrap(), now)
            .is_ok());
        assert!(g
            .check(&user(NOW, "zzzz"), ip(), now + Duration::from_secs(60))
            .is_ok());
    }

    const LINK: [u8; 32] = [9; 32];

    fn helper_user(t: u32, ufrag: &str) -> String {
        format!(
            "{}:{ufrag}",
            build_kind(Kind::Helper, &LINK, &fp(), t, ufrag)
        )
    }

    #[test]
    fn helper_dials_need_the_link_secret_and_the_other_way_round() {
        let (g, _) = gate();
        let mut g = g.with_link(&LINK);
        let now = Instant::now();
        let u = helper_user(NOW as u32, "hlp1");
        assert!(u.starts_with("ul1+"));
        let d = g.check(&u, ip(), now).expect("helper dial passes");
        assert_eq!(d.kind, Kind::Helper);
        // A browser dial is still a browser dial.
        assert_eq!(
            g.check(&user(NOW, "brw1"), ip(), now).unwrap().kind,
            Kind::Browser
        );
        // The gate key cannot make a helper dial ...
        let forged = format!(
            "{}:hlp2",
            build_kind(Kind::Helper, &KEY, &fp(), NOW as u32, "hlp2")
        );
        assert_eq!(g.check(&forged, ip(), now).unwrap_err(), Drop::BadTag);
        // ... nor the link secret a browser dial.
        let forged = format!(
            "{}:brw2",
            build_kind(Kind::Browser, &LINK, &fp(), NOW as u32, "brw2")
        );
        assert_eq!(g.check(&forged, ip(), now).unwrap_err(), Drop::BadTag);
        // The labels differ: the same key and fields give another tag.
        assert_ne!(
            tag_kind(Kind::Helper, &LINK, &fp(), 1, "abcd"),
            tag_kind(Kind::Browser, &LINK, &fp(), 1, "abcd")
        );
    }

    #[test]
    fn helper_dials_are_dropped_silently_without_link_accept() {
        let (mut g, _) = gate();
        let now = Instant::now();
        assert_eq!(
            g.check(&helper_user(NOW as u32, "hlp1"), ip(), now)
                .unwrap_err(),
            Drop::NotDial
        );
        assert!(
            g.take_drops().is_empty(),
            "not counted, like foreign traffic"
        );
    }

    #[test]
    fn browsers_off_helpers_on() {
        let (g, _) = gate();
        let mut g = g.with_link(&LINK);
        g.set_browsers(false);
        let now = Instant::now();
        assert_eq!(
            g.check(&user(NOW, "brw1"), ip(), now).unwrap_err(),
            Drop::NotDial
        );
        assert!(g.check(&helper_user(NOW as u32, "hlp1"), ip(), now).is_ok());
        g.set_browsers(true);
        assert!(g.check(&user(NOW, "brw1"), ip(), now).is_ok());
    }

    #[test]
    fn helper_dial_from_1970_passes_once() {
        // The helper has no RTC: its clock starts at 0. The primary's clock is synchronised.
        let (g, _) = gate();
        let mut g = g.with_link(&LINK);
        let now = Instant::now();
        let u = helper_user(12, "hlp1");
        let d = g
            .check(&u, ip(), now)
            .expect("time not checked for helpers");
        assert!(d.time_unchecked);
        g.commit(&d, now);
        assert_eq!(g.check(&u, ip(), now).unwrap_err(), Drop::Replay);
        // The per-IP rate still applies.
        for i in 1..PER_IP_PER_MIN {
            let _ = g.check(&helper_user(12, &format!("h{i:04}")), ip(), now);
        }
        assert_eq!(
            g.check(&helper_user(12, "last"), ip(), now).unwrap_err(),
            Drop::RateLimited
        );
    }

    #[test]
    fn clock_query_works_here() {
        // Whatever the host's state, the syscall answers.
        assert!(clock_synchronized().is_some());
    }
}
