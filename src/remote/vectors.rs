// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Ahmet OZER

//! The shared test vectors in `vectors.json`: the browser's code
//! (`web/src/lib/remote/wire.test.ts`, `frame.test.ts`, `mjpegchunk.test.ts`)
//! checks the same file, so the page and the server build the same ufrag, tag,
//! answer and frames, and cut and reassemble MJPEG chunks alike.
//! `UNKVM_PRINT_VECTORS=1 cargo test remote::vectors -- --nocapture` prints
//! what the server computes (to fill in a new vector).

use super::{chunk, dial, frame, identity, sdp};
use serde_json::Value;

const JSON: &str = include_str!("vectors.json");

fn gate_key(v: &Value) -> Vec<u8> {
    identity::b64_decode(v["gate_key"].as_str().unwrap().trim_end_matches('=')).unwrap()
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

fn server_ufrag(d: &Value) -> String {
    let fp = identity::parse_fingerprint(d["browser_fingerprint"].as_str().unwrap()).unwrap();
    let t = d["t"].as_u64().unwrap() as u32;
    dial::build(&gate_key(d), &fp, t, d["browser_ufrag"].as_str().unwrap())
}

#[test]
fn dial_vectors_match_the_server() {
    let v: Value = serde_json::from_str(JSON).unwrap();
    let print = std::env::var_os("UNKVM_PRINT_VECTORS").is_some();
    for d in v["dials"].as_array().unwrap() {
        let key = gate_key(d);
        assert_eq!(key.len(), 32);
        let fp = identity::parse_fingerprint(d["browser_fingerprint"].as_str().unwrap()).unwrap();
        let t = d["t"].as_u64().unwrap() as u32;
        let bu = d["browser_ufrag"].as_str().unwrap();
        let tag = dial::tag(&key, &fp, t, bu);
        let u = server_ufrag(d);
        if print {
            println!("tag_hex {}\nserver_ufrag {u}", hex(&tag));
            continue;
        }
        assert_eq!(d["tag_hex"].as_str().unwrap(), hex(&tag));
        assert_eq!(d["server_ufrag"].as_str().unwrap(), u);
        let p = dial::parse(&u).unwrap();
        assert_eq!((p.fingerprint, p.t, p.tag), (fp, t, tag));
    }
}

#[test]
fn answer_vector_matches_the_server() {
    let v: Value = serde_json::from_str(JSON).unwrap();
    let a = &v["answer"];
    let d = &v["dials"][a["server_ufrag_index"].as_u64().unwrap() as usize];
    let fp = identity::parse_fingerprint(a["dtls_fingerprint"].as_str().unwrap()).unwrap();
    let cands: Vec<sdp::Cand> = a["candidates"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| {
            let ip: std::net::IpAddr = c["ip"].as_str().unwrap().parse().unwrap();
            let addr = std::net::SocketAddr::new(ip, c["port"].as_u64().unwrap() as u16);
            match c["protocol"].as_str().unwrap() {
                "udp" => sdp::Cand::Udp(addr),
                _ => sdp::Cand::Tcp(addr),
            }
        })
        .collect();
    let got = sdp::server_answer(a["mid"].as_str().unwrap(), &server_ufrag(d), &fp, &cands);
    if std::env::var_os("UNKVM_PRINT_VECTORS").is_some() {
        println!("sdp {}", serde_json::to_string(&got).unwrap());
        return;
    }
    assert_eq!(a["sdp"].as_str().unwrap(), got);
    assert!(str0m::change::SdpAnswer::from_sdp_string(&got).is_ok());
}

#[test]
fn frame_vectors_match_the_server() {
    let v: Value = serde_json::from_str(JSON).unwrap();
    for f in v["frames"].as_array().unwrap() {
        let payload: Vec<u8> = (0..f["payload_hex"].as_str().unwrap().len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&f["payload_hex"].as_str().unwrap()[i..i + 2], 16).unwrap())
            .collect();
        let b = frame::encode(
            f["type"].as_u64().unwrap() as u8,
            f["flags"].as_u64().unwrap() as u8,
            f["id"].as_u64().unwrap() as u32,
            &payload,
        );
        assert_eq!(f["hex"].as_str().unwrap(), hex(&b));
        let d = frame::decode(&b).unwrap();
        assert_eq!(d.payload, &payload[..]);
    }
}

fn unhex(s: &str) -> Vec<u8> {
    (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap())
        .collect()
}

#[test]
fn mjpeg_chunk_vectors_match_the_server() {
    let v: Value = serde_json::from_str(JSON).unwrap();
    for c in v["mjpeg_chunks"].as_array().unwrap() {
        let msg = unhex(c["message_hex"].as_str().unwrap());
        let mm = c["max_message"].as_u64().unwrap() as usize;
        let seq = c["seq"].as_u64().unwrap() as u32;
        let want: Vec<&str> = c["chunks_hex"]
            .as_array()
            .unwrap()
            .iter()
            .map(|x| x.as_str().unwrap())
            .collect();
        let got: Vec<String> = chunk::split(seq, &msg, mm).iter().map(|b| hex(b)).collect();
        assert_eq!(got, want, "{}", c["comment"]);
        // The engine's way (header and JPEG apart) gives the same bytes.
        for (i, w) in want.iter().enumerate() {
            let mut b = Vec::new();
            let cut = msg.len().min(5);
            chunk::fill(&mut b, seq, i, &msg[..cut], &msg[cut..], mm);
            assert_eq!(&hex(&b), w);
        }
    }
}

#[test]
fn mjpeg_reassembly_vectors_match_the_server() {
    let v: Value = serde_json::from_str(JSON).unwrap();
    for s in v["mjpeg_reassembly"].as_array().unwrap() {
        let mut r = chunk::Reassembler::default();
        let mut got = Vec::new();
        for c in s["chunks_hex"].as_array().unwrap() {
            got.extend(r.push(&unhex(c.as_str().unwrap())));
        }
        let want: Vec<chunk::Out> = s["out"]
            .as_array()
            .unwrap()
            .iter()
            .map(|o| match o.get("complete") {
                Some(seq) => chunk::Out::Complete {
                    seq: seq.as_u64().unwrap() as u32,
                    data: unhex(o["data_hex"].as_str().unwrap()),
                },
                None => chunk::Out::Discarded(o["discarded"].as_u64().unwrap() as u32),
            })
            .collect();
        assert_eq!(got, want, "{}", s["name"]);
    }
}
