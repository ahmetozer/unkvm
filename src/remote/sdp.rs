// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Ahmet OZER

//! The two SDP texts of a dial-in. Neither is ever sent: the browser builds
//! the server's answer from its endpoint record, the server rebuilds the
//! browser's offer from the ICE username of the first STUN request.

use super::identity::fingerprint_text;
use std::net::SocketAddr;

/// `a=max-message-size` on both sides; every channel message is at most this.
pub const MAX_MESSAGE_SIZE: usize = 65536;
/// Our ICE password is not needed by anybody (the server is ICE-lite and
/// never sends a check); the rebuilt offer carries this fixed one.
pub const UNUSED_BROWSER_PWD: &str = "unkvmBrowserPwdUnused0000";

/// The value after the first line starting with `key` (e.g. `"a=ice-ufrag:"`), trimmed.
pub fn sdp_value<'a>(sdp: &'a str, key: &str) -> Option<&'a str> {
    sdp.lines()
        .find_map(|l| l.trim_end().strip_prefix(key))
        .map(str::trim)
}

fn lines(l: &[String]) -> String {
    let mut s = l.join("\r\n");
    s.push_str("\r\n");
    s
}

/// The browser's offer as the server rebuilds it: only the parts the server
/// needs (its ICE ufrag, its certificate fingerprint, DTLS client role).
pub fn browser_offer(browser_ufrag: &str, browser_fp: &[u8; 32]) -> String {
    lines(&[
        "v=0".into(),
        "o=- 0 0 IN IP4 0.0.0.0".into(),
        "s=-".into(),
        "t=0 0".into(),
        "a=group:BUNDLE 0".into(),
        "m=application 9 UDP/DTLS/SCTP webrtc-datachannel".into(),
        "c=IN IP4 0.0.0.0".into(),
        "a=mid:0".into(),
        format!("a=ice-ufrag:{browser_ufrag}"),
        format!("a=ice-pwd:{UNUSED_BROWSER_PWD}"),
        format!("a=fingerprint:sha-256 {}", fingerprint_text(browser_fp)),
        "a=setup:active".into(),
        "a=sctp-port:5000".into(),
        format!("a=max-message-size:{MAX_MESSAGE_SIZE}"),
    ])
}

/// A candidate the browser (or a helper's dialer) puts in the server's answer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Cand {
    Udp(SocketAddr),
    /// ICE-TCP, passive on the server.
    #[cfg_attr(not(test), allow(dead_code))] // the browser's side; tests and docs/remote.md
    Tcp(SocketAddr),
}

/// The server's answer as the browser (or a helper's dialer) builds it (docs/remote.md). `mid`
/// is the mid of the dialer's application section.
pub fn server_answer(mid: &str, ufrag: &str, server_fp: &[u8; 32], cands: &[Cand]) -> String {
    let mut l: Vec<String> = vec![
        "v=0".into(),
        "o=- 0 0 IN IP4 0.0.0.0".into(),
        "s=-".into(),
        "t=0 0".into(),
        format!("a=group:BUNDLE {mid}"),
        "a=ice-lite".into(),
        "m=application 9 UDP/DTLS/SCTP webrtc-datachannel".into(),
        "c=IN IP4 0.0.0.0".into(),
        format!("a=mid:{mid}"),
        format!("a=ice-ufrag:{ufrag}"),
        format!("a=ice-pwd:{ufrag}"),
        format!("a=fingerprint:sha-256 {}", fingerprint_text(server_fp)),
        "a=setup:passive".into(),
        "a=sctp-port:5000".into(),
        format!("a=max-message-size:{MAX_MESSAGE_SIZE}"),
    ];
    for (i, c) in cands.iter().enumerate() {
        let n = i + 1;
        // Earlier candidates get a higher priority (RFC 8445 5.1.2, host type 126).
        let local_pref = 65535 - i as u32;
        match c {
            Cand::Udp(a) => l.push(format!(
                "a=candidate:{n} 1 udp {} {} {} typ host",
                (126 << 24) | (local_pref << 8) | 255,
                a.ip(),
                a.port()
            )),
            Cand::Tcp(a) => l.push(format!(
                "a=candidate:{n} 1 tcp {} {} {} typ host tcptype passive",
                (90 << 24) | (local_pref << 8) | 255,
                a.ip(),
                a.port()
            )),
        }
    }
    l.push("a=end-of-candidates".into());
    lines(&l)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn str0m_parses_both() {
        let fp = [0xab; 32];
        let o = browser_offer("abcd", &fp);
        assert!(str0m::change::SdpOffer::from_sdp_string(&o).is_ok());
        let a = server_answer(
            "0",
            &"u".repeat(79),
            &fp,
            &[
                Cand::Udp("203.0.113.1:8090".parse().unwrap()),
                Cand::Tcp("203.0.113.1:8090".parse().unwrap()),
            ],
        );
        assert!(a.contains("a=ice-lite\r\n"));
        assert!(a.contains("typ host tcptype passive"));
        assert!(str0m::change::SdpAnswer::from_sdp_string(&a).is_ok());
    }
}
