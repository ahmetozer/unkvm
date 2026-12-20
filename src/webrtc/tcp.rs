// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Ahmet OZER

//! ICE-TCP: one passive listener, RFC 4571 framing.
//!
//! str0m does no TCP itself. It takes and gives single packets (STUN, DTLS,
//! RTP, RTCP) tagged `Protocol::Tcp` and leaves the stream to us. On the wire
//! every packet is preceded by its length as a 16-bit big-endian number
//! (RFC 4571, required for ICE-TCP by RFC 6544), which is what libwebrtc's
//! ICE-TCP socket (`AsyncTCPSocket`) sends and expects.

use mio::net::TcpStream;
use std::io::{ErrorKind, Read, Write};
use std::net::{IpAddr, SocketAddr};
use std::time::Instant;

/// Most bytes queued for one connection before packets are dropped. TCP
/// backlog is delay: at 4 Mbit/s this is half a second.
pub(super) const TX_MAX: usize = 256 * 1024;
/// Most TCP connections at once (bound to a session or not yet).
pub(super) const MAX_CONNS: usize = 32;

/// IPv4-mapped IPv6 (from a dual-stack listener) to plain IPv4, so addresses
/// compare equal to the IPv4 candidates.
pub(super) fn canonical(a: SocketAddr) -> SocketAddr {
    match a.ip() {
        IpAddr::V6(v6) => match v6.to_ipv4_mapped() {
            Some(v4) => SocketAddr::new(IpAddr::V4(v4), a.port()),
            None => a,
        },
        IpAddr::V4(_) => a,
    }
}

/// Split complete RFC 4571 frames off the front of `buf`.
pub(super) fn take_frames(buf: &mut Vec<u8>) -> Vec<Vec<u8>> {
    let mut out = Vec::new();
    let mut at = 0;
    while buf.len() - at >= 2 {
        let n = usize::from(u16::from_be_bytes([buf[at], buf[at + 1]]));
        if buf.len() - at - 2 < n {
            break;
        }
        out.push(buf[at + 2..at + 2 + n].to_vec());
        at += 2 + n;
    }
    buf.drain(..at);
    out
}

pub(super) struct Conn {
    pub stream: TcpStream,
    pub local: SocketAddr,
    pub peer: SocketAddr,
    pub created: Instant,
    /// The session this connection carries, once a packet was accepted by one.
    pub session: Option<String>,
    pub dead: bool,
    rx: Vec<u8>,
    tx: Vec<u8>,
    sent: usize,
}

impl Conn {
    pub fn new(stream: TcpStream, local: SocketAddr, peer: SocketAddr) -> Self {
        Self {
            stream,
            local,
            peer,
            created: Instant::now(),
            session: None,
            dead: false,
            rx: Vec::new(),
            tx: Vec::new(),
            sent: 0,
        }
    }

    /// Read what is available; returns the complete packets.
    pub fn read(&mut self) -> Vec<Vec<u8>> {
        let mut buf = [0u8; 4096];
        loop {
            match self.stream.read(&mut buf) {
                Ok(0) => {
                    self.dead = true;
                    break;
                }
                Ok(n) => self.rx.extend_from_slice(&buf[..n]),
                Err(e) if e.kind() == ErrorKind::WouldBlock => break,
                Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                Err(_) => {
                    self.dead = true;
                    break;
                }
            }
        }
        take_frames(&mut self.rx)
    }

    /// Queue one packet. False if it was dropped (queue full or too big).
    pub fn queue(&mut self, data: &[u8]) -> bool {
        let Ok(n) = u16::try_from(data.len()) else {
            return false;
        };
        if self.tx.len() - self.sent + 2 + data.len() > TX_MAX {
            return false;
        }
        if self.sent > 0 && self.sent * 2 > self.tx.len() {
            self.tx.drain(..self.sent);
            self.sent = 0;
        }
        self.tx.extend_from_slice(&n.to_be_bytes());
        self.tx.extend_from_slice(data);
        true
    }

    /// Write as much of the queue as the socket takes.
    pub fn flush(&mut self) {
        while self.sent < self.tx.len() {
            match self.stream.write(&self.tx[self.sent..]) {
                Ok(0) => {
                    self.dead = true;
                    return;
                }
                Ok(n) => self.sent += n,
                Err(e) if e.kind() == ErrorKind::WouldBlock => return,
                Err(e) if e.kind() == ErrorKind::Interrupted => {}
                Err(e) if e.kind() == ErrorKind::NotConnected => return,
                Err(_) => {
                    self.dead = true;
                    return;
                }
            }
        }
        self.tx.clear();
        self.sent = 0;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frames_split_across_reads() {
        let mut b = vec![0, 3, b'a', b'b'];
        assert!(take_frames(&mut b).is_empty());
        b.extend_from_slice(&[b'c', 0, 1, b'x', 0]);
        assert_eq!(take_frames(&mut b), vec![b"abc".to_vec(), b"x".to_vec()]);
        assert_eq!(b, vec![0]);
        b.push(0);
        assert_eq!(take_frames(&mut b), vec![Vec::<u8>::new()]);
        assert!(b.is_empty());
    }

    #[test]
    fn mapped_addresses_become_v4() {
        let a: SocketAddr = "[::ffff:192.168.1.2]:9".parse().unwrap();
        assert_eq!(canonical(a), "192.168.1.2:9".parse().unwrap());
        let b: SocketAddr = "[2001:db8::1]:9".parse().unwrap();
        assert_eq!(canonical(b), b);
    }
}
