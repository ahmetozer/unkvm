// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Ahmet OZER

//! A minimal DNS client (RFC 1035): one UDP query for A and one for AAAA, recursion desired.
//! Only what [`super::Resolver`] needs to look up a host name when the system resolver cannot.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::time::Duration;
use tokio::net::UdpSocket;

const TYPE_A: u16 = 1;
const TYPE_AAAA: u16 = 28;
const CLASS_IN: u16 = 1;

/// One parsed reply: `Ok((addresses, smallest ttl))` or `Err(rcode)`.
type Reply = Result<(Vec<IpAddr>, u32), u8>;

/// What a server said for one name (both queries together).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Answer {
    pub addrs: Vec<IpAddr>,
    /// Smallest TTL of the address records, seconds.
    pub ttl: u32,
}

/// Why a server gave no address.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Failure {
    /// NXDOMAIN: the name does not exist (final, other servers are not asked).
    NoSuchName,
    /// The name exists but has no A or AAAA record (final as well).
    NoAddress,
    /// Nothing came back in time.
    NoAnswer,
    /// SERVFAIL, REFUSED and the like (the next server is asked).
    Rcode(u8),
    /// Sending failed (no route, bad address).
    Io(String),
}

impl std::fmt::Display for Failure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NoSuchName => write!(f, "no such name"),
            Self::NoAddress => write!(f, "no address record"),
            Self::NoAnswer => write!(f, "no answer"),
            Self::Rcode(2) => write!(f, "server failure"),
            Self::Rcode(5) => write!(f, "refused"),
            Self::Rcode(c) => write!(f, "error code {c}"),
            Self::Io(e) => write!(f, "{e}"),
        }
    }
}

/// A query for `name` of type `qtype` with id `id`. `None` for a name DNS cannot carry.
pub fn build_query(id: u16, name: &str, qtype: u16) -> Option<Vec<u8>> {
    let name = name.trim_end_matches('.');
    if name.is_empty() || name.len() > 253 {
        return None;
    }
    let mut b = Vec::with_capacity(18 + name.len());
    b.extend_from_slice(&id.to_be_bytes());
    b.extend_from_slice(&0x0100u16.to_be_bytes()); // RD
    b.extend_from_slice(&[0, 1, 0, 0, 0, 0, 0, 0]); // one question
    for label in name.split('.') {
        if label.is_empty() || label.len() > 63 || !label.is_ascii() {
            return None;
        }
        b.push(label.len() as u8);
        b.extend_from_slice(label.as_bytes());
    }
    b.push(0);
    b.extend_from_slice(&qtype.to_be_bytes());
    b.extend_from_slice(&CLASS_IN.to_be_bytes());
    Some(b)
}

/// Past a (possibly compressed) name starting at `off`.
fn skip_name(buf: &[u8], mut off: usize) -> Option<usize> {
    loop {
        let len = *buf.get(off)?;
        match len & 0xc0 {
            0 if len == 0 => return Some(off + 1),
            0 => off += 1 + usize::from(len),
            0xc0 => return (off + 2 <= buf.len()).then_some(off + 2),
            _ => return None,
        }
    }
}

fn be16(buf: &[u8], off: usize) -> Option<u16> {
    Some(u16::from_be_bytes([*buf.get(off)?, *buf.get(off + 1)?]))
}

/// A reply to query `id`: `Ok((addresses, smallest ttl))`, `Err(rcode)` for an error reply,
/// `None` when it is not a well-formed reply to that query.
pub fn parse_response(buf: &[u8], id: u16) -> Option<Reply> {
    if buf.len() < 12 || be16(buf, 0)? != id || buf[2] & 0x80 == 0 {
        return None;
    }
    let rcode = buf[3] & 0x0f;
    if rcode != 0 {
        return Some(Err(rcode));
    }
    let qd = be16(buf, 4)?;
    let an = be16(buf, 6)?;
    let mut off = 12;
    for _ in 0..qd {
        off = skip_name(buf, off)? + 4;
    }
    let mut addrs = Vec::new();
    let mut ttl = u32::MAX;
    for _ in 0..an {
        off = skip_name(buf, off)?;
        let ty = be16(buf, off)?;
        let class = be16(buf, off + 2)?;
        let t = u32::from_be_bytes(buf.get(off + 4..off + 8)?.try_into().ok()?);
        let len = usize::from(be16(buf, off + 8)?);
        let data = buf.get(off + 10..off + 10 + len)?;
        off += 10 + len;
        let ip = match (ty, class, len) {
            (TYPE_A, CLASS_IN, 4) => IpAddr::V4(Ipv4Addr::from(<[u8; 4]>::try_from(data).ok()?)),
            (TYPE_AAAA, CLASS_IN, 16) => {
                IpAddr::V6(Ipv6Addr::from(<[u8; 16]>::try_from(data).ok()?))
            }
            _ => continue, // CNAME and the like: the server follows them for us
        };
        addrs.push(ip);
        ttl = ttl.min(t);
    }
    let ttl = if addrs.is_empty() { 0 } else { ttl };
    Some(Ok((addrs, ttl)))
}

fn random_id() -> u16 {
    u16::from_be_bytes(crate::nat::stun::random_bytes::<2>())
}

/// Ask `server` for the A and AAAA records of `name`: both queries at once, `tries` rounds of
/// `wait` each. A round ends early once both replies are in.
pub async fn query(
    server: SocketAddr,
    name: &str,
    wait: Duration,
    tries: u32,
) -> Result<Answer, Failure> {
    let bind: SocketAddr = if server.is_ipv4() {
        (Ipv4Addr::UNSPECIFIED, 0).into()
    } else {
        (Ipv6Addr::UNSPECIFIED, 0).into()
    };
    let sock = UdpSocket::bind(bind)
        .await
        .map_err(|e| Failure::Io(e.to_string()))?;
    let mut buf = vec![0u8; 1500];
    let mut last = Failure::NoAnswer;
    for _ in 0..tries.max(1) {
        let ids = [random_id(), random_id()];
        let mut sent = 0;
        for (id, qtype) in ids.iter().zip([TYPE_A, TYPE_AAAA]) {
            let q = build_query(*id, name, qtype)
                .ok_or_else(|| Failure::Io("not a valid DNS name".into()))?;
            match sock.send_to(&q, server).await {
                Ok(_) => sent += 1,
                Err(e) => last = Failure::Io(e.to_string()),
            }
        }
        if sent == 0 {
            continue;
        }
        let mut got: [Option<Reply>; 2] = [None, None];
        let deadline = tokio::time::Instant::now() + wait;
        while got.iter().any(Option::is_none) {
            let r = tokio::time::timeout_at(deadline, sock.recv_from(&mut buf)).await;
            let Ok(Ok((n, src))) = r else { break };
            if src != server {
                continue;
            }
            for (i, id) in ids.iter().enumerate() {
                if got[i].is_none() {
                    if let Some(p) = parse_response(&buf[..n], *id) {
                        got[i] = Some(p);
                    }
                }
            }
        }
        let mut addrs = Vec::new();
        let mut ttl = u32::MAX;
        let mut empty_ok = false;
        for g in got.iter().flatten() {
            match g {
                Ok((a, t)) if !a.is_empty() => {
                    addrs.extend(a.iter().copied());
                    ttl = ttl.min(*t);
                }
                Ok(_) => empty_ok = true,
                Err(3) => return Err(Failure::NoSuchName),
                Err(c) => last = Failure::Rcode(*c),
            }
        }
        if !addrs.is_empty() {
            return Ok(Answer { addrs, ttl });
        }
        if empty_ok {
            return Err(Failure::NoAddress);
        }
    }
    Err(last)
}

#[cfg(test)]
pub mod tests {
    use super::*;

    /// A reply to `q` with the given records (`None` rcode 0); the name is a pointer to the question.
    pub fn reply(q: &[u8], rcode: u8, ips: &[IpAddr], ttl: u32) -> Vec<u8> {
        let qtype = u16::from_be_bytes([q[q.len() - 4], q[q.len() - 3]]);
        let recs: Vec<&IpAddr> = ips
            .iter()
            .filter(|ip| (qtype == TYPE_A) == ip.is_ipv4())
            .collect();
        let mut b = q.to_vec();
        b[2] = 0x81;
        b[3] = 0x80 | rcode;
        b[6..8].copy_from_slice(&(recs.len() as u16).to_be_bytes());
        for ip in recs {
            b.extend_from_slice(&[0xc0, 12]);
            b.extend_from_slice(&qtype.to_be_bytes());
            b.extend_from_slice(&CLASS_IN.to_be_bytes());
            b.extend_from_slice(&ttl.to_be_bytes());
            match ip {
                IpAddr::V4(a) => {
                    b.extend_from_slice(&4u16.to_be_bytes());
                    b.extend_from_slice(&a.octets());
                }
                IpAddr::V6(a) => {
                    b.extend_from_slice(&16u16.to_be_bytes());
                    b.extend_from_slice(&a.octets());
                }
            }
        }
        b
    }

    #[test]
    fn query_wire_format() {
        let q = build_query(0x1234, "stun.example.com.", TYPE_A).unwrap();
        assert_eq!(&q[..4], &[0x12, 0x34, 0x01, 0x00]);
        assert_eq!(&q[12..17], b"\x04stun");
        assert_eq!(&q[q.len() - 5..], &[0, 0, 1, 0, 1]);
        assert!(build_query(1, "", TYPE_A).is_none());
        assert!(build_query(1, "a..b", TYPE_A).is_none());
        assert!(build_query(1, &"x".repeat(64), TYPE_A).is_none());
    }

    #[test]
    fn replies_are_parsed_and_checked() {
        let q = build_query(7, "stun.example.com", TYPE_A).unwrap();
        let ip: IpAddr = "198.51.100.9".parse().unwrap();
        let r = reply(&q, 0, &[ip, "2001:db8::1".parse().unwrap()], 300);
        assert_eq!(parse_response(&r, 7), Some(Ok((vec![ip], 300))));
        assert_eq!(parse_response(&r, 8), None, "another id");
        assert_eq!(parse_response(&q, 7), None, "a query is no reply");
        assert_eq!(parse_response(&reply(&q, 3, &[], 0), 7), Some(Err(3)));
        assert_eq!(parse_response(&r[..r.len() - 2], 7), None, "truncated");
        let empty = reply(&q, 0, &[], 0);
        assert_eq!(parse_response(&empty, 7), Some(Ok((vec![], 0))));
    }
}
