// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Ahmet OZER

//! Port mapping on the default gateway: UPnP IGD, then NAT-PMP, then PCP (in that order),
//! each with its own open / renew / check / close.

use super::net::Target;
use super::pmp::{epoch_reset, natpmp, pcp, Epoch};
use super::stun::random_bytes;
use super::upnp::{self, Entry, Igd};
use std::net::Ipv4Addr;
use tokio::time::Instant;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize)]
pub enum Proto {
    Udp,
    Tcp,
}

impl Proto {
    pub fn as_str(self) -> &'static str {
        match self {
            Proto::Udp => "udp",
            Proto::Tcp => "tcp",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
pub enum Method {
    #[serde(rename = "upnp")]
    Upnp,
    #[serde(rename = "nat-pmp")]
    NatPmp,
    #[serde(rename = "pcp")]
    Pcp,
}

impl Method {
    pub fn as_str(self) -> &'static str {
        match self {
            Method::Upnp => "upnp",
            Method::NatPmp => "nat-pmp",
            Method::Pcp => "pcp",
        }
    }
}

/// The order they are tried in, and the fallbacks between them.
pub const ORDER: [Method; 3] = [Method::Upnp, Method::NatPmp, Method::Pcp];

/// What to open: the external port wished for is, first of all, the internal port.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Wish {
    pub proto: Proto,
    pub internal_port: u16,
    pub external_port: u16,
    pub lease_secs: u32,
}

#[derive(Debug, Clone)]
pub struct Mapping {
    pub method: Method,
    pub proto: Proto,
    pub internal_port: u16,
    /// What the router gave (kept and reported even when it is not the internal port).
    pub external_port: u16,
    /// The router's own idea of its outer address, when it said.
    pub external_ip: Option<Ipv4Addr>,
    pub lease_secs: u32,
    /// UPnP 725: the router only gives permanent mappings; this program removes it.
    pub permanent: bool,
    pub igd: Option<Igd>,
    pub nonce: [u8; 12],
    pub epoch: Option<Epoch>,
}

pub const DESCRIPTION: &str = "unkvm";

/// A mapping the router answered for, or the reasons it did not.
pub type OpenResult = Result<Vec<Mapping>, String>;

/// How a renewal went.
#[derive(Debug, PartialEq, Eq)]
pub enum Renewed {
    Ok,
    /// The router rebooted (epoch went back) and the renewal made the mapping again.
    OkAfterReset,
    Failed(String),
}

/// Whether the router still holds a mapping.
#[derive(Debug, PartialEq, Eq)]
pub enum Check {
    Present,
    /// Gone, or pointing at another client now.
    Lost(String),
    Unknown,
}

fn new_mapping(method: Method, w: &Wish, external_port: u16, lease: u32) -> Mapping {
    Mapping {
        method,
        proto: w.proto,
        internal_port: w.internal_port,
        external_port,
        external_ip: None,
        lease_secs: lease,
        permanent: false,
        igd: None,
        nonce: random_bytes(),
        epoch: None,
    }
}

/// A port for a router that refused the wished one: one of the high ports, not the wished one.
fn alternative_port(avoid: u16) -> u16 {
    loop {
        let r = u16::from_be_bytes(random_bytes::<2>());
        let p = 40000 + r % 20000;
        if p != avoid {
            return p;
        }
    }
}

/// UPnP error codes where another external port may be accepted:
/// 718 conflict, 724 same values required, 727 wildcard only, 728 no maps available.
fn port_trouble(code: u32) -> bool {
    matches!(code, 718 | 724 | 727 | 728)
}

async fn upnp_open_one(
    t: &Target,
    igd: &Igd,
    w: &Wish,
    ext_ip: Option<Ipv4Addr>,
) -> Result<Mapping, String> {
    let mut port = w.external_port;
    let mut lease = w.lease_secs;
    let mut permanent = false;
    let mut alternatives = 0;
    let mut last = String::new();
    for _ in 0..8 {
        match upnp::add_mapping(
            igd,
            t,
            w.proto,
            w.internal_port,
            port,
            lease,
            super::router::DESCRIPTION,
        )
        .await
        {
            Ok(()) => {
                let mut m = new_mapping(Method::Upnp, w, port, lease);
                m.permanent = permanent;
                m.igd = Some(igd.clone());
                m.external_ip = ext_ip;
                return Ok(m);
            }
            Err(e) => {
                last = e.to_string();
                match e.code {
                    // only permanent leases: ask for one, and remove it ourselves later
                    Some(725) if lease != 0 => {
                        lease = 0;
                        permanent = true;
                    }
                    Some(c) if port_trouble(c) => {
                        // An entry of ours from before (a crash, a restart) is not a conflict.
                        if let Entry::Present {
                            client, internal, ..
                        } = upnp::get_entry(igd, t, w.proto, port).await
                        {
                            if client == t.lan_ip.to_string() && internal == w.internal_port {
                                let mut m = new_mapping(Method::Upnp, w, port, lease);
                                m.permanent = permanent;
                                m.igd = Some(igd.clone());
                                m.external_ip = ext_ip;
                                return Ok(m);
                            }
                        }
                        if alternatives >= 4 {
                            break;
                        }
                        alternatives += 1;
                        port = alternative_port(w.external_port);
                    }
                    _ => break,
                }
            }
        }
    }
    Err(format!("UPnP: {last}"))
}

async fn open_upnp(t: &Target, wishes: &[Wish]) -> OpenResult {
    let igds = upnp::discover(t).await;
    if igds.is_empty() {
        return Err("UPnP: no answer from the gateway".into());
    }
    let mut why = String::new();
    for igd in &igds {
        let ext = upnp::external_ip(igd, t).await;
        let mut out = Vec::new();
        for (i, w) in wishes.iter().enumerate() {
            match upnp_open_one(t, igd, w, ext).await {
                Ok(m) => out.push(m),
                // the first wish (the UDP port) must work; a second one may fail alone
                Err(e) if i == 0 => {
                    why = e;
                    break;
                }
                Err(e) => tracing::warn!("nat: {} port {}: {e}", w.proto.as_str(), w.internal_port),
            }
        }
        if !out.is_empty() {
            return Ok(out);
        }
    }
    Err(why)
}

async fn open_natpmp(t: &Target, wishes: &[Wish]) -> OpenResult {
    let Some(ext) = natpmp::external(t).await else {
        return Err("NAT-PMP: no answer from the gateway".into());
    };
    if ext.result != 0 {
        return Err(format!("NAT-PMP: {}", natpmp::result_text(ext.result)));
    }
    let now = Instant::now();
    let mut out = Vec::new();
    for (i, w) in wishes.iter().enumerate() {
        let a = natpmp::map(t, w.proto, w.internal_port, w.external_port, w.lease_secs).await;
        match a {
            Some(a) if a.result == 0 => {
                let mut m = new_mapping(Method::NatPmp, w, a.external, a.lease);
                m.external_ip = (!ext.ip.is_unspecified()).then_some(ext.ip);
                m.epoch = Some(Epoch {
                    secs: a.epoch,
                    at: now,
                });
                out.push(m);
            }
            other if i == 0 => {
                return Err(match other {
                    Some(a) => format!("NAT-PMP: {}", natpmp::result_text(a.result)),
                    None => "NAT-PMP: the gateway did not answer the mapping request".into(),
                })
            }
            _ => {}
        }
    }
    Ok(out)
}

async fn pcp_map(
    t: &Target,
    nonce: &[u8; 12],
    w: &Wish,
    suggested: u16,
    lease: u32,
) -> Result<pcp::MapAnswer, String> {
    let mut a = pcp::map(t, nonce, w.proto, w.internal_port, suggested, lease)
        .await
        .ok_or("PCP: no answer from the gateway")?;
    if a.result == pcp::CANNOT_PROVIDE_EXTERNAL && suggested != 0 {
        // the wished external port is not available: let the router choose, and keep what it gives
        a = pcp::map(t, nonce, w.proto, w.internal_port, 0, lease)
            .await
            .ok_or("PCP: no answer from the gateway")?;
    }
    if a.result != 0 {
        return Err(format!("PCP: {}", pcp::result_text(a.result)));
    }
    Ok(a)
}

async fn open_pcp(t: &Target, wishes: &[Wish]) -> OpenResult {
    let now = Instant::now();
    let mut out = Vec::new();
    for (i, w) in wishes.iter().enumerate() {
        let nonce = random_bytes::<12>();
        match pcp_map(t, &nonce, w, w.external_port, w.lease_secs).await {
            Ok(a) => {
                let mut m = new_mapping(Method::Pcp, w, a.external_port, a.lease);
                m.nonce = nonce;
                m.external_ip = a.external_ip.filter(|ip| !ip.is_unspecified());
                m.epoch = Some(Epoch {
                    secs: a.epoch,
                    at: now,
                });
                out.push(m);
            }
            Err(e) if i == 0 => return Err(e),
            Err(_) => {}
        }
    }
    Ok(out)
}

/// Try each method in `order`; the first that maps the first wish wins and maps the rest.
pub async fn open_all(t: &Target, wishes: &[Wish], order: &[Method]) -> OpenResult {
    let mut reasons = Vec::new();
    for m in order {
        let r = match m {
            Method::Upnp => open_upnp(t, wishes).await,
            Method::NatPmp => open_natpmp(t, wishes).await,
            Method::Pcp => open_pcp(t, wishes).await,
        };
        match r {
            Ok(v) if !v.is_empty() => return Ok(v),
            Ok(_) => {}
            Err(e) => reasons.push(e),
        }
    }
    Err(reasons.join("; "))
}

/// Ask for the mapping again, for the same external port, with the same lease.
pub async fn renew(t: &Target, m: &mut Mapping) -> Renewed {
    match m.method {
        Method::Upnp => {
            let Some(igd) = &m.igd else {
                return Renewed::Failed("no UPnP service".into());
            };
            let lease = if m.permanent { 0 } else { m.lease_secs };
            match upnp::add_mapping(
                igd,
                t,
                m.proto,
                m.internal_port,
                m.external_port,
                lease,
                DESCRIPTION,
            )
            .await
            {
                Ok(()) => Renewed::Ok,
                Err(e) => Renewed::Failed(format!("UPnP: {e}")),
            }
        }
        Method::NatPmp => match natpmp::map(
            t,
            m.proto,
            m.internal_port,
            m.external_port,
            m.lease_secs.max(1),
        )
        .await
        {
            Some(a) if a.result == 0 => {
                let reset = note_epoch(m, a.epoch);
                m.external_port = a.external;
                m.lease_secs = a.lease;
                if reset {
                    Renewed::OkAfterReset
                } else {
                    Renewed::Ok
                }
            }
            Some(a) => Renewed::Failed(format!("NAT-PMP: {}", natpmp::result_text(a.result))),
            None => Renewed::Failed("NAT-PMP: no answer".into()),
        },
        Method::Pcp => {
            let w = Wish {
                proto: m.proto,
                internal_port: m.internal_port,
                external_port: m.external_port,
                lease_secs: m.lease_secs,
            };
            match pcp_map(t, &m.nonce, &w, m.external_port, m.lease_secs.max(1)).await {
                Ok(a) => {
                    let reset = note_epoch(m, a.epoch);
                    m.external_port = a.external_port;
                    m.lease_secs = a.lease;
                    if a.external_ip.is_some_and(|ip| !ip.is_unspecified()) {
                        m.external_ip = a.external_ip;
                    }
                    if reset {
                        Renewed::OkAfterReset
                    } else {
                        Renewed::Ok
                    }
                }
                Err(e) => Renewed::Failed(e),
            }
        }
    }
}

/// Record a new epoch value; true when it says the router restarted.
fn note_epoch(m: &mut Mapping, secs: u32) -> bool {
    let now = Instant::now();
    let reset = m.epoch.is_some_and(|prev| epoch_reset(prev, secs, now));
    m.epoch = Some(Epoch { secs, at: now });
    reset
}

/// Is the mapping still there? UPnP asks for the entry (and wants it to point at this machine);
/// NAT-PMP and PCP read the router's epoch, which goes back when it restarts.
pub async fn check(t: &Target, m: &mut Mapping) -> Check {
    match m.method {
        Method::Upnp => {
            let Some(igd) = &m.igd else {
                return Check::Unknown;
            };
            match upnp::get_entry(igd, t, m.proto, m.external_port).await {
                Entry::Absent => Check::Lost("the router no longer has the mapping".into()),
                Entry::Unknown(_) => Check::Unknown,
                Entry::Present {
                    client, internal, ..
                } => {
                    if client == t.lan_ip.to_string() && internal == m.internal_port {
                        Check::Present
                    } else {
                        Check::Lost(format!(
                            "the router points the port at {client}:{internal} now"
                        ))
                    }
                }
            }
        }
        Method::NatPmp => match natpmp::external(t).await {
            Some(a) if a.result == 0 => {
                if note_epoch(m, a.epoch) {
                    Check::Lost("the router restarted".into())
                } else {
                    Check::Present
                }
            }
            _ => Check::Unknown,
        },
        Method::Pcp => match pcp::announce(t).await {
            Some((0, epoch)) => {
                if note_epoch(m, epoch) {
                    Check::Lost("the router restarted".into())
                } else {
                    Check::Present
                }
            }
            _ => Check::Unknown,
        },
    }
}

/// Remove the mapping from the router.
pub async fn close(t: &Target, m: &Mapping) -> bool {
    match m.method {
        Method::Upnp => match &m.igd {
            Some(igd) => upnp::delete_mapping(igd, t, m.proto, m.external_port).await,
            None => false,
        },
        Method::NatPmp => {
            matches!(natpmp::map(t, m.proto, m.internal_port, 0, 0).await, Some(a) if a.result == 0)
        }
        Method::Pcp => {
            let w = Wish {
                proto: m.proto,
                internal_port: m.internal_port,
                external_port: m.external_port,
                lease_secs: 0,
            };
            pcp_map(t, &m.nonce, &w, m.external_port, 0).await.is_ok()
        }
    }
}
