// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Ahmet OZER

//! `unkvm doctor`: a one-shot look at what the router and the internet offer. Only runs when
//! the module would (`[nat] enabled` or `[remote] enabled`). It never creates or changes a
//! mapping: UPnP is asked for the external address and for the entries of the WebRTC ports
//! (the mapping the running service holds), NAT-PMP for the external address, PCP for an
//! ANNOUNCE. STUN goes through a socket of its own, so the port shown is not meaningful.

use super::net::{self, Target};
use super::pmp::{natpmp, pcp};
use super::router::Proto;
use super::{stun, upnp, Mode, NatConfig};
use std::net::{Ipv4Addr, SocketAddr};
use std::time::Duration;

/// What the probe found.
#[derive(Debug, Default)]
pub struct Probe {
    pub gateway: Option<Ipv4Addr>,
    /// How it was found, the interface, and this device's address toward it.
    pub gateway_how: String,
    pub lan_ip: Option<Ipv4Addr>,
    /// What the router holds for each WebRTC port (UPnP only): protocol, port, entry.
    pub entries: Vec<(Proto, u16, upnp::Entry)>,
    pub upnp: Option<Option<Ipv4Addr>>,
    pub natpmp: Option<Option<Ipv4Addr>>,
    pub pcp: bool,
    pub stun: Option<SocketAddr>,
    pub stun_tried: bool,
    /// How each STUN server name was resolved ("could not resolve ..." when it was not).
    pub stun_names: Vec<String>,
    /// The addresses asked (empty: no name resolved).
    pub stun_asked: Vec<SocketAddr>,
}

pub async fn probe(cfg: &NatConfig, target: Option<Target>, ports: &[(Proto, u16)]) -> Probe {
    let mut p = probe_with(cfg, target.clone(), crate::resolve::global()).await;
    if cfg.port_mapping == Mode::Auto {
        if let Some(t) = &target {
            p.entries = entries(t, ports).await;
        }
    }
    p
}

/// What the router's UPnP table holds for these ports (read only).
pub async fn entries(t: &Target, ports: &[(Proto, u16)]) -> Vec<(Proto, u16, upnp::Entry)> {
    let mut out = Vec::new();
    if let Some(igd) = upnp::discover(t).await.first() {
        for (proto, port) in ports {
            out.push((*proto, *port, upnp::get_entry(igd, t, *proto, *port).await));
        }
    }
    out
}

/// [`probe`] with names looked up by `resolver`.
pub async fn probe_with(
    cfg: &NatConfig,
    target: Option<Target>,
    resolver: &crate::resolve::Resolver,
) -> Probe {
    let mut p = Probe {
        gateway: target.as_ref().map(|t| t.gateway),
        gateway_how: target.as_ref().map(|t| t.how.clone()).unwrap_or_default(),
        lan_ip: target.as_ref().map(|t| t.lan_ip),
        ..Probe::default()
    };
    if cfg.port_mapping == Mode::Auto {
        if let Some(t) = &target {
            if let Some(igd) = upnp::discover(t).await.first() {
                p.upnp = Some(upnp::external_ip(igd, t).await);
            }
            if let Some(a) = natpmp::external(t).await.filter(|a| a.result == 0) {
                p.natpmp = Some((!a.ip.is_unspecified()).then_some(a.ip));
            }
            p.pcp = matches!(pcp::announce(t).await, Some((0, _)));
        }
    }
    if cfg.stun == Mode::Auto {
        p.stun_tried = true;
        let list: Vec<String> = if cfg.stun_servers.is_empty() {
            stun::DEFAULT_SERVERS
                .iter()
                .map(|s| (*s).to_string())
                .collect()
        } else {
            cfg.stun_servers.clone()
        };
        if let Ok(servers) = stun::parse_servers(&list) {
            let mut addrs = Vec::new();
            for (h, port) in servers {
                let r = super::manager::resolve_server(resolver, &h, port).await;
                if let Ok((a, _)) = &r {
                    addrs.extend(a.iter().copied());
                }
                p.stun_names.push(super::manager::name_line(&h, &r));
            }
            p.stun_asked.clone_from(&addrs);
            if !addrs.is_empty() {
                if let Ok(mut link) = stun::ephemeral_link().await {
                    p.stun = link
                        .query(&addrs, Duration::from_secs(3))
                        .await
                        .map(|s| s.addr);
                }
            }
        }
    }
    p
}

/// The doctor's lines for a probe result.
pub fn report(cfg: &NatConfig, p: &Probe) -> Vec<String> {
    let mut v = Vec::new();
    if cfg.port_mapping == Mode::Auto {
        match p.gateway {
            None => v.push(
                "gateway: not found (no default route with a gateway in any routing table)".into(),
            ),
            Some(g) => {
                let mut line = format!("gateway: {g}");
                if !p.gateway_how.is_empty() {
                    line.push_str(&format!(", found by {}", p.gateway_how));
                }
                if let Some(l) = p.lan_ip {
                    line.push_str(&format!("; this device {l}"));
                }
                v.push(line);
                let line = |name: &str, r: &Option<Option<Ipv4Addr>>| {
                    match r {
                    Some(Some(ip)) => format!("{name}: answers, router's outer address {ip}"),
                    Some(None) => format!("{name}: answers, outer address not given (the router does not know a public one: double NAT)"),
                    None => format!("{name}: no answer"),
                }
                };
                v.push(line("UPnP IGD", &p.upnp));
                for (proto, port, e) in &p.entries {
                    let name = proto.as_str().to_uppercase();
                    v.push(match e {
                        upnp::Entry::Present { client, internal, lease } => {
                            let ours = p.lan_ip.is_some_and(|l| client == &l.to_string());
                            format!(
                                "router port {name} {port}: forwarded to {client}:{internal}{}{}",
                                match lease {
                                    Some(0) => ", permanent".to_string(),
                                    Some(s) => format!(", {s} s of the lease left"),
                                    None => String::new(),
                                },
                                if ours { " (this device: active)" } else { " (another device)" }
                            )
                        }
                        upnp::Entry::Absent => format!(
                            "router port {name} {port}: no forward (the service makes it while it runs)"
                        ),
                        upnp::Entry::Unknown(why) => {
                            format!("router port {name} {port}: the router did not say ({why})")
                        }
                    });
                }
                v.push(line("NAT-PMP", &p.natpmp));
                v.push(format!(
                    "PCP: {}",
                    if p.pcp { "answers" } else { "no answer" }
                ));
                if p.upnp.is_none() && p.natpmp.is_none() && !p.pcp {
                    v.push("no port-mapping protocol works: forward the WebRTC UDP port on the router by hand (docs/nat.md)".into());
                }
            }
        }
    } else {
        v.push("port mapping: off ([nat] port_mapping = \"off\")".into());
    }
    if p.stun_tried {
        for n in &p.stun_names {
            v.push(format!("STUN: {n}"));
        }
        match p.stun {
            Some(a) => v.push(format!(
                "STUN: the internet sees this device as {} (port is from a probe socket)",
                a.ip()
            )),
            None if p.stun_asked.is_empty() => {
                v.push("STUN: no server address (no name could be resolved, see above)".into());
            }
            None => v.push(format!(
                "STUN: {}",
                super::manager::no_answer(&p.stun_asked, &[])
            )),
        }
    } else {
        v.push("STUN: off ([nat] stun = \"off\")".into());
    }
    let router_ip = p.upnp.flatten().or(p.natpmp.flatten());
    let stun_ip = p.stun.and_then(|a| match a {
        SocketAddr::V4(a) => Some(*a.ip()),
        SocketAddr::V6(_) => None,
    });
    match (router_ip, stun_ip) {
        (Some(r), s) if net::is_private_v4(r) || s.is_some_and(|s| s != r) => {
            v.push(format!(
                "CGNAT or double NAT: likely (router says {r}, internet sees {})",
                s.map_or("?".to_string(), |s| s.to_string())
            ));
        }
        (Some(_), Some(_)) => v.push("CGNAT or double NAT: no (router and STUN agree)".into()),
        (None, _) if p.upnp == Some(None) => v.push(
            "CGNAT or double NAT: likely (the router answers UPnP but has no public outer address); callers come in on the address STUN sees from the WebRTC port".into(),
        ),
        _ => v.push(
            "CGNAT or double NAT: cannot tell (the router did not give its outer address)".into(),
        ),
    }
    v
}

/// The `unkvm doctor` section. Disabled: one line, and no packet is sent. `udp_port` and
/// `tcp_port` (0: none) are the WebRTC ports whose router entries are looked up.
pub fn doctor_lines(cfg: &NatConfig, udp_port: u16, tcp_port: u16) -> Vec<String> {
    if !cfg.enabled {
        return vec!["off ([nat] enabled = false and remote access off): the router and STUN servers are not contacted".into()];
    }
    let mut ports = vec![(Proto::Udp, udp_port)];
    if tcp_port != 0 {
        ports.push((Proto::Tcp, tcp_port));
    }
    let run = async { report(cfg, &probe(cfg, net::current_target(), &ports).await) };
    crate::resolve::block_on(run)
        .unwrap_or_else(|| vec!["probe skipped: needs a multi-threaded runtime".into()])
}

#[cfg(test)]
mod tests {
    use super::*;

    fn on() -> NatConfig {
        NatConfig {
            enabled: true,
            ..NatConfig::default()
        }
    }

    #[test]
    fn disabled_says_so_without_probing() {
        let l = doctor_lines(&NatConfig::default(), 8090, 0);
        assert_eq!(l.len(), 1);
        assert!(l[0].contains("not contacted"));
    }

    #[test]
    fn report_wording() {
        let ip = |s: &str| Some(Some(s.parse::<Ipv4Addr>().unwrap()));
        let p = Probe {
            gateway: Some("192.168.1.1".parse().unwrap()),
            upnp: ip("203.0.113.7"),
            natpmp: None,
            pcp: false,
            stun: Some("203.0.113.7:4000".parse().unwrap()),
            stun_tried: true,
            ..Probe::default()
        };
        let r = report(&on(), &p).join("\n");
        assert!(
            r.contains("UPnP IGD: answers, router's outer address 203.0.113.7"),
            "{r}"
        );
        assert!(r.contains("NAT-PMP: no answer"));
        assert!(r.contains("CGNAT or double NAT: no"));
        let p = Probe {
            upnp: ip("10.64.0.2"),
            stun: Some("203.0.113.7:4000".parse().unwrap()),
            stun_tried: true,
            gateway: Some("192.168.1.1".parse().unwrap()),
            ..Probe::default()
        };
        assert!(report(&on(), &p).join("\n").contains("likely"));
        let none = Probe {
            gateway: Some("192.168.1.1".parse().unwrap()),
            ..Probe::default()
        };
        let r = report(&on(), &none).join("\n");
        assert!(r.contains("forward the WebRTC UDP port"));
        assert!(r.contains("cannot tell"));
        assert!(report(&on(), &Probe::default())[0].contains("not found"));
    }

    fn leak(r: crate::resolve::Resolver) -> &'static crate::resolve::Resolver {
        Box::leak(Box::new(r))
    }

    fn stun_only(servers: Vec<String>) -> NatConfig {
        NatConfig {
            enabled: true,
            port_mapping: Mode::Off,
            stun_servers: servers,
            ..NatConfig::default()
        }
    }

    #[tokio::test]
    async fn no_dns_at_all_says_which_names_could_not_be_resolved() {
        let cfg = stun_only(Vec::new());
        let p = probe_with(&cfg, None, leak(crate::resolve::Resolver::for_test(&[]))).await;
        assert!(p.stun_asked.is_empty(), "no address is made up");
        let r = report(&cfg, &p).join("\n");
        assert!(
            r.contains("STUN: could not resolve stun.l.google.com: no /nonexistent/resolv.conf"),
            "{r}"
        );
        assert!(
            r.contains("STUN: could not resolve stun.cloudflare.com"),
            "{r}"
        );
        assert!(r.contains("no fallback DNS server known"), "{r}");
        assert!(
            r.contains("STUN: no server address (no name could be resolved"),
            "{r}"
        );
        assert!(!r.contains("no answer from"), "{r}");
    }

    #[tokio::test]
    async fn fallback_dns_then_stun_answer_or_silence() {
        use crate::resolve::testutil::{fake_dns, silent_dns};
        let seen: SocketAddr = "203.0.113.7:51000".parse().unwrap();
        let (stun_srv, h, _) = super::stun::tests::fake_server(seen).await;
        let (quiet, _keep) = silent_dns().await;
        let zone = std::collections::HashMap::from([(
            "stun.test.example".to_string(),
            vec!["127.0.0.1".parse().unwrap()],
        )]);
        let (dns, _) = fake_dns(zone).await;
        let res = leak(crate::resolve::Resolver::for_test(&[dns]));
        let cfg = stun_only(vec![format!("stun.test.example:{}", stun_srv.port())]);
        let r = report(&cfg, &probe_with(&cfg, None, res).await).join("\n");
        assert!(
            r.contains("STUN: stun.test.example: 127.0.0.1 via DNS 127.0.0.1 from [net] dns_servers (fallback)"),
            "{r}"
        );
        assert!(
            r.contains("the internet sees this device as 203.0.113.7"),
            "{r}"
        );
        let cfg = stun_only(vec![format!("stun.test.example:{}", quiet.port())]);
        let r = report(&cfg, &probe_with(&cfg, None, res).await).join("\n");
        assert!(r.contains(&format!("STUN: no answer from {quiet}")), "{r}");
        assert!(!r.contains("could not resolve"), "{r}");
        h.abort();
    }
}
