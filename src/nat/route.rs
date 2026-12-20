// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Ahmet OZER

//! The IPv4 routing tables through rtnetlink: what the kernel does for a packet to the internet
//! (`ip route get`), and every table's default routes (`ip route show table all`). Read only;
//! nothing leaves the machine.
//!
//! `/proc/net/route` shows the main table alone. Systems with policy routing (Android: one table
//! per network, chosen by `ip rule`) have no default route there, so the gateway is found here.

use std::net::Ipv4Addr;
use std::time::Duration;

const RTM_NEWROUTE: u16 = 24;
const RTM_GETROUTE: u16 = 26;
const NLMSG_ERROR: u16 = 2;
const NLMSG_DONE: u16 = 3;
const NLM_F_REQUEST: u16 = 1;
const NLM_F_DUMP: u16 = 0x300;
const RTA_DST: u16 = 1;
const RTA_SRC: u16 = 2;
const RTA_OIF: u16 = 4;
const RTA_GATEWAY: u16 = 5;
const RTA_PRIORITY: u16 = 6;
const RTA_PREFSRC: u16 = 7;
const RTA_TABLE: u16 = 15;
const RTN_UNICAST: u8 = 1;
/// rtm_flags: report the table the lookup used (not always "main").
const RTM_F_LOOKUP_TABLE: u32 = 0x1000;
pub const TABLE_MAIN: u32 = 254;

/// One IPv4 route as the kernel reports it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Route {
    pub table: u32,
    pub dst: Ipv4Addr,
    pub dst_len: u8,
    pub kind: u8,
    pub gateway: Option<Ipv4Addr>,
    pub oif: Option<u32>,
    pub prefsrc: Option<Ipv4Addr>,
    pub priority: u32,
}

impl Route {
    /// A default route through a gateway.
    pub fn is_default_via(&self) -> bool {
        self.dst_len == 0 && self.kind == RTN_UNICAST && self.gateway.is_some()
    }
}

/// "main", "local", "default" or the number.
pub fn table_name(t: u32) -> String {
    match t {
        254 => "main".into(),
        255 => "local".into(),
        253 => "default".into(),
        n => n.to_string(),
    }
}

fn u16_at(b: &[u8], i: usize) -> Option<u16> {
    Some(u16::from_ne_bytes(b.get(i..i + 2)?.try_into().ok()?))
}

fn u32_at(b: &[u8], i: usize) -> Option<u32> {
    Some(u32::from_ne_bytes(b.get(i..i + 4)?.try_into().ok()?))
}

fn v4(b: &[u8]) -> Option<Ipv4Addr> {
    let o: [u8; 4] = b.get(..4)?.try_into().ok()?;
    Some(Ipv4Addr::from(o))
}

const fn align4(n: usize) -> usize {
    (n + 3) & !3
}

/// What a batch of netlink messages says: the IPv4 routes in it, whether the dump is done, and
/// an error the kernel answered with (negative errno).
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Parsed {
    pub routes: Vec<Route>,
    pub done: bool,
    pub error: Option<i32>,
}

/// Parse one `recv` worth of netlink messages (native byte order, as the kernel sends them).
pub fn parse(buf: &[u8]) -> Parsed {
    let mut out = Parsed::default();
    let mut at = 0;
    while at + 16 <= buf.len() {
        let Some(len) = u32_at(buf, at).map(|l| l as usize) else {
            break;
        };
        if len < 16 || at + len > buf.len() {
            break;
        }
        let ty = u16_at(buf, at + 4).unwrap_or(0);
        let body = &buf[at + 16..at + len];
        match ty {
            NLMSG_DONE => out.done = true,
            NLMSG_ERROR => {
                let e = body
                    .get(..4)
                    .map(|b| i32::from_ne_bytes(b.try_into().unwrap_or([0; 4])))
                    .unwrap_or(0);
                if e != 0 {
                    out.error = Some(e);
                }
                out.done = true;
            }
            RTM_NEWROUTE => {
                if let Some(r) = parse_route(body) {
                    out.routes.push(r);
                }
            }
            _ => {}
        }
        at += align4(len);
    }
    out
}

fn parse_route(b: &[u8]) -> Option<Route> {
    // struct rtmsg: family, dst_len, src_len, tos, table, protocol, scope, type, flags(u32)
    if b.len() < 12 || i32::from(b[0]) != libc::AF_INET {
        return None;
    }
    let mut r = Route {
        table: u32::from(b[4]),
        dst: Ipv4Addr::UNSPECIFIED,
        dst_len: b[1],
        kind: b[7],
        gateway: None,
        oif: None,
        prefsrc: None,
        priority: 0,
    };
    let mut at = 12;
    while at + 4 <= b.len() {
        let len = usize::from(u16_at(b, at)?);
        let ty = u16_at(b, at + 2)? & 0x3fff;
        if len < 4 || at + len > b.len() {
            break;
        }
        let d = &b[at + 4..at + len];
        match ty {
            RTA_DST => r.dst = v4(d)?,
            RTA_GATEWAY => r.gateway = v4(d),
            RTA_PREFSRC => r.prefsrc = v4(d),
            RTA_OIF => r.oif = u32_at(d, 0),
            RTA_TABLE => r.table = u32_at(d, 0).unwrap_or(r.table),
            RTA_PRIORITY => r.priority = u32_at(d, 0).unwrap_or(0),
            _ => {}
        }
        at += align4(len);
    }
    Some(r)
}

fn attr(out: &mut Vec<u8>, ty: u16, data: &[u8]) {
    let len = 4 + data.len();
    out.extend_from_slice(&u16::try_from(len).unwrap_or(0).to_ne_bytes());
    out.extend_from_slice(&ty.to_ne_bytes());
    out.extend_from_slice(data);
    out.resize(align4(out.len()), 0);
}

/// An RTM_GETROUTE request: a dump of every table, or the route to `dst` (from `src`).
pub fn request(seq: u32, dst: Option<Ipv4Addr>, src: Option<Ipv4Addr>) -> Vec<u8> {
    let mut m = vec![0u8; 16];
    let flags = if dst.is_some() {
        NLM_F_REQUEST
    } else {
        NLM_F_REQUEST | NLM_F_DUMP
    };
    m[4..6].copy_from_slice(&RTM_GETROUTE.to_ne_bytes());
    m[6..8].copy_from_slice(&flags.to_ne_bytes());
    m[8..12].copy_from_slice(&seq.to_ne_bytes());
    // rtmsg
    let mut rt = [0u8; 12];
    rt[0] = libc::AF_INET as u8;
    rt[1] = if dst.is_some() { 32 } else { 0 };
    rt[2] = if src.is_some() { 32 } else { 0 };
    if dst.is_some() {
        rt[8..12].copy_from_slice(&RTM_F_LOOKUP_TABLE.to_ne_bytes());
    }
    m.extend_from_slice(&rt);
    if let Some(d) = dst {
        attr(&mut m, RTA_DST, &d.octets());
    }
    if let Some(s) = src {
        attr(&mut m, RTA_SRC, &s.octets());
    }
    let len = u32::try_from(m.len()).unwrap_or(0);
    m[0..4].copy_from_slice(&len.to_ne_bytes());
    m
}

/// A netlink socket, closed on drop.
struct Sock(libc::c_int);

impl Drop for Sock {
    fn drop(&mut self) {
        // SAFETY: the descriptor is ours and closed once.
        unsafe { libc::close(self.0) };
    }
}

fn talk(req: &[u8]) -> std::io::Result<Vec<Route>> {
    // SAFETY: plain socket calls on a descriptor this function owns; buffers outlive the calls.
    unsafe {
        let fd = libc::socket(
            libc::AF_NETLINK,
            libc::SOCK_RAW | libc::SOCK_CLOEXEC,
            libc::NETLINK_ROUTE,
        );
        if fd < 0 {
            return Err(std::io::Error::last_os_error());
        }
        let s = Sock(fd);
        let tv = libc::timeval {
            tv_sec: 1,
            tv_usec: 0,
        };
        libc::setsockopt(
            s.0,
            libc::SOL_SOCKET,
            libc::SO_RCVTIMEO,
            std::ptr::addr_of!(tv).cast(),
            std::mem::size_of::<libc::timeval>() as libc::socklen_t,
        );
        let mut sa: libc::sockaddr_nl = std::mem::zeroed();
        sa.nl_family = libc::AF_NETLINK as libc::sa_family_t;
        let n = libc::sendto(
            s.0,
            req.as_ptr().cast(),
            req.len(),
            0,
            std::ptr::addr_of!(sa).cast(),
            std::mem::size_of::<libc::sockaddr_nl>() as libc::socklen_t,
        );
        if n < 0 {
            return Err(std::io::Error::last_os_error());
        }
        let dump = u16_at(req, 6).unwrap_or(0) & NLM_F_DUMP != 0;
        let mut routes = Vec::new();
        let mut buf = vec![0u8; 32 * 1024];
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        loop {
            let n = libc::recv(s.0, buf.as_mut_ptr().cast(), buf.len(), 0);
            if n < 0 {
                return Err(std::io::Error::last_os_error());
            }
            let p = parse(&buf[..n as usize]);
            if let Some(e) = p.error {
                return Err(std::io::Error::from_raw_os_error(-e));
            }
            let got = !p.routes.is_empty();
            routes.extend(p.routes);
            if p.done || (!dump && got) || std::time::Instant::now() > deadline {
                return Ok(routes);
            }
        }
    }
}

/// The route the kernel takes to `dst` (`ip route get dst [from src]`), policy rules included.
pub fn get(dst: Ipv4Addr, src: Option<Ipv4Addr>) -> std::io::Result<Option<Route>> {
    Ok(talk(&request(1, Some(dst), src))?.into_iter().next())
}

/// Every IPv4 route of every table (`ip -4 route show table all`).
pub fn dump() -> std::io::Result<Vec<Route>> {
    talk(&request(2, None, None))
}

/// An interface's name from its index.
pub fn if_name(index: u32) -> Option<String> {
    let mut buf = [0 as libc::c_char; libc::IF_NAMESIZE];
    // SAFETY: the buffer is IF_NAMESIZE long, as if_indextoname requires.
    let p = unsafe { libc::if_indextoname(index, buf.as_mut_ptr()) };
    if p.is_null() {
        return None;
    }
    // SAFETY: if_indextoname wrote a NUL-terminated name into buf.
    let c = unsafe { std::ffi::CStr::from_ptr(buf.as_ptr()) };
    Some(c.to_string_lossy().into_owned())
}

/// The default route to use out of all tables: the one on the interface that carries `src` (the
/// address the kernel sends internet traffic from), else the main table's, else the one with the
/// lowest metric. `addrs_of` gives an interface's IPv4 addresses.
pub fn pick_default(
    routes: &[Route],
    src: Option<Ipv4Addr>,
    addrs_of: &dyn Fn(u32) -> Vec<Ipv4Addr>,
) -> Option<Route> {
    let carries = |r: &Route| {
        src.is_some_and(|s| r.prefsrc == Some(s) || r.oif.is_some_and(|i| addrs_of(i).contains(&s)))
    };
    let mut c: Vec<&Route> = routes
        .iter()
        .filter(|r| r.is_default_via() && r.table != 255)
        .collect();
    c.sort_by_key(|r| (!carries(r), r.table != TABLE_MAIN, r.priority));
    c.first().map(|r| (*r).clone())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An RTM_NEWROUTE message as the kernel would send it.
    fn msg(r: &Route) -> Vec<u8> {
        let mut b = vec![0u8; 16];
        b[4..6].copy_from_slice(&RTM_NEWROUTE.to_ne_bytes());
        let mut rt = [0u8; 12];
        rt[0] = libc::AF_INET as u8;
        rt[1] = r.dst_len;
        rt[4] = u8::try_from(r.table).unwrap_or(252); // RT_TABLE_COMPAT; the attribute has it
        rt[7] = r.kind;
        b.extend_from_slice(&rt);
        attr(&mut b, RTA_TABLE, &r.table.to_ne_bytes());
        if r.dst_len > 0 {
            attr(&mut b, RTA_DST, &r.dst.octets());
        }
        if let Some(g) = r.gateway {
            attr(&mut b, RTA_GATEWAY, &g.octets());
        }
        if let Some(s) = r.prefsrc {
            attr(&mut b, RTA_PREFSRC, &s.octets());
        }
        if let Some(o) = r.oif {
            attr(&mut b, RTA_OIF, &o.to_ne_bytes());
        }
        attr(&mut b, RTA_PRIORITY, &r.priority.to_ne_bytes());
        let len = u32::try_from(b.len()).unwrap();
        b[0..4].copy_from_slice(&len.to_ne_bytes());
        b
    }

    fn done() -> Vec<u8> {
        let mut b = vec![0u8; 20];
        b[0..4].copy_from_slice(&20u32.to_ne_bytes());
        b[4..6].copy_from_slice(&NLMSG_DONE.to_ne_bytes());
        b
    }

    fn r(table: u32, gw: Option<&str>, oif: u32, src: Option<&str>) -> Route {
        Route {
            table,
            dst: Ipv4Addr::UNSPECIFIED,
            dst_len: 0,
            kind: RTN_UNICAST,
            gateway: gw.map(|g| g.parse().unwrap()),
            oif: Some(oif),
            prefsrc: src.map(|s| s.parse().unwrap()),
            priority: 0,
        }
    }

    /// The phone's tables (Android policy routing): no default route in main, one per network
    /// in its own table, and a device-only default for dummy0.
    fn phone() -> Vec<Route> {
        let mut lan = r(TABLE_MAIN, None, 3, Some("192.168.1.20"));
        lan.dst = Ipv4Addr::new(192, 168, 1, 0);
        lan.dst_len = 24;
        vec![
            r(1003, None, 9, None),             // default dev dummy0 table dummy0
            r(1035, Some("10.0.0.2"), 2, None), // default via 10.0.0.2 dev wlan0 table wlan0
            r(200, Some("192.168.1.1"), 3, Some("192.168.1.20")), // default via 192.168.1.1 dev eth0 table 200
            lan,
        ]
    }

    fn phone_addrs(i: u32) -> Vec<Ipv4Addr> {
        match i {
            2 => vec![Ipv4Addr::new(10, 0, 0, 18)],
            3 => vec![Ipv4Addr::new(192, 168, 1, 20)],
            _ => vec![],
        }
    }

    #[test]
    fn a_dump_of_all_tables_is_parsed() {
        let mut buf = Vec::new();
        for x in phone() {
            buf.extend(msg(&x));
        }
        buf.extend(done());
        let p = parse(&buf);
        assert!(p.done);
        assert_eq!(p.error, None);
        assert_eq!(p.routes, phone());
    }

    #[test]
    fn an_error_answer_is_reported() {
        let mut b = vec![0u8; 36];
        b[0..4].copy_from_slice(&36u32.to_ne_bytes());
        b[4..6].copy_from_slice(&NLMSG_ERROR.to_ne_bytes());
        b[16..20].copy_from_slice(&(-libc::ENETUNREACH).to_ne_bytes());
        assert_eq!(parse(&b).error, Some(-libc::ENETUNREACH));
        // error 0 is an acknowledgement
        b[16..20].copy_from_slice(&0i32.to_ne_bytes());
        assert_eq!(parse(&b).error, None);
        // truncated input does not panic
        assert_eq!(parse(&b[..10]), Parsed::default());
    }

    #[test]
    fn without_a_main_default_route_the_table_of_the_source_address_wins() {
        let src = Some(Ipv4Addr::new(192, 168, 1, 20));
        let got = pick_default(&phone(), src, &phone_addrs).unwrap();
        assert_eq!(got.gateway, Some(Ipv4Addr::new(192, 168, 1, 1)));
        assert_eq!(got.table, 200);
        // traffic leaving from wlan0's address: the wlan0 table
        let got = pick_default(&phone(), Some(Ipv4Addr::new(10, 0, 0, 18)), &phone_addrs).unwrap();
        assert_eq!(got.gateway, Some(Ipv4Addr::new(10, 0, 0, 2)));
        // the source unknown: still a gateway, never the device-only route
        assert!(pick_default(&phone(), None, &phone_addrs)
            .unwrap()
            .gateway
            .is_some());
    }

    #[test]
    fn main_is_preferred_when_the_source_says_nothing() {
        let mut v = phone();
        v.push(r(TABLE_MAIN, Some("192.168.1.1"), 7, None));
        let got = pick_default(&v, None, &phone_addrs).unwrap();
        assert_eq!(got.gateway, Some(Ipv4Addr::new(192, 168, 1, 1)));
        assert!(pick_default(&[], None, &phone_addrs).is_none());
    }

    #[test]
    fn requests_are_well_formed() {
        let q = request(
            7,
            Some(Ipv4Addr::new(8, 8, 8, 8)),
            Some(Ipv4Addr::new(192, 168, 1, 20)),
        );
        assert_eq!(u32_at(&q, 0).unwrap() as usize, q.len());
        assert_eq!(u16_at(&q, 4), Some(RTM_GETROUTE));
        assert_eq!(u16_at(&q, 6), Some(NLM_F_REQUEST));
        assert_eq!(q[16 + 1], 32);
        assert_eq!(&q[32..36], &[8, 8, 8, 8]);
        let d = request(8, None, None);
        assert_eq!(u16_at(&d, 6), Some(NLM_F_REQUEST | NLM_F_DUMP));
        assert_eq!(d.len(), 28);
    }

    #[test]
    fn the_kernel_answers_on_this_machine() {
        // Whatever this machine's routes are: the calls work and a lookup of loopback finds it.
        let all = dump().expect("netlink dump");
        assert!(
            all.iter().any(|r| r.table == 255),
            "the local table is in a full dump"
        );
        let lo = get(Ipv4Addr::LOCALHOST, None)
            .expect("route get")
            .expect("a route");
        assert_eq!(lo.kind, 2, "RTN_LOCAL");
    }
}
