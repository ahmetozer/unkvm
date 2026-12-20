// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Ahmet OZER

//! The seam between NAT discovery (`src/nat/`, another module) and its
//! users: the current public addresses of the WebRTC UDP socket (and any
//! TCP mapping), as seen from outside.
//!
//! The NAT module calls [`PublicAddrs::set`] with its source name whenever
//! what it knows changes (a STUN-observed `ip:port` of the WebRTC socket, a
//! UPnP/NAT-PMP/PCP mapping); an empty list withdraws that source. Readers:
//! `GET /api/remote/endpoint` (the browser puts these into the answer it
//! builds) and every WebRTC offer (extra host candidates for remote viewers).

use serde::Serialize;
use std::net::SocketAddr;
use std::sync::Arc;
use tokio::sync::watch;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Proto {
    Udp,
    Tcp,
}

/// One address the device is reachable at from outside.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PublicAddr {
    pub addr: SocketAddr,
    pub protocol: Proto,
    /// Who found it: "stun", "upnp", "nat-pmp", "pcp", "config", ...
    pub source: String,
}

/// Shared, cheap to clone. Entries are grouped by source.
#[derive(Clone)]
pub struct PublicAddrs(Arc<watch::Sender<Vec<PublicAddr>>>);

impl Default for PublicAddrs {
    fn default() -> Self {
        Self(Arc::new(watch::channel(Vec::new()).0))
    }
}

impl PublicAddrs {
    /// Replace every entry of `source` with `addrs` (empty: withdraw them).
    pub fn set(&self, source: &str, addrs: Vec<(SocketAddr, Proto)>) {
        self.0.send_if_modified(|v| {
            let before = v.clone();
            v.retain(|a| a.source != source);
            for (addr, protocol) in addrs {
                let e = PublicAddr {
                    addr,
                    protocol,
                    source: source.to_owned(),
                };
                if !v.contains(&e) {
                    v.push(e);
                }
            }
            *v != before
        });
    }

    /// Everything known now.
    pub fn get(&self) -> Vec<PublicAddr> {
        self.0.borrow().clone()
    }

    /// UDP addresses, without duplicates.
    pub fn udp(&self) -> Vec<SocketAddr> {
        let mut out: Vec<SocketAddr> = Vec::new();
        for a in self.0.borrow().iter() {
            if a.protocol == Proto::Udp && !out.contains(&a.addr) {
                out.push(a.addr);
            }
        }
        out
    }

    /// Changes, for a module that wants to react.
    #[allow(dead_code)] // for src/nat/ and future users
    pub fn subscribe(&self) -> watch::Receiver<Vec<PublicAddr>> {
        self.0.subscribe()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn set_replaces_per_source() {
        let p = PublicAddrs::default();
        let a: SocketAddr = "203.0.113.1:40000".parse().unwrap();
        let b: SocketAddr = "203.0.113.1:8090".parse().unwrap();
        p.set("stun", vec![(a, Proto::Udp)]);
        p.set("upnp", vec![(b, Proto::Udp), (b, Proto::Tcp)]);
        assert_eq!(p.get().len(), 3);
        assert_eq!(p.udp(), vec![a, b]);
        p.set("stun", vec![]);
        assert_eq!(p.udp(), vec![b]);
        let mut rx = p.subscribe();
        rx.borrow_and_update();
        p.set("upnp", vec![(b, Proto::Udp), (b, Proto::Tcp)]);
        assert!(!rx.has_changed().unwrap(), "no change, no notification");
    }
}
