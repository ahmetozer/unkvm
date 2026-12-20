// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Ahmet OZER

//! NAT traversal for remote WebRTC: keeps the home router's port mapping open and unchanged,
//! learns the public address, and reports both. See `docs/nat.md`.
//!
//! * [`router`]: UPnP IGD, NAT-PMP and PCP port mapping on the default gateway.
//! * [`stun`]: STUN Binding through a [`stun::StunLink`] (the WebRTC socket's seam).
//! * [`manager`]: the loop that opens, renews, checks, re-creates and releases.
//!
//! Off unless `[nat] enabled = true`: nothing is sent to the router or to a STUN server
//! otherwise. Nothing is written to disk.

pub mod control;
mod doctor;
mod manager;
pub(crate) mod net;
mod pmp;
pub(crate) mod route;
pub mod router;
pub mod stun;
#[cfg(test)]
mod tests;
#[cfg(test)]
pub(crate) mod testutil;
mod upnp;

pub use control::NatControl;
pub use doctor::doctor_lines;
#[cfg(test)]
pub use manager::NatService;
pub use router::Method;
// The seam the WebRTC engine takes: see docs/nat.md, "Wiring the STUN socket".
#[allow(unused_imports)]
pub use stun::{stun_link, StunEngineEnd, StunLink};

use serde::{Deserialize, Serialize};
use std::net::{Ipv4Addr, SocketAddr};
use tokio::sync::{mpsc, watch};

/// `"auto"` or `"off"`.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Mode {
    Auto,
    Off,
}

/// `[nat]`: reachability from the internet through the home router.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct NatConfig {
    /// Master switch. false: no packet goes to the router or to any STUN server. Remote
    /// access needs it on (or a manual forward of the WebRTC UDP port on the router).
    pub enabled: bool,
    /// "auto": ask the router (UPnP, then NAT-PMP, then PCP) to forward the WebRTC UDP port
    /// (and the ICE-TCP port), renew it, and make it again after a router restart. "off".
    pub port_mapping: Mode,
    /// "auto": ask STUN servers for the public address every `stun_interval_secs`, from the
    /// WebRTC UDP socket, which also keeps the router's UDP binding alive. "off".
    pub stun: Mode,
    /// STUN servers as "host:port". Empty: stun.l.google.com:19302 and stun.cloudflare.com:3478.
    pub stun_servers: Vec<String>,
    /// Lease asked of the router; the mapping is renewed at half of it.
    pub lease_secs: u32,
    /// Seconds between STUN requests (also the NAT binding keep-alive; routers drop idle UDP
    /// bindings after 30 s or more).
    pub stun_interval_secs: u64,
    /// Seconds between checks that the router still holds the mapping.
    pub check_interval_secs: u64,
    /// Longest wait between attempts to get a mapping the router refused (starts at 30 s).
    pub retry_secs: u64,
    /// Remove the mapping from the router when unkvm stops cleanly.
    pub release_on_exit: bool,
}

impl Default for NatConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            port_mapping: Mode::Auto,
            stun: Mode::Auto,
            stun_servers: Vec::new(),
            lease_secs: 3600,
            stun_interval_secs: 15,
            check_interval_secs: 300,
            retry_secs: 300,
            release_on_exit: true,
        }
    }
}

/// Comment written above `[nat]` by `Config::to_toml`.
pub const NAT_COMMENT: &str = "\
# NAT traversal for remote access (docs/nat.md). enabled = false: nothing is sent to the
# router or to STUN servers. Without it, forward the WebRTC UDP port on the router by hand.
";

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct MappingInfo {
    pub proto: router::Proto,
    pub internal_port: u16,
    pub external_port: u16,
    pub lease_secs: u32,
    pub permanent: bool,
    /// When the lease ends, Unix seconds (the clock may be wrong without an RTC).
    pub expires_unix: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct StunInfo {
    pub server: String,
    pub seen: String,
}

/// What other modules and `GET /api/nat/status` read.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct NatStatus {
    pub enabled: bool,
    /// "off", "starting" or "running".
    pub state: String,
    pub gateway: Option<String>,
    /// How the gateway was found: "route lookup toward the internet (table 200, eth0)",
    /// "default route in table 200, eth0", "default route in the main table (/proc/net/route)".
    pub gateway_found_by: Option<String>,
    /// This device's address toward the gateway (the internal client of the mapping).
    pub lan_ip: Option<String>,
    /// The router port: "off" (port_mapping = "off"), "no gateway", "asking", "active",
    /// "refused" (or no protocol answered; retried), "lost" (asked again at once).
    pub mapping_state: String,
    /// Which protocol holds the mapping.
    pub method: Option<Method>,
    pub mappings: Vec<MappingInfo>,
    /// The router's own idea of its outer address.
    pub router_ip: Option<String>,
    pub stun: Option<StunInfo>,
    /// How each STUN server name was resolved at the last STUN round: "name: ip via
    /// system resolver" / "via DNS <ip> from <source> (fallback)", or "could not resolve
    /// name: why".
    pub stun_resolve: Vec<String>,
    /// true: STUN leaves from the WebRTC socket. false: from a separate one (port not meaningful).
    pub stun_shared_socket: bool,
    pub public_ip: Option<String>,
    /// `ip:port` addresses a viewer on the internet can dial.
    pub public_addrs: Vec<String>,
    /// The router's outer address is private or differs from what STUN sees.
    pub cgnat_suspected: bool,
    pub note: Option<String>,
    pub last_error: Option<String>,
    /// How many times the public address list changed, and how often the router lost the mapping.
    pub address_changes: u32,
    pub mapping_losses: u32,
    /// When the mapping was last made or renewed, and last checked on the router (Unix seconds).
    pub last_renew_unix: Option<u64>,
    pub last_check_unix: Option<u64>,
    /// The STUN binding seen now was made while the router had no forward for this device.
    /// Behind double NAT such a binding may not let callers in; STUN then moves to a server it
    /// has not used, so the next binding is made through the forward.
    pub binding_made_before_mapping: bool,
}

/// A cheap, cloneable view of the status.
#[derive(Clone)]
pub struct NatHandle {
    rx: watch::Receiver<NatStatus>,
}

impl NatHandle {
    pub fn new(rx: watch::Receiver<NatStatus>) -> Self {
        Self { rx }
    }

    /// A handle that never changes (disabled).
    pub fn off() -> Self {
        Self {
            rx: watch::channel(NatStatus {
                state: "off".into(),
                ..NatStatus::default()
            })
            .1,
        }
    }

    pub fn status(&self) -> NatStatus {
        self.rx.borrow().clone()
    }

    #[allow(dead_code)] // for modules that wait for a change
    pub fn subscribe(&self) -> watch::Receiver<NatStatus> {
        self.rx.clone()
    }
}

/// `GET /api/nat/status`.
pub fn routes(h: NatHandle) -> axum::Router {
    use axum::routing::get;
    axum::Router::new().route(
        "/api/nat/status",
        get(move || async move { axum::Json(h.status()) }),
    )
}

/// The outcome of [`derive`].
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Derived {
    pub public_ip: Option<Ipv4Addr>,
    pub public_addrs: Vec<SocketAddr>,
    pub cgnat: bool,
    pub note: Option<String>,
}

/// The public addresses and the double-NAT verdict: the router's outer
/// address private (or unknown while STUN answers) or different from the one STUN sees means
/// another NAT in front. Behind one router with the port forwarded, the forwarded port is the
/// one to dial (the port STUN sees is the router's outgoing mapping and may be re-picked).
pub fn derive(
    mappings: &[MappingInfo],
    router_ip: Option<Ipv4Addr>,
    stun: Option<SocketAddr>,
    shared: bool,
) -> Derived {
    let stun_ip = match stun {
        Some(SocketAddr::V4(a)) => Some(*a.ip()),
        _ => None,
    };
    let router_ip = router_ip.filter(|ip| !ip.is_unspecified());
    let mut cgnat = false;
    let mut note = None;
    if let Some(r) = router_ip {
        cgnat = net::is_private_v4(r) || stun_ip.is_some_and(|s| s != r);
        if cgnat {
            note = Some(format!(
                "The router says its outer address is {r}, but the internet sees {}. Another NAT (carrier-grade or a second router) is in front: the address to dial is the one STUN sees, kept open by the STUN requests from the WebRTC socket.",
                stun_ip.map_or("an unknown address".to_string(), |s| s.to_string())
            ));
        }
    } else if !mappings.is_empty() && stun_ip.is_some() {
        // A router that holds our forward but does not know a public outer address (MiniUPnPd
        // answers an empty GetExternalIPAddress when its own WAN address is private; NAT-PMP
        // then says "network failure") sits behind another NAT. That is taken as double NAT.
        cgnat = true;
        note = Some("The router forwards the port but does not know its outer address, so another NAT (the provider's) is in front: the address to dial is the one STUN sees, kept open by the STUN requests from the WebRTC socket.".into());
    }
    let public_ip = stun_ip.or(router_ip.filter(|ip| !net::is_private_v4(*ip)));
    let mut addrs = Vec::new();
    if let Some(ip) = public_ip {
        let udp = mappings.iter().find(|m| m.proto == router::Proto::Udp);
        if cgnat {
            // The only way in is the NAT binding the STUN requests keep alive.
            if let (Some(SocketAddr::V4(s)), true) = (stun, shared) {
                addrs.push(SocketAddr::new((*s.ip()).into(), s.port()));
            }
        } else {
            for m in mappings {
                addrs.push(SocketAddr::new(ip.into(), m.external_port));
            }
            if udp.is_none() {
                // No mapping: the binding STUN keeps alive, if it is the WebRTC socket's.
                if let (Some(s), true) = (stun, shared) {
                    addrs.push(s);
                }
            }
        }
        if !cgnat && addrs.is_empty() && stun.is_some() && !shared && note.is_none() {
            note = Some("The public IP is known, but no port: STUN is not yet sent from the WebRTC socket and no router mapping exists.".into());
        }
    }
    Derived {
        public_ip,
        public_addrs: addrs,
        cgnat,
        note,
    }
}

#[cfg(test)]
mod derive_tests {
    use super::*;
    use router::Proto;

    fn m(proto: Proto, ext: u16) -> MappingInfo {
        MappingInfo {
            proto,
            internal_port: 8090,
            external_port: ext,
            lease_secs: 3600,
            permanent: false,
            expires_unix: None,
        }
    }

    fn ip(s: &str) -> Option<Ipv4Addr> {
        Some(s.parse().unwrap())
    }

    #[test]
    fn single_router_uses_the_forwarded_ports() {
        let d = derive(
            &[m(Proto::Udp, 8090), m(Proto::Tcp, 8090)],
            ip("203.0.113.7"),
            Some("203.0.113.7:51234".parse().unwrap()),
            true,
        );
        assert!(!d.cgnat);
        assert_eq!(
            d.public_addrs,
            vec![
                "203.0.113.7:8090".parse().unwrap(),
                "203.0.113.7:8090".parse().unwrap()
            ]
        );
    }

    #[test]
    fn a_moved_port_is_reported_as_given() {
        let d = derive(
            &[m(Proto::Udp, 41234)],
            ip("203.0.113.7"),
            Some("203.0.113.7:1".parse().unwrap()),
            true,
        );
        assert_eq!(d.public_addrs, vec!["203.0.113.7:41234".parse().unwrap()]);
    }

    #[test]
    fn private_router_address_is_cgnat() {
        let d = derive(
            &[m(Proto::Udp, 8090)],
            ip("100.64.1.5"),
            Some("203.0.113.7:51234".parse().unwrap()),
            true,
        );
        assert!(d.cgnat);
        assert!(d.note.unwrap().contains("100.64.1.5"));
        assert_eq!(
            d.public_addrs,
            vec!["203.0.113.7:51234".parse().unwrap()],
            "the keep-alive binding is the way in"
        );
        let d = derive(
            &[m(Proto::Udp, 8090)],
            ip("100.64.1.5"),
            Some("203.0.113.7:51234".parse().unwrap()),
            false,
        );
        assert!(
            d.public_addrs.is_empty(),
            "a separate socket's port is no use"
        );
    }

    #[test]
    fn router_and_stun_disagreeing_is_cgnat() {
        let d = derive(
            &[m(Proto::Udp, 8090)],
            ip("198.51.100.1"),
            Some("203.0.113.7:5".parse().unwrap()),
            true,
        );
        assert!(d.cgnat);
    }

    #[test]
    fn no_mapping_uses_the_stun_binding_only_when_shared() {
        let s = Some("203.0.113.7:51234".parse().unwrap());
        let d = derive(&[], None, s, true);
        assert!(!d.cgnat);
        assert_eq!(d.public_addrs, vec!["203.0.113.7:51234".parse().unwrap()]);
        let d = derive(&[], None, s, false);
        assert!(d.public_addrs.is_empty());
        assert_eq!(d.public_ip, ip("203.0.113.7"));
        assert!(d.note.is_some());
    }

    #[test]
    fn a_router_that_does_not_know_its_outer_address_is_double_nat() {
        // a home router (MiniUPnPd) behind the provider's NAT: forward made, outer address empty
        let s = Some("203.0.113.7:21018".parse().unwrap());
        let d = derive(&[m(Proto::Udp, 18090), m(Proto::Tcp, 18090)], None, s, true);
        assert!(d.cgnat);
        assert_eq!(
            d.public_addrs,
            vec!["203.0.113.7:21018".parse().unwrap()],
            "the provider's binding of the STUN keep-alive, not the router's port"
        );
        assert!(d.note.unwrap().contains("does not know its outer address"));
        // nothing seen by STUN yet: no verdict
        let d = derive(&[m(Proto::Udp, 18090)], None, None, true);
        assert!(!d.cgnat && d.public_addrs.is_empty());
    }

    #[test]
    fn stun_down_falls_back_to_a_public_router_address() {
        let d = derive(&[m(Proto::Udp, 8090)], ip("203.0.113.7"), None, true);
        assert_eq!(d.public_addrs, vec!["203.0.113.7:8090".parse().unwrap()]);
        let d = derive(&[m(Proto::Udp, 8090)], ip("192.168.0.1"), None, true);
        assert!(d.cgnat && d.public_addrs.is_empty());
        assert_eq!(derive(&[], None, None, true), Derived::default());
    }
}

/// The config the module runs with: `[nat] enabled`, or `[remote] enabled` (remote access
/// needs a way in, and asking the router for one is the point of this module). Opt out of
/// either part with `port_mapping = "off"` / `stun = "off"`.
pub fn effective(cfg: &crate::config::Config) -> NatConfig {
    NatConfig {
        enabled: cfg.nat.enabled || cfg.remote.enabled,
        ..cfg.nat.clone()
    }
}

/// The STUN link over the WebRTC engine's raw UDP seam (`WebRtc::raw_udp`): requests leave
/// from the WebRTC socket, answers that match no session come back.
pub fn link_from_raw_udp(mut raw: crate::webrtc::RawUdp) -> StunLink {
    let rx = std::mem::replace(&mut raw.rx, mpsc::channel(1).1);
    let mut rx = rx;
    let (link, mut end) = stun_link();
    tokio::spawn(async move {
        loop {
            tokio::select! {
                out = end.outgoing.recv() => match out {
                    Some((dest, data)) => { raw.send(None, dest, data); }
                    None => return,
                },
                got = rx.recv() => match got {
                    Some(d) => { end.offer(d.remote, &d.data); }
                    None => return,
                },
            }
        }
    });
    link
}

/// What the other modules (remote endpoint record, WebRTC answers) learn from the status:
/// source "stun": the binding of the WebRTC socket (only when STUN leaves from it);
/// source "portmap": the forwarded ports on the router's public address (not behind CGNAT).
pub fn apply_public(pubs: &crate::remote::public::PublicAddrs, st: &NatStatus) {
    use crate::remote::public::Proto as P;
    let stun: Vec<(SocketAddr, P)> = match (&st.stun, st.stun_shared_socket) {
        (Some(s), true) => s
            .seen
            .parse()
            .map(|a| vec![(a, P::Udp)])
            .unwrap_or_default(),
        _ => Vec::new(),
    };
    let ip: Option<Ipv4Addr> = st.public_ip.as_deref().and_then(|s| s.parse().ok());
    let portmap: Vec<(SocketAddr, P)> = match ip {
        Some(ip) if !st.cgnat_suspected => st
            .mappings
            .iter()
            .map(|m| {
                (
                    SocketAddr::new(ip.into(), m.external_port),
                    if m.proto == router::Proto::Udp {
                        P::Udp
                    } else {
                        P::Tcp
                    },
                )
            })
            .collect(),
        _ => Vec::new(),
    };
    pubs.set("stun", stun);
    pubs.set("portmap", portmap);
}

#[cfg(test)]
mod public_tests {
    use super::*;
    use crate::remote::public::{Proto as P, PublicAddrs};

    #[test]
    fn publishes_stun_binding_and_forwarded_ports() {
        let pubs = PublicAddrs::default();
        let mut st = NatStatus {
            stun: Some(StunInfo {
                server: "1.1.1.1:3478".into(),
                seen: "203.0.113.7:51000".into(),
            }),
            stun_shared_socket: true,
            public_ip: Some("203.0.113.7".into()),
            mappings: vec![MappingInfo {
                proto: router::Proto::Udp,
                internal_port: 8090,
                external_port: 8090,
                lease_secs: 3600,
                permanent: false,
                expires_unix: None,
            }],
            ..NatStatus::default()
        };
        apply_public(&pubs, &st);
        let got: Vec<_> = pubs
            .get()
            .into_iter()
            .map(|a| (a.addr.to_string(), a.source, a.protocol))
            .collect();
        assert!(got.contains(&("203.0.113.7:51000".into(), "stun".into(), P::Udp)));
        assert!(got.contains(&("203.0.113.7:8090".into(), "portmap".into(), P::Udp)));
        // behind CGNAT only the keep-alive binding counts; a separate socket's port counts for nothing
        st.cgnat_suspected = true;
        st.stun_shared_socket = false;
        apply_public(&pubs, &st);
        assert!(pubs.get().is_empty());
    }

    #[test]
    fn effective_follows_remote() {
        let mut c = crate::config::Config::default();
        assert!(!effective(&c).enabled);
        c.remote.enabled = true;
        assert!(effective(&c).enabled);
        c.nat.stun = Mode::Off;
        assert_eq!(effective(&c).stun, Mode::Off);
    }
}
