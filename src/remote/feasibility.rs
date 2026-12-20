// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Ahmet OZER

//! Does str0m do what the dial-in needs? Two `Rtc`s in memory, no sockets:
//! a full-ICE "browser" that applies a synthesized answer with a 79-character
//! ufrag, and an ICE-lite server built from the first STUN request only.

use super::sdp::sdp_value;
use super::{dial, identity::Identity, sdp};
use std::net::SocketAddr;
use std::time::{Duration, Instant};
use str0m::change::{SdpAnswer, SdpOffer};
use str0m::channel::{ChannelConfig, ChannelId};
use str0m::ice::StunMessage;
use str0m::net::{Protocol, Receive};
use str0m::{Candidate, Event, IceCreds, Input, Output, Rtc, RtcConfig};

fn browser_fp(offer: &str) -> [u8; 32] {
    let v = sdp_value(offer, "a=fingerprint:sha-256").unwrap();
    super::identity::parse_fingerprint(v).unwrap()
}

struct Outcome {
    server_open: bool,
    browser_open: bool,
    got: Vec<Vec<u8>>,
    server_made: bool,
    server_error: Option<String>,
}

/// Run a dial. `tamper_fp`: the server is told a wrong browser fingerprint.
fn run(tamper_fp: bool) -> Outcome {
    str0m::crypto::from_feature_flags().install_process_default();
    let key = rcgen::KeyPair::generate().unwrap().serialize_der();
    let id = Identity::derive(&key).unwrap();
    let b_addr: SocketAddr = "10.0.0.2:40000".parse().unwrap();
    let s_addr: SocketAddr = "10.0.0.1:8090".parse().unwrap();
    let mut now = Instant::now();

    let mut b = RtcConfig::new().build(now);
    b.add_local_candidate(Candidate::host(b_addr, "udp").unwrap());
    let mut api = b.sdp_api();
    let b_api = api.add_channel_with_config(ChannelConfig {
        label: "api".into(),
        negotiated: Some(1),
        ..Default::default()
    });
    let (offer, pending) = api.apply().unwrap();
    let offer_s = offer.to_sdp_string();
    let b_ufrag = sdp_value(&offer_s, "a=ice-ufrag:").unwrap().to_owned();
    let mid = sdp_value(&offer_s, "a=mid:").unwrap().to_owned();
    let unix = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs() as u32;
    let fp = browser_fp(&offer_s);
    let ufrag = dial::build(&id.gate_key, &fp, unix, &b_ufrag);
    assert_eq!(ufrag.len(), dial::UFRAG_LEN);
    let answer = sdp::server_answer(&mid, &ufrag, &id.fingerprint, &[sdp::Cand::Udp(s_addr)]);
    b.sdp_api()
        .accept_answer(pending, SdpAnswer::from_sdp_string(&answer).unwrap())
        .unwrap();

    let mut gate = dial::Gate::new(&id.gate_key, Box::new(dial::SystemClock));
    let mut s: Option<(Rtc, ChannelId)> = None;
    let mut out = Outcome {
        server_open: false,
        browser_open: false,
        got: vec![],
        server_made: false,
        server_error: None,
    };
    let mut sent = false;
    let end = now + Duration::from_secs(10);
    while now < end {
        // Browser output.
        let mut to_server = vec![];
        loop {
            match b.poll_output().unwrap() {
                Output::Timeout(_) => break,
                Output::Transmit(t) => to_server.push((t.source, t.contents.to_vec())),
                Output::Event(Event::ChannelOpen(cid, _)) if cid == b_api => {
                    out.browser_open = true
                }
                Output::Event(_) => {}
            }
        }
        for (src, data) in to_server {
            if s.is_none() {
                let Ok(m) = StunMessage::parse(&data) else {
                    continue;
                };
                let Some(u) = m.username().filter(|_| m.is_binding_request()) else {
                    continue;
                };
                let d = gate.check(u, src.ip(), now).expect("gate passes");
                gate.commit(&d, now);
                let mut r = RtcConfig::new()
                    .set_ice_lite(true)
                    .set_local_ice_credentials(IceCreds {
                        ufrag: d.local_ufrag.clone(),
                        pass: d.local_ufrag.clone(),
                    })
                    .set_dtls_cert(id.dtls.clone())
                    .build(now);
                r.add_local_candidate(Candidate::host(s_addr, "udp").unwrap());
                let mut f = d.fingerprint;
                if tamper_fp {
                    f[0] ^= 0xff;
                }
                let cid = r.direct_api().create_data_channel(ChannelConfig {
                    label: "api".into(),
                    negotiated: Some(1),
                    ..Default::default()
                });
                let o = sdp::browser_offer(&d.browser_ufrag, &f);
                r.sdp_api()
                    .accept_offer(SdpOffer::from_sdp_string(&o).unwrap())
                    .unwrap();
                s = Some((r, cid));
                out.server_made = true;
            }
            let (r, _) = s.as_mut().unwrap();
            let input = Input::Receive(
                now,
                Receive {
                    proto: Protocol::Udp,
                    source: src,
                    destination: s_addr,
                    contents: data.as_slice().try_into().unwrap(),
                },
            );
            assert!(
                r.accepts(&input),
                "server Rtc accepts its own dial's packets"
            );
            if let Err(e) = r.handle_input(input) {
                out.server_error.get_or_insert(e.to_string());
            }
        }
        // Server output.
        if let Some((r, cid)) = s.as_mut() {
            let mut to_browser = vec![];
            loop {
                let o = match r.poll_output() {
                    Ok(o) => o,
                    Err(e) => {
                        out.server_error.get_or_insert(e.to_string());
                        break;
                    }
                };
                match o {
                    Output::Timeout(_) => break,
                    Output::Transmit(t) => to_browser.push(t.contents.to_vec()),
                    Output::Event(Event::ChannelOpen(c, _)) if c == *cid => out.server_open = true,
                    Output::Event(Event::ChannelData(d)) => out.got.push(d.data.to_vec()),
                    Output::Event(_) => {}
                }
            }
            for data in to_browser {
                b.handle_input(Input::Receive(
                    now,
                    Receive {
                        proto: Protocol::Udp,
                        source: s_addr,
                        destination: b_addr,
                        contents: data.as_slice().try_into().unwrap(),
                    },
                ))
                .unwrap();
            }
            let _ = r.handle_input(Input::Timeout(now));
        }
        if out.browser_open && !sent {
            sent = b.channel(b_api).unwrap().write(true, b"hello").unwrap();
        }
        if !out.got.is_empty() || out.server_error.is_some() {
            break;
        }
        now += Duration::from_millis(5);
        b.handle_input(Input::Timeout(now)).unwrap();
    }
    out
}

#[test]
fn str0m_accepts_long_ufrag_and_synthesized_sdp() {
    let o = run(false);
    assert!(o.server_made);
    assert!(o.browser_open && o.server_open, "negotiated channel opens");
    assert_eq!(o.got, vec![b"hello".to_vec()]);
}

#[test]
fn wrong_browser_fingerprint_fails_dtls() {
    let o = run(true);
    assert!(o.server_made, "the gate passed");
    assert!(!o.server_open && o.got.is_empty(), "DTLS must not complete");
    let e = o.server_error.expect("str0m reports the mismatch");
    assert!(e.contains("fingerprint"), "{e}");
}
