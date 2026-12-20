// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Ahmet OZER

//! NAT-PMP (RFC 6886) and PCP (RFC 6887) packets, and the UDP exchange with the gateway.

use super::net::Target;
use super::router::Proto;
use std::net::{Ipv4Addr, SocketAddr};
use std::time::Duration;
use tokio::net::UdpSocket;
use tokio::time::Instant;

/// Send `payload` to `dest` and wait for an answer `ok` accepts, retrying with a doubling wait
/// (RFC 6886 section 3.1). Only datagrams from `dest` itself are looked at.
pub async fn udp_ask(
    dest: SocketAddr,
    payload: &[u8],
    tries: u32,
    first: Duration,
    ok: impl Fn(&[u8]) -> bool,
) -> Option<Vec<u8>> {
    let sock = UdpSocket::bind("0.0.0.0:0").await.ok()?;
    let mut wait = first;
    let mut buf = [0u8; 1100];
    for _ in 0..tries {
        sock.send_to(payload, dest).await.ok()?;
        let deadline = Instant::now() + wait;
        while let Ok(Ok((n, from))) =
            tokio::time::timeout_at(deadline, sock.recv_from(&mut buf)).await
        {
            if from == dest && ok(&buf[..n]) {
                return Some(buf[..n].to_vec());
            }
        }
        wait *= 2;
    }
    None
}

/// Router uptime in seconds as of `at`: how a reboot is noticed (RFC 6886 section 3.3).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Epoch {
    pub secs: u32,
    pub at: Instant,
}

/// Did the router restart (and forget its mappings) between `prev` and a new epoch value seen at `now`?
/// The epoch must not go back, and must not grow much slower than our own clock (7/8, plus 2 s slack).
pub fn epoch_reset(prev: Epoch, new_secs: u32, now: Instant) -> bool {
    let local = now.saturating_duration_since(prev.at).as_secs();
    let router = i64::from(new_secs) - i64::from(prev.secs);
    router < 0 || (router as u64) + 2 < local * 7 / 8
}

// ---- NAT-PMP ----------------------------------------------------------------------------------

pub mod natpmp {
    use super::*;

    pub const RESULTS: [&str; 6] = [
        "success",
        "unsupported version",
        "not authorized or refused",
        "network failure",
        "out of resources",
        "unsupported opcode",
    ];

    pub fn result_text(code: u16) -> String {
        RESULTS
            .get(usize::from(code))
            .map_or_else(|| format!("result {code}"), |s| (*s).to_string())
    }

    pub fn external_request() -> [u8; 2] {
        [0, 0]
    }

    #[derive(Debug, PartialEq, Eq)]
    pub struct ExternalAnswer {
        pub result: u16,
        pub epoch: u32,
        pub ip: Ipv4Addr,
    }

    pub fn parse_external(b: &[u8]) -> Option<ExternalAnswer> {
        if b.len() < 12 || b[0] != 0 || b[1] != 128 {
            return None;
        }
        Some(ExternalAnswer {
            result: u16::from_be_bytes([b[2], b[3]]),
            epoch: u32::from_be_bytes([b[4], b[5], b[6], b[7]]),
            ip: Ipv4Addr::new(b[8], b[9], b[10], b[11]),
        })
    }

    fn opcode(p: Proto) -> u8 {
        match p {
            Proto::Udp => 1,
            Proto::Tcp => 2,
        }
    }

    /// Map (or, with `lease` 0, delete) `internal` as `suggested` external.
    pub fn map_request(p: Proto, internal: u16, suggested: u16, lease: u32) -> [u8; 12] {
        let mut b = [0u8; 12];
        b[1] = opcode(p);
        b[4..6].copy_from_slice(&internal.to_be_bytes());
        b[6..8].copy_from_slice(&suggested.to_be_bytes());
        b[8..12].copy_from_slice(&lease.to_be_bytes());
        b
    }

    #[derive(Debug, PartialEq, Eq)]
    pub struct MapAnswer {
        pub result: u16,
        pub epoch: u32,
        pub internal: u16,
        pub external: u16,
        pub lease: u32,
    }

    pub fn parse_map(b: &[u8], p: Proto, internal: u16) -> Option<MapAnswer> {
        if b.len() < 16 || b[0] != 0 || b[1] != 128 + opcode(p) {
            return None;
        }
        let a = MapAnswer {
            result: u16::from_be_bytes([b[2], b[3]]),
            epoch: u32::from_be_bytes([b[4], b[5], b[6], b[7]]),
            internal: u16::from_be_bytes([b[8], b[9]]),
            external: u16::from_be_bytes([b[10], b[11]]),
            lease: u32::from_be_bytes([b[12], b[13], b[14], b[15]]),
        };
        (a.internal == internal).then_some(a)
    }

    pub async fn external(t: &Target) -> Option<ExternalAnswer> {
        let r = udp_ask(
            t.pmp_addr(),
            &external_request(),
            t.waits.udp_tries,
            t.waits.udp_first,
            |b| parse_external(b).is_some(),
        )
        .await?;
        parse_external(&r)
    }

    pub async fn map(
        t: &Target,
        p: Proto,
        internal: u16,
        suggested: u16,
        lease: u32,
    ) -> Option<MapAnswer> {
        let req = map_request(p, internal, suggested, lease);
        let r = udp_ask(
            t.pmp_addr(),
            &req,
            t.waits.udp_tries,
            t.waits.udp_first,
            |b| parse_map(b, p, internal).is_some(),
        )
        .await?;
        parse_map(&r, p, internal)
    }
}

// ---- PCP --------------------------------------------------------------------------------------

pub mod pcp {
    use super::*;

    pub const RESULTS: [&str; 14] = [
        "success",
        "unsupported version",
        "not authorized",
        "malformed request",
        "unsupported opcode",
        "unsupported option",
        "malformed option",
        "network failure",
        "no resources",
        "unsupported protocol",
        "user exceeded quota",
        "cannot provide external port",
        "address mismatch",
        "excessive remote peers",
    ];
    pub const CANNOT_PROVIDE_EXTERNAL: u8 = 11;

    pub fn result_text(code: u8) -> String {
        RESULTS
            .get(usize::from(code))
            .map_or_else(|| format!("result {code}"), |s| (*s).to_string())
    }

    pub fn v4_mapped(ip: Ipv4Addr) -> [u8; 16] {
        let mut b = [0u8; 16];
        b[10] = 0xff;
        b[11] = 0xff;
        b[12..].copy_from_slice(&ip.octets());
        b
    }

    fn header(opcode: u8, lease: u32, client: Ipv4Addr) -> [u8; 24] {
        let mut b = [0u8; 24];
        b[0] = 2;
        b[1] = opcode;
        b[4..8].copy_from_slice(&lease.to_be_bytes());
        b[8..24].copy_from_slice(&v4_mapped(client));
        b
    }

    pub fn proto_number(p: Proto) -> u8 {
        match p {
            Proto::Udp => 17,
            Proto::Tcp => 6,
        }
    }

    pub fn map_request(
        client: Ipv4Addr,
        nonce: &[u8; 12],
        p: Proto,
        internal: u16,
        suggested: u16,
        lease: u32,
    ) -> [u8; 60] {
        let mut b = [0u8; 60];
        b[..24].copy_from_slice(&header(1, lease, client));
        b[24..36].copy_from_slice(nonce);
        b[36] = proto_number(p);
        b[40..42].copy_from_slice(&internal.to_be_bytes());
        b[42..44].copy_from_slice(&suggested.to_be_bytes());
        b[44..60].copy_from_slice(&v4_mapped(Ipv4Addr::UNSPECIFIED));
        b
    }

    pub fn announce_request(client: Ipv4Addr) -> [u8; 24] {
        header(0, 0, client)
    }

    #[derive(Debug, PartialEq, Eq)]
    pub struct MapAnswer {
        pub result: u8,
        pub lease: u32,
        pub epoch: u32,
        pub external_port: u16,
        pub external_ip: Option<Ipv4Addr>,
    }

    /// A MAP answer carrying our nonce: version 2, response bit, opcode MAP.
    pub fn parse_map(b: &[u8], nonce: &[u8; 12]) -> Option<MapAnswer> {
        if b.len() < 60 || b[0] != 2 || b[1] != 0x81 || b[24..36] != nonce[..] {
            return None;
        }
        let ip = &b[44..60];
        let external_ip = (ip[..10].iter().all(|x| *x == 0) && ip[10] == 0xff && ip[11] == 0xff)
            .then(|| Ipv4Addr::new(ip[12], ip[13], ip[14], ip[15]));
        Some(MapAnswer {
            result: b[3],
            lease: u32::from_be_bytes([b[4], b[5], b[6], b[7]]),
            epoch: u32::from_be_bytes([b[8], b[9], b[10], b[11]]),
            external_port: u16::from_be_bytes([b[42], b[43]]),
            external_ip,
        })
    }

    /// The answer to an ANNOUNCE: result and epoch.
    pub fn parse_announce(b: &[u8]) -> Option<(u8, u32)> {
        (b.len() >= 24 && b[0] == 2 && b[1] == 0x80)
            .then(|| (b[3], u32::from_be_bytes([b[8], b[9], b[10], b[11]])))
    }

    pub async fn map(
        t: &Target,
        nonce: &[u8; 12],
        p: Proto,
        internal: u16,
        suggested: u16,
        lease: u32,
    ) -> Option<MapAnswer> {
        let req = map_request(t.lan_ip, nonce, p, internal, suggested, lease);
        let r = udp_ask(
            t.pmp_addr(),
            &req,
            t.waits.udp_tries,
            t.waits.udp_first,
            |b| parse_map(b, nonce).is_some(),
        )
        .await?;
        parse_map(&r, nonce)
    }

    pub async fn announce(t: &Target) -> Option<(u8, u32)> {
        let r = udp_ask(
            t.pmp_addr(),
            &announce_request(t.lan_ip),
            t.waits.udp_tries,
            t.waits.udp_first,
            |b| parse_announce(b).is_some(),
        )
        .await?;
        parse_announce(&r)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn natpmp_packets() {
        assert_eq!(natpmp::external_request(), [0, 0]);
        let r = natpmp::map_request(Proto::Udp, 8090, 8090, 3600);
        assert_eq!(r, [0, 1, 0, 0, 0x1f, 0x9a, 0x1f, 0x9a, 0, 0, 0x0e, 0x10]);
        assert_eq!(natpmp::map_request(Proto::Tcp, 1, 2, 0)[1], 2);
        let ans = [
            0, 129, 0, 0, 0, 0, 1, 0, 0x1f, 0x9a, 0x1f, 0x9b, 0, 0, 0x0e, 0x10,
        ];
        assert_eq!(
            natpmp::parse_map(&ans, Proto::Udp, 8090),
            Some(natpmp::MapAnswer {
                result: 0,
                epoch: 256,
                internal: 8090,
                external: 8091,
                lease: 3600
            })
        );
        assert_eq!(
            natpmp::parse_map(&ans, Proto::Tcp, 8090),
            None,
            "wrong opcode"
        );
        assert_eq!(
            natpmp::parse_map(&ans, Proto::Udp, 1),
            None,
            "other internal port"
        );
        assert_eq!(natpmp::parse_map(&ans[..10], Proto::Udp, 8090), None);
        let ext = [0, 128, 0, 0, 0, 0, 0, 5, 203, 0, 113, 7];
        let e = natpmp::parse_external(&ext).unwrap();
        assert_eq!(
            (e.result, e.epoch, e.ip),
            (0, 5, Ipv4Addr::new(203, 0, 113, 7))
        );
        assert_eq!(natpmp::result_text(2), "not authorized or refused");
        assert_eq!(natpmp::result_text(77), "result 77");
    }

    #[test]
    fn pcp_packets() {
        let nonce = [9u8; 12];
        let r = pcp::map_request(
            Ipv4Addr::new(192, 168, 1, 20),
            &nonce,
            Proto::Udp,
            8090,
            8090,
            3600,
        );
        assert_eq!(r.len(), 60);
        assert_eq!((r[0], r[1]), (2, 1));
        assert_eq!(&r[4..8], &3600u32.to_be_bytes());
        assert_eq!(&r[18..24], &[0xff, 0xff, 192, 168, 1, 20]);
        assert_eq!(&r[24..36], &nonce);
        assert_eq!(r[36], 17);
        assert_eq!(&r[40..44], &[0x1f, 0x9a, 0x1f, 0x9a]);
        assert_eq!(
            pcp::map_request(Ipv4Addr::LOCALHOST, &nonce, Proto::Tcp, 1, 1, 0)[36],
            6
        );

        let mut ans = vec![0u8; 60];
        ans[0] = 2;
        ans[1] = 0x81;
        ans[4..8].copy_from_slice(&1800u32.to_be_bytes());
        ans[8..12].copy_from_slice(&42u32.to_be_bytes());
        ans[24..36].copy_from_slice(&nonce);
        ans[42..44].copy_from_slice(&9000u16.to_be_bytes());
        ans[44..60].copy_from_slice(&pcp::v4_mapped(Ipv4Addr::new(203, 0, 113, 7)));
        let a = pcp::parse_map(&ans, &nonce).unwrap();
        assert_eq!(
            (a.result, a.lease, a.epoch, a.external_port),
            (0, 1800, 42, 9000)
        );
        assert_eq!(a.external_ip, Some(Ipv4Addr::new(203, 0, 113, 7)));
        assert_eq!(pcp::parse_map(&ans, &[1; 12]), None, "other nonce");
        // a NAT-PMP-only router answers a PCP request with version 0
        let mut old = ans.clone();
        old[0] = 0;
        assert_eq!(pcp::parse_map(&old, &nonce), None);
        let mut an = vec![0u8; 24];
        an[0] = 2;
        an[1] = 0x80;
        an[8..12].copy_from_slice(&7u32.to_be_bytes());
        assert_eq!(pcp::parse_announce(&an), Some((0, 7)));
        assert_eq!(pcp::announce_request(Ipv4Addr::LOCALHOST)[1], 0);
    }

    #[tokio::test(start_paused = true)]
    async fn epoch_reset_rules() {
        let t0 = Instant::now();
        let prev = Epoch { secs: 1000, at: t0 };
        tokio::time::advance(Duration::from_secs(600)).await;
        let now = Instant::now();
        assert!(!epoch_reset(prev, 1600, now), "in step");
        assert!(!epoch_reset(prev, 1599, now), "a second of jitter");
        assert!(epoch_reset(prev, 30, now), "went back: rebooted");
        assert!(epoch_reset(prev, 1100, now), "grew far too slowly");
        assert!(!epoch_reset(prev, 1000 + 600 * 7 / 8 + 5, now));
    }

    #[tokio::test]
    async fn udp_ask_only_believes_the_gateway_and_retries() {
        let gw = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let dest = gw.local_addr().unwrap();
        let h = tokio::spawn(async move {
            let mut buf = [0u8; 64];
            let (_, from) = gw.recv_from(&mut buf).await.unwrap(); // first try: ignored
            let (_, from2) = gw.recv_from(&mut buf).await.unwrap(); // the retry
            assert_eq!(from, from2);
            // an impostor from another port is not believed
            let other = UdpSocket::bind("127.0.0.1:0").await.unwrap();
            other
                .send_to(&[0, 128, 0, 0, 0, 0, 0, 1, 6, 6, 6, 6], from)
                .await
                .unwrap();
            gw.send_to(&[0, 128, 0, 0, 0, 0, 0, 1, 1, 2, 3, 4], from)
                .await
                .unwrap();
        });
        let r = udp_ask(dest, &[0, 0], 4, Duration::from_millis(50), |b| {
            natpmp::parse_external(b).is_some()
        })
        .await
        .unwrap();
        assert_eq!(
            natpmp::parse_external(&r).unwrap().ip,
            Ipv4Addr::new(1, 2, 3, 4)
        );
        h.await.unwrap();
        // no answer at all
        let silent = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        assert!(udp_ask(
            silent.local_addr().unwrap(),
            &[0, 0],
            2,
            Duration::from_millis(20),
            |_| true
        )
        .await
        .is_none());
    }
}
