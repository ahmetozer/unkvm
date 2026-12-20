// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Ahmet OZER

//! Where the home router is: the IPv4 gateway this machine sends internet traffic through, and
//! its own address toward it. Nothing is sent: the kernel's routing is asked (rtnetlink, all
//! tables, so policy routing as on Android counts too), then `/proc/net/route`, and a UDP socket
//! is `connect`ed (a route lookup only).

use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4, UdpSocket};
use std::time::Duration;

/// How long each kind of wait lasts. Tests make them short.
#[derive(Debug, Clone, Copy)]
pub struct Waits {
    /// SSDP search window.
    pub ssdp: Duration,
    /// Time allowed for one HTTP exchange with the router.
    pub http: Duration,
    /// NAT-PMP / PCP tries (RFC 6886: the wait doubles each time).
    pub udp_tries: u32,
    pub udp_first: Duration,
}

impl Default for Waits {
    fn default() -> Self {
        Self {
            ssdp: Duration::from_millis(2500),
            http: Duration::from_secs(5),
            udp_tries: 4,
            udp_first: Duration::from_millis(250),
        }
    }
}

/// The router as the NAT code talks to it. Only the default gateway's answers are believed.
#[derive(Debug, Clone)]
pub struct Target {
    pub gateway: Ipv4Addr,
    pub lan_ip: Ipv4Addr,
    /// Where M-SEARCH goes: 239.255.255.250:1900 (a fake in tests).
    pub ssdp: SocketAddr,
    /// Where M-SEARCH also goes as a unicast: the gateway's port 1900 (routers answer it, and it
    /// does not depend on which interface multicast leaves from). `None`: multicast only.
    pub ssdp_unicast: Option<SocketAddr>,
    /// The interface toward the gateway, when known.
    pub iface: Option<String>,
    /// How the gateway was found, for the status and the doctor.
    pub how: String,
    /// NAT-PMP / PCP port on the gateway: 5351 (a fake in tests).
    pub pmp_port: u16,
    pub waits: Waits,
}

impl Target {
    pub fn new(gateway: Ipv4Addr, lan_ip: Ipv4Addr) -> Self {
        Self {
            gateway,
            lan_ip,
            ssdp: SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::new(239, 255, 255, 250), 1900)),
            ssdp_unicast: Some(SocketAddr::V4(SocketAddrV4::new(gateway, 1900))),
            iface: None,
            how: String::new(),
            pmp_port: 5351,
            waits: Waits::default(),
        }
    }

    /// The network this target is on: a change of either address means another network.
    pub fn net_key(&self) -> (Ipv4Addr, Ipv4Addr) {
        (self.gateway, self.lan_ip)
    }

    pub fn pmp_addr(&self) -> SocketAddr {
        SocketAddr::new(self.gateway.into(), self.pmp_port)
    }
}

/// The default gateway out of the text of `/proc/net/route` (addresses are little-endian hex).
pub fn parse_proc_route(text: &str) -> Option<Ipv4Addr> {
    for line in text.lines().skip(1) {
        let f: Vec<&str> = line.split_whitespace().collect();
        if f.len() < 4 || f[1] != "00000000" {
            continue;
        }
        let flags = u32::from_str_radix(f[3], 16).unwrap_or(0);
        if flags & 2 == 0 {
            continue; // RTF_GATEWAY
        }
        let Ok(gw) = u32::from_str_radix(f[2], 16) else {
            continue;
        };
        let ip = Ipv4Addr::from(gw.swap_bytes());
        if !ip.is_unspecified() {
            return Some(ip);
        }
    }
    None
}

/// This machine's IPv4 address on the way to `gateway` (a route lookup, no packet).
pub fn lan_ip_toward(gateway: Ipv4Addr) -> Option<Ipv4Addr> {
    let s = UdpSocket::bind("0.0.0.0:0").ok()?;
    s.connect(SocketAddrV4::new(gateway, 9)).ok()?;
    match s.local_addr().ok()? {
        SocketAddr::V4(a) if !a.ip().is_unspecified() => Some(*a.ip()),
        _ => None,
    }
}

/// Where a route lookup toward "the internet" is aimed. No packet is sent to it.
const INTERNET: Ipv4Addr = Ipv4Addr::new(8, 8, 8, 8);

/// This machine's address for internet traffic (the address the WebRTC socket's STUN and
/// answers leave from: `route_source` in the engine does the same lookup).
pub fn internet_source() -> Option<Ipv4Addr> {
    lan_ip_toward(INTERNET)
}

fn iface_addrs(index: u32) -> Vec<Ipv4Addr> {
    let Some(name) = super::route::if_name(index) else {
        return Vec::new();
    };
    if_addrs::get_if_addrs()
        .unwrap_or_default()
        .into_iter()
        .filter(|i| i.name == name)
        .filter_map(|i| match i.ip() {
            std::net::IpAddr::V4(a) => Some(a),
            std::net::IpAddr::V6(_) => None,
        })
        .collect()
}

fn from_route(r: &super::route::Route, how: String) -> Option<Target> {
    let gateway = r.gateway?;
    let lan_ip = r
        .prefsrc
        .filter(|a| !a.is_unspecified())
        .or_else(|| lan_ip_toward(gateway))?;
    let mut t = Target::new(gateway, lan_ip);
    t.iface = r.oif.and_then(super::route::if_name);
    t.how = how;
    Some(t)
}

fn dev(t: &Target) -> String {
    t.iface
        .as_deref()
        .map_or_else(String::new, |d| format!(", {d}"))
}

/// The router of the network this machine is on now, in this order:
/// 1. the kernel's own route to the internet (`ip route get`: policy rules and every table);
/// 2. a default route with a gateway in any table, the one on the interface that carries the
///    internet source address first (`ip route show table all`);
/// 3. the main table's default route (`/proc/net/route`), where netlink is not available.
pub fn current_target() -> Option<Target> {
    use super::route;
    let src = internet_source();
    if let Ok(Some(r)) = route::get(INTERNET, None) {
        if r.gateway.is_some() {
            let how = format!(
                "route lookup toward the internet (table {}",
                route::table_name(r.table)
            );
            if let Some(mut t) = from_route(&r, how) {
                t.how = format!("{}{})", t.how, dev(&t));
                return Some(t);
            }
        }
    }
    if let Ok(all) = route::dump() {
        if let Some(r) = route::pick_default(&all, src, &iface_addrs) {
            let how = format!("default route in table {}", route::table_name(r.table));
            if let Some(mut t) = from_route(&r, how) {
                t.how = format!("{}{}", t.how, dev(&t));
                return Some(t);
            }
        }
    }
    let text = std::fs::read_to_string("/proc/net/route").ok()?;
    let gateway = parse_proc_route(&text)?;
    let lan_ip = lan_ip_toward(gateway)?;
    let mut t = Target::new(gateway, lan_ip);
    t.how = "default route in the main table (/proc/net/route)".into();
    Some(t)
}

/// Not routable on the internet: private, shared (carrier-grade NAT 100.64/10), loopback,
/// link-local, multicast, reserved, unspecified.
pub fn is_private_v4(ip: Ipv4Addr) -> bool {
    let o = ip.octets();
    ip.is_private()
        || ip.is_loopback()
        || ip.is_link_local()
        || ip.is_unspecified()
        || ip.is_multicast()
        || ip.is_broadcast()
        || o[0] >= 240
        || (o[0] == 100 && (64..=127).contains(&o[1]))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn route_table_gateway() {
        let t = "Iface\tDestination\tGateway\tFlags\tRefCnt\tUse\tMetric\tMask\n\
                 wlan0\t00000000\t010AA8C0\t0003\t0\t0\t600\t00000000\n\
                 wlan0\t000AA8C0\t00000000\t0001\t0\t0\t600\t00FFFFFF\n";
        assert_eq!(parse_proc_route(t), Some(Ipv4Addr::new(192, 168, 10, 1)));
        assert_eq!(parse_proc_route("Iface\n"), None);
        // a default route without the gateway flag is not a gateway
        let t2 = "h\nusb0\t00000000\t010AA8C0\t0001\t0\t0\t0\t0\n";
        assert_eq!(parse_proc_route(t2), None);
    }

    #[test]
    fn this_machine_finds_a_gateway_the_way_the_kernel_routes() {
        // Not every build host has a default route; when it has one, the lookup names how.
        if let Some(t) = current_target() {
            assert!(!t.how.is_empty());
            assert_eq!(
                t.ssdp_unicast,
                Some(SocketAddr::new(t.gateway.into(), 1900))
            );
        }
    }

    #[test]
    fn private_ranges() {
        for ip in [
            "10.1.2.3",
            "192.168.0.1",
            "172.16.0.1",
            "100.64.0.1",
            "100.127.1.1",
            "127.0.0.1",
            "169.254.1.1",
            "0.0.0.0",
        ] {
            assert!(is_private_v4(ip.parse().unwrap()), "{ip}");
        }
        for ip in ["8.8.8.8", "100.128.0.1", "172.32.0.1", "93.184.216.34"] {
            assert!(!is_private_v4(ip.parse().unwrap()), "{ip}");
        }
    }
}
