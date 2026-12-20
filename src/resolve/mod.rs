// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Ahmet OZER

//! Host name lookups that keep working where the system resolver cannot: a static (musl)
//! binary reads only `/etc/resolv.conf`, and some hosts (Android, minimal images) have none.
//! See docs/config.md, `[net]`.
//!
//! [`lookup`] asks the system resolver first. When that fails, or `/etc/resolv.conf` lists no
//! nameserver, a small DNS client ([`dns`]) asks, in order: `[net] dns_servers`, the
//! nameservers the OS publishes as `net.dns1`..`net.dns4` properties (only where a
//! `getprop` program exists), and the default gateway. Answers from it are kept for their
//! TTL, ten minutes at most. Every result says how it was found ([`Resolved::via`]); every
//! failure says why, per server.

pub mod dns;

use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::path::PathBuf;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

/// `[net]`: how host names are looked up.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct NetConfig {
    /// DNS servers ("ip" or "ip:port", port 53 by default) asked when the system resolver
    /// fails or has no nameserver, before the OS-published ones and the default gateway.
    pub dns_servers: Vec<String>,
}

/// A name and the addresses found for it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Resolved {
    pub addrs: Vec<SocketAddr>,
    /// How: "IP literal", "system resolver", or "DNS <ip> from <source> (fallback)".
    pub via: String,
}

/// Longest time a fallback answer is kept.
const CACHE_MAX: Duration = Duration::from_secs(600);
/// Shortest, so a TTL of 0 does not mean a query for every use.
const CACHE_MIN: Duration = Duration::from_secs(30);

/// Where a fallback DNS server comes from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Source {
    Config,
    /// An OS property, e.g. `net.dns1`.
    Property(String),
    Gateway,
}

impl std::fmt::Display for Source {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Config => write!(f, "[net] dns_servers"),
            Self::Property(p) => write!(f, "{p}"),
            Self::Gateway => write!(f, "the default gateway"),
        }
    }
}

type CacheEntry = (Vec<IpAddr>, Instant, String);

pub struct Resolver {
    servers: Vec<SocketAddr>,
    /// `[net] dns_servers` entries that are not an address (ignored).
    bad: Vec<String>,
    resolv_conf: PathBuf,
    getprop: PathBuf,
    proc_route: PathBuf,
    /// Ask the system resolver at all (tests turn it off).
    system: bool,
    wait: Duration,
    tries: u32,
    /// Port of the gateway's DNS (53; tests move it).
    gateway_port: u16,
    /// Fallback answers: addresses, until when, how found.
    cache: Mutex<HashMap<String, CacheEntry>>,
}

/// "ip", "ip:port", "[v6]:port" to a socket address (port 53 by default).
fn parse_server(s: &str) -> Option<SocketAddr> {
    let s = s.trim();
    s.parse::<SocketAddr>().ok().or_else(|| {
        s.trim_matches(['[', ']'])
            .parse::<IpAddr>()
            .ok()
            .map(|ip| SocketAddr::new(ip, 53))
    })
}

/// `nameserver` lines of a resolv.conf text.
pub fn resolv_conf_nameservers(text: &str) -> Vec<IpAddr> {
    text.lines()
        .filter_map(|l| {
            let mut w = l.split_whitespace();
            (w.next() == Some("nameserver"))
                .then(|| w.next()?.split('%').next()?.parse().ok())
                .flatten()
        })
        .collect()
}

/// `net.dns1`..`net.dns4` out of `getprop`'s output (`[net.dns1]: [10.0.0.1]`), in order.
pub fn getprop_nameservers(text: &str) -> Vec<(String, IpAddr)> {
    let mut v: Vec<(String, IpAddr)> = text
        .lines()
        .filter_map(|l| {
            let (k, val) = l.split_once("]: [")?;
            let k = k.trim().trim_start_matches('[');
            let n: u8 = k.strip_prefix("net.dns")?.parse().ok()?;
            if !(1..=4).contains(&n) {
                return None;
            }
            let ip = val.trim().trim_end_matches(']').parse().ok()?;
            Some((k.to_string(), ip))
        })
        .collect();
    v.sort_by(|a, b| a.0.cmp(&b.0));
    v
}

impl Resolver {
    pub fn new(cfg: &NetConfig) -> Self {
        let mut servers = Vec::new();
        let mut bad = Vec::new();
        for s in &cfg.dns_servers {
            match parse_server(s) {
                Some(a) => servers.push(a),
                None => bad.push(s.clone()),
            }
        }
        Self {
            servers,
            bad,
            resolv_conf: "/etc/resolv.conf".into(),
            getprop: "/system/bin/getprop".into(),
            proc_route: "/proc/net/route".into(),
            system: true,
            wait: Duration::from_millis(1500),
            tries: 2,
            gateway_port: 53,
            cache: Mutex::new(HashMap::new()),
        }
    }

    /// A resolver for tests: no system resolver, no OS files, short waits.
    #[cfg(test)]
    pub fn for_test(servers: &[SocketAddr]) -> Self {
        let mut r = Self::new(&NetConfig {
            dns_servers: servers.iter().map(ToString::to_string).collect(),
        });
        r.system = false;
        r.resolv_conf = "/nonexistent/resolv.conf".into();
        r.getprop = "/nonexistent/getprop".into();
        r.proc_route = "/nonexistent/route".into();
        r.wait = Duration::from_millis(200);
        r
    }

    fn system_nameservers(&self) -> Result<Vec<IpAddr>, String> {
        match std::fs::read_to_string(&self.resolv_conf) {
            Ok(t) => Ok(resolv_conf_nameservers(&t)),
            Err(e) => Err(e.to_string()),
        }
    }

    async fn os_properties(&self) -> Vec<(String, IpAddr)> {
        if !self.getprop.is_file() {
            return Vec::new();
        }
        let p = self.getprop.clone();
        let run = tokio::task::spawn_blocking(move || std::process::Command::new(p).output());
        match tokio::time::timeout(Duration::from_secs(2), run).await {
            Ok(Ok(Ok(o))) => getprop_nameservers(&String::from_utf8_lossy(&o.stdout)),
            _ => Vec::new(),
        }
    }

    /// The servers the fallback asks, in order, without repeats.
    pub async fn fallback_servers(&self) -> Vec<(SocketAddr, Source)> {
        let mut v: Vec<(SocketAddr, Source)> =
            self.servers.iter().map(|a| (*a, Source::Config)).collect();
        for (k, ip) in self.os_properties().await {
            v.push((SocketAddr::new(ip, 53), Source::Property(k)));
        }
        if let Some(gw) = std::fs::read_to_string(&self.proc_route)
            .ok()
            .and_then(|t| crate::nat::net::parse_proc_route(&t))
        {
            v.push((
                SocketAddr::new(gw.into(), self.gateway_port),
                Source::Gateway,
            ));
        }
        let mut seen = Vec::new();
        v.retain(|(a, _)| {
            let new = !seen.contains(a);
            seen.push(*a);
            new
        });
        v
    }

    /// The addresses of `host` (an IP literal is returned as it is), with `port`.
    pub async fn lookup(&self, host: &str, port: u16) -> Result<Resolved, String> {
        let bare = host.trim_matches(['[', ']']);
        if let Ok(ip) = bare.parse::<IpAddr>() {
            return Ok(Resolved {
                addrs: vec![SocketAddr::new(ip, port)],
                via: "IP literal".into(),
            });
        }
        let key = host.trim_end_matches('.').to_ascii_lowercase();
        let with_port = |ips: &[IpAddr], via: String| Resolved {
            addrs: ips.iter().map(|ip| SocketAddr::new(*ip, port)).collect(),
            via,
        };
        if let Some((ips, until, via)) = self.cache.lock().unwrap().get(&key) {
            if Instant::now() < *until {
                return Ok(with_port(ips, via.clone()));
            }
        }
        let sys_err = match self.system_nameservers() {
            Ok(ns) if !ns.is_empty() => {
                match self.system_lookup(host, port, Duration::from_secs(5)).await {
                    Ok(addrs) => {
                        return Ok(Resolved {
                            addrs,
                            via: "system resolver".into(),
                        })
                    }
                    Err(e) => format!("system resolver: {e}"),
                }
            }
            r => {
                let why = match r {
                    Err(e) => format!("no {} ({e})", self.resolv_conf.display()),
                    Ok(_) => format!("no nameserver in {}", self.resolv_conf.display()),
                };
                // Still asked (briefly): it answers from /etc/hosts at once.
                match self.system_lookup(host, port, Duration::from_secs(1)).await {
                    Ok(addrs) => {
                        return Ok(Resolved {
                            addrs,
                            via: "system resolver".into(),
                        })
                    }
                    Err(_) => why,
                }
            }
        };
        let servers = self.fallback_servers().await;
        if servers.is_empty() {
            return Err(format!(
                "{sys_err}; no fallback DNS server known ([net] dns_servers is empty, the OS \
                 publishes none, no default gateway)"
            ));
        }
        let mut tried = Vec::new();
        for (server, source) in servers {
            match dns::query(server, &key, self.wait, self.tries).await {
                Ok(a) => {
                    let via = format!("DNS {} from {source} (fallback)", server.ip());
                    let keep = Duration::from_secs(a.ttl.into()).clamp(CACHE_MIN, CACHE_MAX);
                    tracing::debug!("resolve: {host}: {:?} via {via}", a.addrs);
                    self.cache.lock().unwrap().insert(
                        key.clone(),
                        (a.addrs.clone(), Instant::now() + keep, via.clone()),
                    );
                    return Ok(with_port(&a.addrs, via));
                }
                Err(f @ (dns::Failure::NoSuchName | dns::Failure::NoAddress)) => {
                    return Err(format!("{sys_err}; DNS {} from {source}: {f}", server.ip()));
                }
                Err(f) => tried.push(format!("{} from {source}: {f}", server.ip())),
            }
        }
        Err(format!("{sys_err}; fallback DNS: {}", tried.join(", ")))
    }

    async fn system_lookup(
        &self,
        host: &str,
        port: u16,
        cap: Duration,
    ) -> Result<Vec<SocketAddr>, String> {
        if !self.system {
            return Err("not asked".into());
        }
        match tokio::time::timeout(cap, tokio::net::lookup_host((host, port))).await {
            Ok(Ok(it)) => {
                let v: Vec<SocketAddr> = it.collect();
                if v.is_empty() {
                    Err("no address".into())
                } else {
                    Ok(v)
                }
            }
            Ok(Err(e)) => Err(e.to_string()),
            Err(_) => Err("timed out".into()),
        }
    }

    /// `unkvm doctor` lines: where names are looked up (nothing is sent).
    pub async fn doctor_lines(&self) -> Vec<String> {
        let mut v = Vec::new();
        v.push(match self.system_nameservers() {
            Ok(ns) if !ns.is_empty() => format!(
                "system resolver: nameserver {} ({})",
                ns.iter()
                    .map(ToString::to_string)
                    .collect::<Vec<_>>()
                    .join(", "),
                self.resolv_conf.display()
            ),
            Ok(_) => format!(
                "system resolver: no nameserver in {}: names go to the fallback below",
                self.resolv_conf.display()
            ),
            Err(_) => format!(
                "system resolver: no {}: names go to the fallback below",
                self.resolv_conf.display()
            ),
        });
        for b in &self.bad {
            v.push(format!(
                "[net] dns_servers: {b:?} is not \"ip\" or \"ip:port\" (ignored)"
            ));
        }
        let fb = self.fallback_servers().await;
        v.push(if fb.is_empty() {
            "fallback DNS servers: none ([net] dns_servers is empty, the OS publishes none, no default gateway)".into()
        } else {
            format!(
                "fallback DNS servers, in order: {}",
                fb.iter()
                    .map(|(a, s)| format!("{a} ({s})"))
                    .collect::<Vec<_>>()
                    .join(", ")
            )
        });
        v
    }
}

static GLOBAL: OnceLock<Resolver> = OnceLock::new();

/// Set `[net]` once, at start (before any lookup).
pub fn init(cfg: &NetConfig) {
    let _ = GLOBAL.set(Resolver::new(cfg));
}

pub fn global() -> &'static Resolver {
    GLOBAL.get_or_init(|| Resolver::new(&NetConfig::default()))
}

/// [`Resolver::lookup`] on the process's resolver.
pub async fn lookup(host: &str, port: u16) -> Result<Resolved, String> {
    global().lookup(host, port).await
}

/// "host:port" (or "[v6]:port") split; `None` without a valid port.
pub fn split_host_port(s: &str) -> Option<(&str, u16)> {
    let (h, p) = s.trim().rsplit_once(':')?;
    let port = p.parse().ok()?;
    let h = h.trim_matches(['[', ']']);
    (!h.is_empty()).then_some((h, port))
}

/// Run `f` to completion from synchronous code (doctor), inside or outside a runtime.
pub fn block_on<T>(f: impl std::future::Future<Output = T>) -> Option<T> {
    match tokio::runtime::Handle::try_current() {
        Ok(h) if h.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread => {
            Some(tokio::task::block_in_place(|| h.block_on(f)))
        }
        Ok(_) => None,
        Err(_) => tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .ok()
            .map(|rt| rt.block_on(f)),
    }
}

#[cfg(test)]
pub mod testutil {
    use std::collections::HashMap;
    use std::net::{IpAddr, SocketAddr};
    use std::sync::atomic::{AtomicU32, Ordering};
    use std::sync::Arc;

    /// A DNS server on loopback: names in `zone` get their addresses, others NXDOMAIN.
    /// Returns its address and a count of queries.
    pub async fn fake_dns(zone: HashMap<String, Vec<IpAddr>>) -> (SocketAddr, Arc<AtomicU32>) {
        let sock = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let addr = sock.local_addr().unwrap();
        let count = Arc::new(AtomicU32::new(0));
        let c = count.clone();
        tokio::spawn(async move {
            let mut buf = [0u8; 512];
            while let Ok((n, src)) = sock.recv_from(&mut buf).await {
                c.fetch_add(1, Ordering::SeqCst);
                let q = &buf[..n];
                let mut off = 12;
                let mut labels = Vec::new();
                while off < n && q[off] != 0 {
                    let l = usize::from(q[off]);
                    labels.push(String::from_utf8_lossy(&q[off + 1..off + 1 + l]).to_string());
                    off += 1 + l;
                }
                let name = labels.join(".");
                let r = match zone.get(&name) {
                    Some(ips) => super::dns::tests::reply(q, 0, ips, 120),
                    None => super::dns::tests::reply(q, 3, &[], 0),
                };
                let _ = sock.send_to(&r, src).await;
            }
        });
        (addr, count)
    }

    /// A loopback address where nothing answers (a bound socket that never replies).
    pub async fn silent_dns() -> (SocketAddr, tokio::net::UdpSocket) {
        let s = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        (s.local_addr().unwrap(), s)
    }
}

#[cfg(test)]
mod tests {
    use super::testutil::*;
    use super::*;
    use std::sync::atomic::Ordering;

    fn zone(name: &str, ip: &str) -> HashMap<String, Vec<IpAddr>> {
        HashMap::from([(name.to_string(), vec![ip.parse().unwrap()])])
    }

    #[test]
    fn config_parses() {
        let c: crate::config::Config = toml::from_str(
            "[net]\ndns_servers = [\"1.1.1.1\", \"10.0.0.1:5353\", \"[2001:db8::1]:53\"]\n",
        )
        .unwrap();
        assert_eq!(c.net.dns_servers.len(), 3);
        let r = Resolver::new(&c.net);
        assert_eq!(
            r.servers,
            vec![
                "1.1.1.1:53".parse().unwrap(),
                "10.0.0.1:5353".parse().unwrap(),
                "[2001:db8::1]:53".parse().unwrap()
            ]
        );
        assert!(r.bad.is_empty());
        let r = Resolver::new(&NetConfig {
            dns_servers: vec!["dns.example".into()],
        });
        assert_eq!(r.bad, vec!["dns.example".to_string()]);
        assert_eq!(
            crate::config::Config::default().net.dns_servers,
            Vec::<String>::new()
        );
        assert!(crate::config::Config::default().to_toml().contains("[net]"));
    }

    #[test]
    fn os_sources_are_read() {
        let t = "# c\nnameserver 10.0.0.1\nsearch lan\nnameserver fe80::1%eth0\nnameserver x\n";
        assert_eq!(
            resolv_conf_nameservers(t),
            vec![
                "10.0.0.1".parse::<IpAddr>().unwrap(),
                "fe80::1".parse().unwrap()
            ]
        );
        let p = "[net.bt.name]: [Android]\n[net.dns2]: [8.8.8.8]\n[net.dns1]: [192.168.2.8]\n\
                 [net.dns5]: [1.2.3.4]\n[net.dns3]: []\n";
        assert_eq!(
            getprop_nameservers(p),
            vec![
                ("net.dns1".to_string(), "192.168.2.8".parse().unwrap()),
                ("net.dns2".to_string(), "8.8.8.8".parse().unwrap())
            ]
        );
    }

    #[tokio::test]
    async fn os_property_program_and_gateway_follow_the_config_list() {
        let dir = tempfile::tempdir().unwrap();
        let gp = dir.path().join("getprop");
        std::fs::write(
            &gp,
            "#!/bin/sh\necho '[net.dns1]: [192.0.2.53]'\necho '[net.dns2]: [1.1.1.1]'\n",
        )
        .unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&gp, std::fs::Permissions::from_mode(0o755)).unwrap();
        let route = dir.path().join("route");
        std::fs::write(
            &route,
            "Iface\tDestination\tGateway\tFlags\nwlan0\t00000000\t010AA8C0\t0003\n",
        )
        .unwrap();
        let mut r = Resolver::for_test(&["1.1.1.1:53".parse().unwrap()]);
        r.getprop = gp;
        r.proc_route = route;
        let v = r.fallback_servers().await;
        assert_eq!(
            v,
            vec![
                ("1.1.1.1:53".parse().unwrap(), Source::Config),
                (
                    "192.0.2.53:53".parse().unwrap(),
                    Source::Property("net.dns1".into())
                ),
                ("192.168.10.1:53".parse().unwrap(), Source::Gateway),
            ],
            "net.dns2 repeats the config entry"
        );
        let d = r.doctor_lines().await.join("\n");
        assert!(d.contains("no /nonexistent/resolv.conf"), "{d}");
        assert!(
            d.contains("1.1.1.1:53 ([net] dns_servers), 192.0.2.53:53 (net.dns1), 192.168.10.1:53 (the default gateway)"),
            "{d}"
        );
    }

    #[tokio::test]
    async fn without_resolv_conf_the_fallback_server_answers_and_is_cached() {
        let (dead, _keep) = silent_dns().await;
        let (dns, count) = fake_dns(zone("stun.example.com", "198.51.100.9")).await;
        let r = Resolver::for_test(&[dead, dns]);
        let got = r.lookup("stun.example.com", 3478).await.unwrap();
        assert_eq!(got.addrs, vec!["198.51.100.9:3478".parse().unwrap()]);
        assert_eq!(got.via, "DNS 127.0.0.1 from [net] dns_servers (fallback)");
        let n = count.load(Ordering::SeqCst);
        let again = r.lookup("STUN.example.com.", 19302).await.unwrap();
        assert_eq!(again.addrs, vec!["198.51.100.9:19302".parse().unwrap()]);
        assert_eq!(
            count.load(Ordering::SeqCst),
            n,
            "the second lookup is cached"
        );
    }

    #[tokio::test]
    async fn failures_say_why_per_server() {
        let (dead, _keep) = silent_dns().await;
        let r = Resolver::for_test(&[dead]);
        let e = r.lookup("stun.example.com", 3478).await.unwrap_err();
        assert!(e.starts_with("no /nonexistent/resolv.conf"), "{e}");
        assert!(
            e.contains("fallback DNS: 127.0.0.1 from [net] dns_servers: no answer"),
            "{e}"
        );
        let (dns, _) = fake_dns(HashMap::new()).await;
        let e = Resolver::for_test(&[dns])
            .lookup("nope.example.com", 1)
            .await
            .unwrap_err();
        assert!(
            e.ends_with("DNS 127.0.0.1 from [net] dns_servers: no such name"),
            "{e}"
        );
        let e = Resolver::for_test(&[])
            .lookup("x.example", 1)
            .await
            .unwrap_err();
        assert!(e.contains("no fallback DNS server known"), "{e}");
        let lit = Resolver::for_test(&[])
            .lookup("192.0.2.1", 7)
            .await
            .unwrap();
        assert_eq!(lit.via, "IP literal");
    }

    #[test]
    fn host_port_split() {
        assert_eq!(split_host_port("a.example:8090"), Some(("a.example", 8090)));
        assert_eq!(split_host_port("[::1]:5"), Some(("::1", 5)));
        assert_eq!(split_host_port("a.example"), None);
        assert_eq!(split_host_port(":5"), None);
    }
}
