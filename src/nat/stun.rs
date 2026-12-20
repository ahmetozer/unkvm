// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Ahmet OZER

//! A minimal STUN (RFC 5389) Binding client and the link it sends through.
//!
//! The request must leave from the very UDP socket the WebRTC engine listens on: the reply
//! then shows the NAT binding peers really reach, and the request itself keeps that binding
//! alive. This module does not own that socket. It talks through a [`StunLink`]; the other
//! end, [`StunEngineEnd`], is held by whoever owns the socket (the WebRTC engine):
//!
//! * drain `StunEngineEnd::outgoing` and `send_to` each `(dest, bytes)` on the engine socket;
//! * for a datagram that no session claims, call `StunEngineEnd::offer(src, bytes)`; it
//!   returns `true` when the datagram was a STUN Binding response the NAT module is waiting
//!   for (the engine drops it then). `StunEngineEnd::expects(src)` says whether a reply from
//!   that source address is awaited, for routing before the engine's own STUN handling.
//!
//! [`ephemeral_link`] (separate socket, reports the address but not the real binding) exists
//! for tests and for use before the engine is wired.

use super::net::is_private_v4;
use std::net::{Ipv4Addr, SocketAddr};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::mpsc;

pub const MAGIC: u32 = 0x2112_A442;
const BINDING_REQUEST: u16 = 0x0001;
const BINDING_SUCCESS: u16 = 0x0101;
const XOR_MAPPED_ADDRESS: u16 = 0x0020;
const MAPPED_ADDRESS: u16 = 0x0001;

/// Public servers asked when `[nat] stun_servers` is empty.
pub const DEFAULT_SERVERS: [&str; 2] = ["stun.l.google.com:19302", "stun.cloudflare.com:3478"];

/// A datagram between the NAT module and the socket owner.
pub type Datagram = (SocketAddr, Vec<u8>);

pub fn random_bytes<const N: usize>() -> [u8; N] {
    let mut b = [0u8; N];
    aws_lc_rs::rand::fill(&mut b).expect("system random");
    b
}

pub fn binding_request(txid: &[u8; 12]) -> [u8; 20] {
    let mut b = [0u8; 20];
    b[0..2].copy_from_slice(&BINDING_REQUEST.to_be_bytes());
    b[4..8].copy_from_slice(&MAGIC.to_be_bytes());
    b[8..20].copy_from_slice(txid);
    b
}

/// Cheap test the socket owner can run on any datagram: a STUN Binding success response
/// (first two bits 0, type 0x0101, magic cookie, consistent length).
pub fn is_binding_success(buf: &[u8]) -> bool {
    buf.len() >= 20
        && buf[0] & 0xc0 == 0
        && u16::from_be_bytes([buf[0], buf[1]]) == BINDING_SUCCESS
        && u32::from_be_bytes([buf[4], buf[5], buf[6], buf[7]]) == MAGIC
        && usize::from(u16::from_be_bytes([buf[2], buf[3]])) + 20 == buf.len()
}

/// The mapped address of a Binding success for `txid`; `None` when it is anything else.
/// IPv4 only (the NAT in question is IPv4).
pub fn parse_binding_success(buf: &[u8], txid: &[u8; 12]) -> Option<SocketAddr> {
    if !is_binding_success(buf) || buf[8..20] != txid[..] {
        return None;
    }
    let mut plain = None;
    let mut off = 20;
    while off + 4 <= buf.len() {
        let ty = u16::from_be_bytes([buf[off], buf[off + 1]]);
        let len = usize::from(u16::from_be_bytes([buf[off + 2], buf[off + 3]]));
        let start = off + 4;
        if start + len > buf.len() {
            return None;
        }
        let v = &buf[start..start + len];
        if (ty == XOR_MAPPED_ADDRESS || ty == MAPPED_ADDRESS) && len == 8 && v[1] == 1 {
            let x = ty == XOR_MAPPED_ADDRESS;
            let mut port = u16::from_be_bytes([v[2], v[3]]);
            let mut ip = u32::from_be_bytes([v[4], v[5], v[6], v[7]]);
            if x {
                port ^= (MAGIC >> 16) as u16;
                ip ^= MAGIC;
                return Some(SocketAddr::new(Ipv4Addr::from(ip).into(), port));
            }
            plain.get_or_insert(SocketAddr::new(Ipv4Addr::from(ip).into(), port));
        }
        off = start + ((len + 3) & !3);
    }
    plain
}

/// `host:port` entries of `[nat] stun_servers`. Bad entries are named in the error.
pub fn parse_servers(list: &[String]) -> Result<Vec<(String, u16)>, String> {
    list.iter()
        .map(|s| {
            let (h, p) = s
                .rsplit_once(':')
                .ok_or_else(|| format!("stun server {s:?}: want host:port"))?;
            let port: u16 = p
                .parse()
                .ok()
                .filter(|p| *p != 0)
                .ok_or_else(|| format!("stun server {s:?}: bad port"))?;
            if h.is_empty() {
                return Err(format!("stun server {s:?}: no host"));
            }
            Ok((h.to_string(), port))
        })
        .collect()
}

/// Both halves of a link: `(NAT module side, socket owner side)`.
pub fn stun_link() -> (StunLink, StunEngineEnd) {
    let (out_tx, out_rx) = mpsc::channel(16);
    let (in_tx, in_rx) = mpsc::channel(16);
    let pending = Arc::new(Mutex::new(Vec::new()));
    (
        StunLink {
            out: out_tx,
            inc: in_rx,
            pending: pending.clone(),
            shared: true,
        },
        StunEngineEnd {
            outgoing: out_rx,
            incoming: in_tx,
            pending,
        },
    )
}

/// The NAT module's end: sends requests, receives responses.
pub struct StunLink {
    out: mpsc::Sender<Datagram>,
    inc: mpsc::Receiver<Datagram>,
    pending: Arc<Mutex<Vec<SocketAddr>>>,
    /// false for a separate socket: the port seen is then not the WebRTC port's binding.
    pub shared: bool,
}

/// The socket owner's end, see the module docs.
pub struct StunEngineEnd {
    /// `(destination, bytes)` to send from the shared socket.
    pub outgoing: mpsc::Receiver<Datagram>,
    incoming: mpsc::Sender<Datagram>,
    pending: Arc<Mutex<Vec<SocketAddr>>>,
}

impl StunEngineEnd {
    /// Is a reply from `src` awaited right now?
    pub fn expects(&self, src: SocketAddr) -> bool {
        self.pending.lock().is_ok_and(|p| p.contains(&src))
    }

    /// Hand over a datagram nobody else claimed. `true`: it was a Binding success from a
    /// server the NAT module asked, and has been taken; `false`: not ours, handle it as usual.
    pub fn offer(&self, src: SocketAddr, data: &[u8]) -> bool {
        if !is_binding_success(data) || !self.expects(src) {
            return false;
        }
        // A full channel drops the reply: the query times out and is asked again.
        let _ = self.incoming.try_send((src, data.to_vec()));
        true
    }
}

/// Forward a link's traffic over `socket` until `end.outgoing` closes. Used for the
/// separate-socket link and in tests; the WebRTC engine does the equivalent in its own loop.
pub async fn run_on_socket(mut end: StunEngineEnd, socket: Arc<tokio::net::UdpSocket>) {
    let mut buf = vec![0u8; 2048];
    loop {
        tokio::select! {
            out = end.outgoing.recv() => match out {
                Some((dest, data)) => { let _ = socket.send_to(&data, dest).await; }
                None => return,
            },
            r = socket.recv_from(&mut buf) => {
                if let Ok((n, src)) = r {
                    end.offer(src, &buf[..n]);
                }
            }
        }
    }
}

/// A link over a socket of its own (ephemeral port). The public IP it reports is right, the
/// port is not the WebRTC port's.
pub async fn ephemeral_link() -> std::io::Result<StunLink> {
    let socket = Arc::new(tokio::net::UdpSocket::bind("0.0.0.0:0").await?);
    let (mut link, end) = stun_link();
    link.shared = false;
    tokio::spawn(run_on_socket(end, socket));
    Ok(link)
}

/// What a server saw.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Seen {
    pub server: SocketAddr,
    pub addr: SocketAddr,
}

impl StunLink {
    /// Ask every server in `servers` at once; the first valid answer with a public address
    /// wins. `None` after `timeout`.
    pub async fn query(&mut self, servers: &[SocketAddr], timeout: Duration) -> Option<Seen> {
        while self.inc.try_recv().is_ok() {} // late answers of an earlier query
        let mut asked: Vec<(SocketAddr, [u8; 12])> = Vec::new();
        for s in servers {
            let txid = random_bytes::<12>();
            asked.push((*s, txid));
        }
        if let Ok(mut p) = self.pending.lock() {
            *p = asked.iter().map(|(s, _)| *s).collect();
        }
        for (s, txid) in &asked {
            if self
                .out
                .send((*s, binding_request(txid).to_vec()))
                .await
                .is_err()
            {
                break;
            }
        }
        let deadline = tokio::time::Instant::now() + timeout;
        let mut found = None;
        while let Ok(Some((src, data))) = tokio::time::timeout_at(deadline, self.inc.recv()).await {
            let Some((_, txid)) = asked.iter().find(|(s, _)| *s == src) else {
                continue;
            };
            if let Some(addr) = parse_binding_success(&data, txid) {
                // Only an address a server on the internet can have seen counts.
                if matches!(addr.ip(), std::net::IpAddr::V4(ip) if !is_private_v4(ip)) {
                    found = Some(Seen { server: src, addr });
                    break;
                }
            }
        }
        if let Ok(mut p) = self.pending.lock() {
            p.clear();
        }
        found
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;

    /// A Binding success naming `addr` (XOR-MAPPED-ADDRESS), or MAPPED-ADDRESS when `xor` is false.
    pub fn success(txid: &[u8; 12], addr: SocketAddr, xor: bool) -> Vec<u8> {
        let SocketAddr::V4(a) = addr else {
            panic!("v4 only")
        };
        let mut port = a.port();
        let mut ip = u32::from(*a.ip());
        if xor {
            port ^= (MAGIC >> 16) as u16;
            ip ^= MAGIC;
        }
        let mut b = Vec::new();
        b.extend_from_slice(&BINDING_SUCCESS.to_be_bytes());
        b.extend_from_slice(&12u16.to_be_bytes());
        b.extend_from_slice(&MAGIC.to_be_bytes());
        b.extend_from_slice(txid);
        b.extend_from_slice(
            &(if xor {
                XOR_MAPPED_ADDRESS
            } else {
                MAPPED_ADDRESS
            })
            .to_be_bytes(),
        );
        b.extend_from_slice(&8u16.to_be_bytes());
        b.extend_from_slice(&[0, 1]);
        b.extend_from_slice(&port.to_be_bytes());
        b.extend_from_slice(&ip.to_be_bytes());
        b
    }

    /// A STUN server on loopback that answers every Binding request with the sender's
    /// address replaced by `report` (the sender is 127.0.0.1 and not public).
    pub async fn fake_server(
        report: SocketAddr,
    ) -> (
        SocketAddr,
        tokio::task::JoinHandle<()>,
        Arc<std::sync::atomic::AtomicUsize>,
    ) {
        let sock = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let addr = sock.local_addr().unwrap();
        let count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let c = count.clone();
        let h = tokio::spawn(async move {
            let mut buf = [0u8; 512];
            while let Ok((n, from)) = sock.recv_from(&mut buf).await {
                if n == 20 && u16::from_be_bytes([buf[0], buf[1]]) == BINDING_REQUEST {
                    c.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    let mut txid = [0u8; 12];
                    txid.copy_from_slice(&buf[8..20]);
                    let _ = sock.send_to(&success(&txid, report, true), from).await;
                }
            }
        });
        (addr, h, count)
    }

    #[test]
    fn request_layout() {
        let r = binding_request(&[7; 12]);
        assert_eq!(&r[..8], &[0, 1, 0, 0, 0x21, 0x12, 0xa4, 0x42]);
        assert_eq!(&r[8..], &[7; 12]);
    }

    #[test]
    fn parses_xor_and_plain_mapped_address() {
        let tx = [3u8; 12];
        let a: SocketAddr = "203.0.113.9:54321".parse().unwrap();
        assert_eq!(parse_binding_success(&success(&tx, a, true), &tx), Some(a));
        assert_eq!(parse_binding_success(&success(&tx, a, false), &tx), Some(a));
        // another transaction id, truncated, wrong type
        assert_eq!(
            parse_binding_success(&success(&tx, a, true), &[4u8; 12]),
            None
        );
        let ok = success(&tx, a, true);
        assert_eq!(parse_binding_success(&ok[..ok.len() - 4], &tx), None);
        let mut bad = ok.clone();
        bad[1] = 0x11;
        assert_eq!(parse_binding_success(&bad, &tx), None);
        assert!(is_binding_success(&ok));
        assert!(!is_binding_success(&binding_request(&tx)));
    }

    #[test]
    fn server_list_parsing() {
        let v = parse_servers(&["a.example:3478".into(), "1.2.3.4:19302".into()]).unwrap();
        assert_eq!(
            v,
            vec![("a.example".into(), 3478), ("1.2.3.4".into(), 19302)]
        );
        assert!(parse_servers(&["nohost".into()]).is_err());
        assert!(parse_servers(&["h:0".into()]).is_err());
        assert!(parse_servers(&[":5".into()]).is_err());
        assert!(parse_servers(&["h:99999".into()]).is_err());
    }

    #[tokio::test]
    async fn query_against_a_fake_server() {
        let seen: SocketAddr = "198.51.100.7:40001".parse().unwrap();
        let (server, h, count) = fake_server(seen).await;
        let mut link = ephemeral_link().await.unwrap();
        assert!(!link.shared);
        let r = link.query(&[server], Duration::from_secs(2)).await.unwrap();
        assert_eq!(r, Seen { server, addr: seen });
        assert_eq!(count.load(std::sync::atomic::Ordering::SeqCst), 1);
        h.abort();
    }

    #[tokio::test]
    async fn a_private_answer_is_not_believed_and_silence_times_out() {
        let (server, h, _) = fake_server("192.168.1.5:1000".parse().unwrap()).await;
        let mut link = ephemeral_link().await.unwrap();
        assert_eq!(
            link.query(&[server], Duration::from_millis(300)).await,
            None
        );
        h.abort();
        // nobody listens
        let dead: SocketAddr = "127.0.0.1:9".parse().unwrap();
        assert_eq!(link.query(&[dead], Duration::from_millis(200)).await, None);
    }

    #[tokio::test]
    async fn engine_end_routes_by_source() {
        let (mut link, mut end) = stun_link();
        let server: SocketAddr = "198.51.100.1:3478".parse().unwrap();
        let seen: SocketAddr = "203.0.113.5:5000".parse().unwrap();
        let q = tokio::spawn(async move { link.query(&[server], Duration::from_secs(2)).await });
        let (dest, req) = end.outgoing.recv().await.unwrap();
        assert_eq!(dest, server);
        assert!(end.expects(server));
        let mut tx = [0u8; 12];
        tx.copy_from_slice(&req[8..20]);
        let reply = success(&tx, seen, true);
        // from another source: not ours; garbage: not ours
        assert!(!end.offer("198.51.100.2:3478".parse().unwrap(), &reply));
        assert!(!end.offer(server, b"hello"));
        assert!(end.offer(server, &reply));
        assert_eq!(q.await.unwrap(), Some(Seen { server, addr: seen }));
        assert!(!end.expects(server), "nothing awaited after the query");
    }
}
