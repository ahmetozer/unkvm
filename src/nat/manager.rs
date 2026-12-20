// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Ahmet OZER

//! The loop that keeps the router's port open and the public address known.
//!
//! Measures (see docs/nat.md for the full list): the same external
//! port is asked for every time; renewal at half the lease; a periodic check that the router
//! still holds the entry; a lost mapping is made again at once, for the port it had; a changed
//! network drops the mapping and asks the new router first; refused requests are retried; STUN
//! runs from the WebRTC socket, last-good server first; the router's mapping is removed on a
//! clean stop.

use super::net::Target;
use super::router::{self, Check, Mapping, Method, OpenResult, Proto, Renewed, Wish};
use super::stun::{self, Seen, StunLink};
use super::{derive, MappingInfo, Mode, NatConfig, NatHandle, NatStatus, StunInfo};
use std::collections::HashMap;
use std::net::SocketAddr;
use std::time::Duration;
use tokio::sync::{oneshot, watch};
use tokio::task::JoinHandle;
use tokio::time::Instant;

/// Everything the loop needs from the outside, so tests can replace it.
#[allow(async_fn_in_trait)]
pub trait Backend {
    async fn find_target(&mut self) -> Option<Target>;
    async fn open(&mut self, t: &Target, wishes: &[Wish]) -> OpenResult;
    async fn renew(&mut self, t: &Target, m: &mut Mapping) -> Renewed;
    async fn check(&mut self, t: &Target, m: &mut Mapping) -> Check;
    async fn close(&mut self, t: &Target, m: &Mapping) -> bool;
    async fn stun(&mut self) -> Result<Seen, String>;
    /// How each STUN server name was resolved at the last [`Backend::stun`], one line each.
    fn stun_names(&self) -> Vec<String> {
        Vec::new()
    }
    /// Does STUN leave from the WebRTC socket?
    fn stun_shared(&self) -> bool;
    /// Ask STUN servers next that were not asked before now (a new path through the routers).
    fn fresh_stun_path(&mut self) {}
}

#[derive(Debug, Clone)]
pub struct Params {
    pub udp_port: u16,
    /// 0: no ICE-TCP port.
    pub tcp_port: u16,
    pub port_mapping: bool,
    pub stun: bool,
    pub lease_secs: u32,
    pub stun_every: Duration,
    pub check_every: Duration,
    pub retry_max: Duration,
    /// How often the default gateway and LAN address are looked at again.
    pub net_every: Duration,
    pub release_on_exit: bool,
    pub stop_cap: Duration,
}

impl Params {
    pub fn from_config(c: &NatConfig, udp_port: u16, tcp_port: u16) -> Self {
        Self {
            udp_port,
            tcp_port,
            port_mapping: c.port_mapping == Mode::Auto,
            stun: c.stun == Mode::Auto,
            lease_secs: c.lease_secs,
            stun_every: Duration::from_secs(c.stun_interval_secs.max(1)),
            check_every: Duration::from_secs(c.check_interval_secs.max(1)),
            retry_max: Duration::from_secs(c.retry_secs.max(1)),
            net_every: Duration::from_secs(15),
            release_on_exit: c.release_on_exit,
            stop_cap: Duration::from_secs(3),
        }
    }
}

/// Wait before the n-th retry after a refusal: 30 s, 60 s, 120 s ... up to `max`.
pub fn backoff(fails: u32, max: Duration) -> Duration {
    Duration::from_secs(30u64.saturating_mul(1u64 << fails.saturating_sub(1).min(16))).min(max)
}

/// Renewals that fail this often in a row mean the mapping is gone: it is made again.
const RENEW_TRIES: u32 = 3;

pub struct Manager<B> {
    p: Params,
    b: B,
    tx: watch::Sender<NatStatus>,
    target: Option<Target>,
    mappings: Vec<Mapping>,
    /// The external port to ask for, per protocol: the internal port at first, then what the router gave.
    preferred: HashMap<Proto, u16>,
    expires: HashMap<Proto, u64>,
    net_at: Instant,
    open_at: Instant,
    renew_at: Option<Instant>,
    check_at: Option<Instant>,
    stun_at: Instant,
    open_fails: u32,
    renew_fails: u32,
    seen: Option<Seen>,
    /// The binding in `seen` was made while no forward existed.
    born_unmapped: bool,
    /// STUN was moved to a fresh path after the forward was made; the next answer is a binding
    /// made through the forward.
    rebinding: bool,
    st: NatStatus,
}

fn unix_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

impl<B: Backend> Manager<B> {
    pub fn new(p: Params, b: B, tx: watch::Sender<NatStatus>) -> Self {
        let now = Instant::now();
        let mut preferred = HashMap::new();
        preferred.insert(Proto::Udp, p.udp_port);
        preferred.insert(Proto::Tcp, p.tcp_port);
        let st = NatStatus {
            enabled: true,
            state: "starting".into(),
            mapping_state: if p.port_mapping { "asking" } else { "off" }.into(),
            stun_shared_socket: b.stun_shared(),
            ..NatStatus::default()
        };
        let mut m = Self {
            p,
            b,
            tx,
            target: None,
            mappings: Vec::new(),
            preferred,
            expires: HashMap::new(),
            net_at: now,
            open_at: now,
            renew_at: None,
            check_at: None,
            stun_at: now,
            open_fails: 0,
            renew_fails: 0,
            seen: None,
            born_unmapped: false,
            rebinding: false,
            st,
        };
        m.publish();
        m
    }

    fn wishes(&self) -> Vec<Wish> {
        let mut v = vec![Wish {
            proto: Proto::Udp,
            internal_port: self.p.udp_port,
            external_port: self.preferred[&Proto::Udp],
            lease_secs: self.p.lease_secs,
        }];
        if self.p.tcp_port != 0 {
            v.push(Wish {
                proto: Proto::Tcp,
                internal_port: self.p.tcp_port,
                external_port: self.preferred[&Proto::Tcp],
                lease_secs: self.p.lease_secs,
            });
        }
        v
    }

    /// Forget the mappings (they are gone, or belong to another network) and ask again now.
    fn lose(&mut self, why: &str) {
        tracing::warn!("nat: router mapping lost: {why}");
        for m in &self.mappings {
            // the port the router had given is asked for again
            self.preferred.insert(m.proto, m.external_port);
        }
        self.mappings.clear();
        self.renew_at = None;
        self.check_at = None;
        self.open_at = Instant::now();
        self.st.mapping_losses += 1;
        self.st.mapping_state = "lost".into();
        self.st.last_error = Some(format!("router mapping lost: {why}"));
    }

    fn half_lease(m: &Mapping) -> Duration {
        Duration::from_secs(u64::from(m.lease_secs.max(2)) / 2)
    }

    fn schedule_renew(&mut self, now: Instant) {
        let next = self
            .mappings
            .iter()
            .filter(|m| !m.permanent)
            .map(Self::half_lease)
            .min();
        self.renew_at = next.map(|d| now + d);
        let exp = unix_now();
        for m in &self.mappings {
            if m.permanent {
                self.expires.remove(&m.proto);
            } else {
                self.expires.insert(m.proto, exp + u64::from(m.lease_secs));
            }
        }
    }

    pub async fn step(&mut self) {
        let now = Instant::now();
        if self.p.port_mapping {
            self.step_router(now).await;
        }
        if self.p.stun && Instant::now() >= self.stun_at {
            self.stun_at = Instant::now() + self.p.stun_every;
            let r = self.b.stun().await;
            self.st.stun_resolve = self.b.stun_names();
            match r {
                Ok(s) => {
                    let new_binding = self.seen.as_ref().map(|o| o.addr) != Some(s.addr);
                    if self.rebinding {
                        self.rebinding = false;
                        self.born_unmapped = false;
                        if new_binding {
                            tracing::info!(
                                "nat: STUN through the forward sees another binding: {}",
                                s.addr
                            );
                        }
                    } else if new_binding {
                        self.born_unmapped = self.p.port_mapping && self.mappings.is_empty();
                    }
                    self.seen = Some(s);
                    if self
                        .st
                        .last_error
                        .as_deref()
                        .is_some_and(|e| e.starts_with("STUN"))
                    {
                        self.st.last_error = None;
                    }
                }
                Err(e) => self.st.last_error = Some(format!("STUN: {e}")),
            }
        }
        self.st.state = "running".into();
        self.publish();
    }

    async fn step_router(&mut self, now: Instant) {
        if now >= self.net_at {
            self.net_at = now + self.p.net_every;
            if let Some(t) = self.b.find_target().await {
                if self.target.as_ref().map(|o| (&o.how, o.net_key()))
                    != Some((&t.how, t.net_key()))
                {
                    tracing::info!(
                        "nat: gateway {} (this device {}), found by {}",
                        t.gateway,
                        t.lan_ip,
                        t.how
                    );
                }
                let changed = self
                    .target
                    .as_ref()
                    .is_some_and(|o| o.net_key() != t.net_key());
                if changed {
                    tracing::info!(
                        "nat: the network changed ({} -> {}): the old router's mapping is dropped",
                        self.target
                            .as_ref()
                            .map_or_else(String::new, |o| o.gateway.to_string()),
                        t.gateway
                    );
                    // the old router is not reachable: nothing to remove there
                    self.mappings.clear();
                    self.renew_at = None;
                    self.check_at = None;
                    self.preferred.insert(Proto::Udp, self.p.udp_port);
                    self.preferred.insert(Proto::Tcp, self.p.tcp_port);
                    self.open_at = now;
                    self.open_fails = 0;
                    self.stun_at = now;
                }
                self.target = Some(t);
            }
        }
        let Some(t) = self.target.clone() else {
            if self.mappings.is_empty() && now >= self.open_at {
                self.open_fails += 1;
                self.open_at =
                    now + backoff(self.open_fails, self.p.retry_max).min(Duration::from_secs(60));
                self.net_at = now;
                self.st.mapping_state = "no gateway".into();
                self.st.last_error = Some(
                    "no gateway found (no default route with a gateway in any routing table)"
                        .into(),
                );
            }
            return;
        };
        self.st.gateway = Some(t.gateway.to_string());
        self.st.gateway_found_by = Some(t.how.clone()).filter(|h| !h.is_empty());
        self.st.lan_ip = Some(t.lan_ip.to_string());

        if self.mappings.is_empty() {
            if now < self.open_at {
                return;
            }
            let wishes = self.wishes();
            if self.st.mapping_state.is_empty() || self.st.mapping_state == "no gateway" {
                self.st.mapping_state = "asking".into();
            }
            match self.b.open(&t, &wishes).await {
                Ok(ms) => {
                    let now = Instant::now();
                    for m in &ms {
                        self.preferred.insert(m.proto, m.external_port);
                        if m.external_port != m.internal_port {
                            tracing::warn!(
                                "nat: the router gave {} port {} for {}",
                                m.proto.as_str(),
                                m.external_port,
                                m.internal_port
                            );
                        }
                    }
                    tracing::info!(
                        "nat: router port open by {}: {} to {}",
                        ms[0].method.as_str(),
                        ms.iter()
                            .map(|m| format!("{} {}", m.proto.as_str(), m.external_port))
                            .collect::<Vec<_>>()
                            .join(", "),
                        t.lan_ip
                    );
                    self.mappings = ms;
                    self.st.mapping_state = "active".into();
                    self.st.last_renew_unix = Some(unix_now());
                    if self.born_unmapped && self.seen.is_some() {
                        // The outer binding was made before the forward existed: behind double
                        // NAT callers may not get in through it. A server not asked before makes
                        // a new binding, through the forward this time.
                        tracing::info!(
                            "nat: the STUN binding predates the router port: asking a fresh STUN server"
                        );
                        self.b.fresh_stun_path();
                        self.rebinding = true;
                    }
                    self.open_fails = 0;
                    self.renew_fails = 0;
                    self.check_at = Some(now + self.p.check_every);
                    self.schedule_renew(now);
                    // a binding made before the forward may not be dialable: look at the address again
                    self.stun_at = now;
                    if !self
                        .st
                        .last_error
                        .as_deref()
                        .is_some_and(|e| e.starts_with("STUN"))
                    {
                        self.st.last_error = None;
                    }
                }
                Err(e) => {
                    self.open_fails += 1;
                    self.st.mapping_state = "refused".into();
                    self.open_at = Instant::now() + backoff(self.open_fails, self.p.retry_max);
                    tracing::info!("nat: the router did not open the port: {e}");
                    self.st.last_error = Some(if e.is_empty() {
                        "the router did not answer UPnP, NAT-PMP or PCP".into()
                    } else {
                        format!("the router refused: {e}")
                    });
                }
            }
            return;
        }

        if self.renew_at.is_some_and(|r| now >= r) {
            let mut failed = None;
            for i in 0..self.mappings.len() {
                if self.mappings[i].permanent {
                    continue;
                }
                let mut m = self.mappings[i].clone();
                match self.b.renew(&t, &mut m).await {
                    Renewed::Ok => {}
                    Renewed::OkAfterReset => {
                        tracing::info!("nat: the router restarted; the mapping was made again")
                    }
                    Renewed::Failed(e) => failed = Some(e),
                }
                self.mappings[i] = m;
            }
            match failed {
                None => {
                    self.renew_fails = 0;
                    self.st.last_renew_unix = Some(unix_now());
                    self.schedule_renew(Instant::now());
                }
                Some(e) => {
                    self.renew_fails += 1;
                    if self.renew_fails >= RENEW_TRIES {
                        self.lose(&format!("renewal failed: {e}"));
                        return;
                    }
                    self.renew_at =
                        Some(Instant::now() + Duration::from_secs(5 << self.renew_fails));
                }
            }
        }

        if self.check_at.is_some_and(|c| Instant::now() >= c) {
            self.check_at = Some(Instant::now() + self.p.check_every);
            for i in 0..self.mappings.len() {
                let mut m = self.mappings[i].clone();
                let mut verdict = self.b.check(&t, &mut m).await;
                if verdict == Check::Unknown {
                    // no answer: asking again for the mapping is the test
                    verdict = match self.b.renew(&t, &mut m).await {
                        Renewed::Failed(e) => {
                            Check::Lost(format!("no answer, renewal failed: {e}"))
                        }
                        _ => Check::Present,
                    };
                }
                self.mappings[i] = m;
                self.st.last_check_unix = Some(unix_now());
                if let Check::Lost(why) = verdict {
                    self.lose(&why);
                    return;
                }
            }
        }
    }

    fn publish(&mut self) {
        let infos: Vec<MappingInfo> = self
            .mappings
            .iter()
            .map(|m| MappingInfo {
                proto: m.proto,
                internal_port: m.internal_port,
                external_port: m.external_port,
                lease_secs: m.lease_secs,
                permanent: m.permanent,
                expires_unix: self.expires.get(&m.proto).copied(),
            })
            .collect();
        let router_ip = self.mappings.iter().find_map(|m| m.external_ip);
        let d = derive(
            &infos,
            router_ip,
            self.seen.as_ref().map(|s| s.addr),
            self.b.stun_shared(),
        );
        let addrs: Vec<String> = d.public_addrs.iter().map(ToString::to_string).collect();
        if !self.st.public_addrs.is_empty() && addrs != self.st.public_addrs && !addrs.is_empty() {
            self.st.address_changes += 1;
            tracing::info!("nat: public address list is now {addrs:?}");
        }
        self.st.method = self.mappings.first().map(|m| m.method);
        self.st.mappings = infos;
        self.st.router_ip = router_ip.map(|i| i.to_string());
        self.st.stun = self.seen.as_ref().map(|s| StunInfo {
            server: s.server.to_string(),
            seen: s.addr.to_string(),
        });
        self.st.public_ip = d.public_ip.map(|i| i.to_string());
        self.st.public_addrs = addrs;
        self.st.cgnat_suspected = d.cgnat;
        self.st.note = d.note;
        self.st.binding_made_before_mapping = self.born_unmapped && self.seen.is_some();
        if !self.p.port_mapping {
            self.st.mapping_state = "off".into();
        }
        self.tx.send_if_modified(|cur| {
            if *cur == self.st {
                false
            } else {
                *cur = self.st.clone();
                true
            }
        });
    }

    pub fn next_deadline(&self) -> Instant {
        let mut d = Instant::now() + Duration::from_secs(3600);
        let mut min = |t: Instant| d = d.min(t);
        if self.p.port_mapping {
            min(self.net_at);
            if self.mappings.is_empty() {
                min(self.open_at);
            }
            if let Some(t) = self.renew_at {
                min(t);
            }
            if let Some(t) = self.check_at {
                min(t);
            }
        }
        if self.p.stun {
            min(self.stun_at);
        }
        d
    }

    /// Run until `stop` fires or its sender is dropped, then release the mapping when asked to.
    pub async fn run(mut self, mut stop: oneshot::Receiver<()>) {
        loop {
            tokio::select! {
                _ = &mut stop => break,
                () = self.step() => {}
            }
            tokio::select! {
                _ = &mut stop => break,
                () = tokio::time::sleep_until(self.next_deadline()) => {}
            }
        }
        self.release().await;
    }

    async fn release(&mut self) {
        if self.p.release_on_exit {
            if let Some(t) = self.target.clone() {
                for m in std::mem::take(&mut self.mappings) {
                    let cap = self.p.stop_cap;
                    match tokio::time::timeout(cap, self.b.close(&t, &m)).await {
                        Ok(true) => tracing::info!(
                            "nat: removed {} port {} from the router",
                            m.proto.as_str(),
                            m.external_port
                        ),
                        _ => tracing::warn!(
                            "nat: could not remove {} port {} from the router",
                            m.proto.as_str(),
                            m.external_port
                        ),
                    }
                }
            }
        }
        self.mappings.clear();
        self.seen = None;
        self.st.state = "off".into();
        self.publish();
    }
}

// ---- the real backend ---------------------------------------------------------------------------

/// Router and STUN as they are on the real network (or on fakes, in tests).
pub struct Live {
    pub link: StunLink,
    pub servers: Vec<(String, u16)>,
    pub find: Box<dyn Fn() -> Option<Target> + Send>,
    pub order: Vec<Method>,
    pub stun_wait: Duration,
    /// Where names are looked up (the process's resolver; a test one in tests).
    pub resolver: &'static crate::resolve::Resolver,
    resolved: HashMap<String, (NameResult, Instant)>,
    names: Vec<String>,
    pinned: Option<SocketAddr>,
    /// Every server address a request went to.
    asked: std::collections::HashSet<SocketAddr>,
    /// Addresses not to ask while others are left (see [`Backend::fresh_stun_path`]).
    avoid: std::collections::HashSet<SocketAddr>,
}

impl Live {
    pub fn new(link: StunLink, servers: Vec<(String, u16)>) -> Self {
        Self {
            link,
            servers,
            find: Box::new(super::net::current_target),
            order: router::ORDER.to_vec(),
            stun_wait: Duration::from_secs(2),
            resolver: crate::resolve::global(),
            resolved: HashMap::new(),
            names: Vec::new(),
            pinned: None,
            asked: std::collections::HashSet::new(),
            avoid: std::collections::HashSet::new(),
        }
    }

    /// IPv4 addresses of the servers. A name found is kept for ten minutes, a name that failed
    /// is tried again after a minute, so STUN does not mean a DNS query each time. Each name's
    /// outcome is in `self.names` (and logged when it changes).
    async fn resolve(&mut self) -> Vec<SocketAddr> {
        let mut out = Vec::new();
        let mut names = Vec::new();
        for (host, port) in self.servers.clone() {
            let key = format!("{host}:{port}");
            let fresh = self.resolved.get(&key).filter(|(r, at)| {
                at.elapsed()
                    < if r.is_ok() {
                        Duration::from_secs(600)
                    } else {
                        Duration::from_secs(60)
                    }
            });
            let r = match fresh {
                Some((r, _)) => r.clone(),
                None => {
                    let r = resolve_server(self.resolver, &host, port).await;
                    let line = name_line(&host, &r);
                    let old = self.resolved.get(&key).map(|(o, _)| name_line(&host, o));
                    if old.as_deref() != Some(line.as_str()) {
                        if r.is_ok() {
                            tracing::info!("nat: STUN server {line}");
                        } else {
                            tracing::warn!("nat: STUN: {line}");
                        }
                    }
                    self.resolved.insert(key, (r.clone(), Instant::now()));
                    r
                }
            };
            if let Ok((a, _)) = &r {
                out.extend(a.iter().copied());
            }
            names.push(name_line(&host, &r));
        }
        self.names = names;
        out
    }
}

/// A STUN server's IPv4 addresses and how they were found, or why there are none.
pub type NameResult = Result<(Vec<SocketAddr>, String), String>;

/// The IPv4 addresses of a STUN server and how they were found, or why there are none.
pub async fn resolve_server(
    resolver: &crate::resolve::Resolver,
    host: &str,
    port: u16,
) -> NameResult {
    let r = resolver.lookup(host, port).await?;
    let v4: Vec<SocketAddr> = r.addrs.into_iter().filter(SocketAddr::is_ipv4).collect();
    if v4.is_empty() {
        return Err(format!("no IPv4 address (via {})", r.via));
    }
    Ok((v4, r.via))
}

/// "name: 192.0.2.1 via ..." or "could not resolve name: why".
pub fn name_line(host: &str, r: &NameResult) -> String {
    match r {
        Ok((a, via)) => format!(
            "{host}: {} via {via}",
            a.iter()
                .map(|a| a.ip().to_string())
                .collect::<Vec<_>>()
                .join(", ")
        ),
        Err(e) => format!("could not resolve {host}: {e}"),
    }
}

/// "no answer from a, b" plus the names that could not be resolved.
pub fn no_answer(asked: &[SocketAddr], names: &[String]) -> String {
    let mut s = format!(
        "no answer from {}",
        asked
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join(", ")
    );
    for n in names.iter().filter(|n| n.starts_with("could not resolve")) {
        s.push_str("; ");
        s.push_str(n);
    }
    s
}

impl Backend for Live {
    async fn find_target(&mut self) -> Option<Target> {
        (self.find)()
    }

    async fn open(&mut self, t: &Target, wishes: &[Wish]) -> OpenResult {
        router::open_all(t, wishes, &self.order).await
    }

    async fn renew(&mut self, t: &Target, m: &mut Mapping) -> Renewed {
        router::renew(t, m).await
    }

    async fn check(&mut self, t: &Target, m: &mut Mapping) -> Check {
        router::check(t, m).await
    }

    async fn close(&mut self, t: &Target, m: &Mapping) -> bool {
        router::close(t, m).await
    }

    /// The server that answered last time first (one packet per round); all of them when it fails.
    async fn stun(&mut self) -> Result<Seen, String> {
        let mut all = self.resolve().await;
        if all.is_empty() {
            return Err(self.names.join("; "));
        }
        let fresh: Vec<SocketAddr> = all
            .iter()
            .filter(|a| !self.avoid.contains(a))
            .copied()
            .collect();
        if !fresh.is_empty() {
            all = fresh;
        }
        if let Some(p) = self.pinned.filter(|p| all.contains(p)) {
            self.asked.insert(p);
            if let Some(s) = self.link.query(&[p], self.stun_wait).await {
                return Ok(s);
            }
        }
        self.asked.extend(all.iter().copied());
        match self.link.query(&all, self.stun_wait).await {
            Some(s) => {
                self.pinned = Some(s.server);
                Ok(s)
            }
            None => {
                // the fresh servers are silent: every server is asked again next round
                self.avoid.clear();
                Err(no_answer(&all, &self.names))
            }
        }
    }

    fn stun_names(&self) -> Vec<String> {
        self.names.clone()
    }

    fn stun_shared(&self) -> bool {
        self.link.shared
    }

    fn fresh_stun_path(&mut self) {
        self.avoid.extend(self.asked.iter().copied());
        self.pinned = None;
    }
}

// ---- service ------------------------------------------------------------------------------------

/// The running module: a status handle and the task behind it.
pub struct NatService {
    #[cfg_attr(not(test), allow(dead_code))] // `NatControl` keeps its own status channel
    handle: NatHandle,
    stop: Option<oneshot::Sender<()>>,
    join: Option<JoinHandle<()>>,
}

impl NatService {
    #[cfg(test)]
    pub fn handle(&self) -> NatHandle {
        self.handle.clone()
    }

    /// Nothing runs (`[nat] enabled = false`): no packet is ever sent.
    pub fn disabled() -> Self {
        Self {
            handle: NatHandle::off(),
            stop: None,
            join: None,
        }
    }

    /// Start the loop. `link`: STUN through the WebRTC socket's seam (`link_from_raw_udp`);
    /// `None` uses a separate socket (public IP only, see docs/nat.md). `public`: where the
    /// addresses found are published for the remote endpoint record.
    #[cfg(test)]
    pub async fn start(
        cfg: &NatConfig,
        udp_port: u16,
        tcp_port: u16,
        link: Option<StunLink>,
        public: Option<crate::remote::public::PublicAddrs>,
    ) -> Self {
        if !cfg.enabled {
            return Self::disabled();
        }
        let (tx, rx) = watch::channel(NatStatus::default());
        if let Some(pubs) = public {
            let mut rx = rx.clone();
            tokio::spawn(async move {
                while rx.changed().await.is_ok() {
                    let st = rx.borrow_and_update().clone();
                    super::apply_public(&pubs, &st);
                }
            });
        }
        Self::start_on(cfg, udp_port, tcp_port, link, tx, None).await
    }

    /// [`NatService::start`] publishing into `tx` (shared across restarts by `NatControl`),
    /// with the default-gateway lookup replaced by `find` when given (tests).
    pub async fn start_on(
        cfg: &NatConfig,
        udp_port: u16,
        tcp_port: u16,
        link: Option<StunLink>,
        tx: watch::Sender<NatStatus>,
        find: Option<super::control::FindFn>,
    ) -> Self {
        if !cfg.enabled {
            return Self::disabled();
        }
        let params = Params::from_config(cfg, udp_port, tcp_port);
        let rx = tx.subscribe();
        let mut servers_err = None;
        let list: Vec<String> = if cfg.stun_servers.is_empty() {
            stun::DEFAULT_SERVERS
                .iter()
                .map(|s| (*s).to_string())
                .collect()
        } else {
            cfg.stun_servers.clone()
        };
        let servers = stun::parse_servers(&list).unwrap_or_else(|e| {
            servers_err = Some(e);
            Vec::new()
        });
        let mut params = params;
        if params.stun && servers.is_empty() {
            params.stun = false;
        }
        let link = match link {
            Some(l) => Some(l),
            None if params.stun => stun::ephemeral_link()
                .await
                .map_err(|e| tracing::warn!("nat: STUN socket: {e}"))
                .ok(),
            None => Some(stun::stun_link().0),
        };
        let Some(link) = link else {
            return Self::disabled();
        };
        let mut live = Live::new(link, servers);
        if let Some(f) = find {
            live.find = Box::new(move || f());
        }
        let mut m = Manager::new(params, live, tx);
        if let Some(e) = servers_err {
            m.st.last_error = Some(format!("STUN off: {e}"));
            m.publish();
        }
        let (stop, stop_rx) = oneshot::channel();
        let join = tokio::spawn(m.run(stop_rx));
        Self {
            handle: NatHandle::new(rx),
            stop: Some(stop),
            join: Some(join),
        }
    }

    /// Stop and (by config) remove the router mapping; waits for it, at most a few seconds.
    pub async fn stop(mut self) {
        if let Some(s) = self.stop.take() {
            let _ = s.send(());
        }
        if let Some(mut j) = self.join.take() {
            // Release takes at most `stop_cap` per mapping; a loop that does not end by then
            // is ended, so nothing is sent after the stop.
            if tokio::time::timeout(Duration::from_secs(10), &mut j)
                .await
                .is_err()
            {
                j.abort();
            }
        }
    }
}
