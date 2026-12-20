// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Ahmet OZER

use super::super::proto::{crc16, REQUEST_PING, REQUEST_REPEAT};
use super::super::transport::Phy;
use super::super::{McuHid, McuParams};
use super::*;
use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

#[derive(Debug, Clone, PartialEq)]
enum Ev {
    Cs(bool),
    Xfer(usize),
}

/// In-memory stand-in for the Pico: answers zeros until a full 8-byte request starting with
/// 0x33 has been clocked in, then clocks out `lead` zeros followed by the response.
struct FakePico {
    /// Bytes still to be clocked out to the host (stale data or a pending response).
    out: VecDeque<u8>,
    inbuf: Vec<u8>,
    requests: Vec<[u8; 8]>,
    log: Vec<Ev>,
    /// Zeros before the response.
    lead: usize,
    /// Responses for successive requests; the last one repeats.
    responses: Vec<Vec<u8>>,
    /// Never answer.
    silent: bool,
    /// Never stop returning garbage.
    noisy: bool,
}

type Shared = Arc<Mutex<FakePico>>;

fn with_crc(mut v: Vec<u8>) -> Vec<u8> {
    let c = crc16(&v).to_be_bytes();
    v.extend(c);
    v
}
fn pong() -> Vec<u8> {
    with_crc(vec![
        0x34,
        0x80 | 0b101,
        0x80 | 1 | 8,
        0x80 | 1 | 0x40,
        0,
        0,
    ])
}

fn pico(responses: Vec<Vec<u8>>) -> Shared {
    Arc::new(Mutex::new(FakePico {
        out: VecDeque::new(),
        inbuf: Vec::new(),
        requests: Vec::new(),
        log: Vec::new(),
        lead: 0,
        responses,
        silent: false,
        noisy: false,
    }))
}

struct FakeBus(Shared);
impl SpiBus for FakeBus {
    fn xfer(&mut self, tx: &[u8]) -> io::Result<Vec<u8>> {
        let mut p = self.0.lock().unwrap();
        p.log.push(Ev::Xfer(tx.len()));
        let mut rx = Vec::new();
        for &b in tx {
            rx.push(if p.noisy {
                0xAA
            } else {
                p.out.pop_front().unwrap_or(0)
            });
            if b != 0 || !p.inbuf.is_empty() {
                p.inbuf.push(b);
            }
            if p.inbuf.len() == 8 {
                let req: [u8; 8] = p.inbuf[..].try_into().unwrap();
                p.inbuf.clear();
                assert_eq!(req[0], 0x33, "a request must start with 0x33");
                p.requests.push(req);
                if !p.silent {
                    let n = p.requests.len().min(p.responses.len());
                    let resp = p.responses[n - 1].clone();
                    let lead = p.lead;
                    p.out.extend(std::iter::repeat_n(0, lead));
                    p.out.extend(resp);
                }
            }
        }
        Ok(rx)
    }
}

struct FakeCs(Shared);
impl ChipSelect for FakeCs {
    fn set(&mut self, asserted: bool) -> io::Result<()> {
        self.0.lock().unwrap().log.push(Ev::Cs(asserted));
        Ok(())
    }
}

fn transport(p: &Shared, per_byte: bool, timeout_ms: u64) -> SpiTransport {
    SpiTransport::new(
        Box::new(FakeBus(p.clone())),
        Some(Box::new(FakeCs(p.clone()))),
        per_byte,
        Duration::from_millis(timeout_ms),
    )
}

#[test]
fn normal_exchange() {
    let p = pico(vec![pong()]);
    let mut t = transport(&p, false, 500);
    assert_eq!(t.send(&REQUEST_PING).unwrap(), pong());
    assert_eq!(p.lock().unwrap().requests, vec![REQUEST_PING]);
}

#[test]
fn stale_bytes_are_drained_before_the_request() {
    let p = pico(vec![pong()]);
    // 25 stale bytes: needs three 10-byte drain reads before one comes back all zeros.
    p.lock().unwrap().out.extend([0x55u8; 25]);
    let mut t = transport(&p, false, 500);
    assert_eq!(t.send(&REQUEST_PING).unwrap(), pong());
    let g = p.lock().unwrap();
    assert_eq!(g.requests, vec![REQUEST_PING]);
    // The stale bytes never reach the response, and the request went out after >= 3 drains.
    let first_req = g.log.iter().position(|e| *e == Ev::Xfer(8)).unwrap();
    let drains = g.log[..first_req]
        .iter()
        .filter(|e| **e == Ev::Xfer(10))
        .count();
    assert!(drains >= 4, "drains = {drains}");
}

#[test]
fn response_after_leading_zeros() {
    let p = pico(vec![pong()]);
    p.lock().unwrap().lead = 23;
    let mut t = transport(&p, false, 500);
    assert_eq!(t.send(&REQUEST_PING).unwrap(), pong());
}

#[test]
fn timeout_when_device_never_answers() {
    let p = pico(vec![]);
    p.lock().unwrap().silent = true;
    let mut t = transport(&p, false, 50);
    let started = Instant::now();
    assert!(t.send(&REQUEST_PING).unwrap().is_empty());
    assert!(started.elapsed() < Duration::from_secs(2));
    assert_eq!(p.lock().unwrap().requests, vec![REQUEST_PING]);
}

#[test]
fn timeout_when_garbage_never_stops() {
    let p = pico(vec![pong()]);
    p.lock().unwrap().noisy = true;
    let mut t = transport(&p, false, 50);
    assert!(t.send(&REQUEST_PING).unwrap().is_empty());
    // No request was clocked out at all.
    assert!(p.lock().unwrap().requests.is_empty());
}

#[test]
fn bad_crc_then_repeat_succeeds() {
    let mut bad = pong();
    bad[3] ^= 0xFF;
    let p = pico(vec![bad.clone(), pong()]);
    let mut t = transport(&p, false, 500);
    let first = t.send(&REQUEST_PING).unwrap();
    assert_eq!(first, bad);
    assert!(!super::super::proto::check_response(&first));
    let second = t.send(&REQUEST_REPEAT).unwrap();
    assert!(super::super::proto::check_response(&second));
    assert_eq!(second, pong());
    assert_eq!(
        p.lock().unwrap().requests,
        vec![REQUEST_PING, REQUEST_REPEAT]
    );
}

fn cs_pattern(per_byte: bool) -> Vec<Ev> {
    let p = pico(vec![pong()]);
    let mut t = transport(&p, per_byte, 500);
    t.send(&REQUEST_PING).unwrap();
    let g = p.lock().unwrap();
    g.log.clone()
}

#[test]
fn chip_select_once_per_transfer() {
    let log = cs_pattern(false);
    // Every transfer is wrapped: CS asserted, xfer, CS released.
    assert!(log
        .chunks(3)
        .all(|c| matches!(c, [Ev::Cs(true), Ev::Xfer(_), Ev::Cs(false)])));
    // drain (10), request (8), poll (9)
    let xfers: Vec<_> = log
        .iter()
        .filter_map(|e| if let Ev::Xfer(n) = e { Some(*n) } else { None })
        .collect();
    assert_eq!(xfers, vec![10, 8, 9]);
}

#[test]
fn chip_select_per_byte() {
    let log = cs_pattern(true);
    assert!(log
        .chunks(3)
        .all(|c| matches!(c, [Ev::Cs(true), Ev::Xfer(1), Ev::Cs(false)])));
    // 10 drain bytes + 8 request bytes + poll bytes until the response is complete.
    let cs_on = log.iter().filter(|e| **e == Ev::Cs(true)).count();
    let cs_off = log.iter().filter(|e| **e == Ev::Cs(false)).count();
    assert_eq!(cs_on, cs_off);
    assert!(cs_on >= 10 + 8 + 9);
}

#[test]
fn chip_select_released_after_bus_error() {
    struct Broken;
    impl SpiBus for Broken {
        fn xfer(&mut self, _: &[u8]) -> io::Result<Vec<u8>> {
            Err(io::Error::other("boom"))
        }
    }
    let p = pico(vec![]);
    let mut t = SpiTransport::new(
        Box::new(Broken),
        Some(Box::new(FakeCs(p.clone()))),
        false,
        Duration::from_millis(50),
    );
    assert!(t.send(&REQUEST_PING).is_err());
    assert_eq!(p.lock().unwrap().log, vec![Ev::Cs(true), Ev::Cs(false)]);
}

struct FakePhy(Shared);
impl Phy for FakePhy {
    fn has_device(&self) -> bool {
        true
    }
    fn connect(&self) -> io::Result<Box<dyn Transport>> {
        Ok(Box::new(transport(&self.0, true, 500)))
    }
    fn describe(&self) -> String {
        "FakeSpi".into()
    }
}

#[test]
fn engine_reads_leds_over_fake_spi() {
    let p = pico(vec![pong()]);
    p.lock().unwrap().lead = 3;
    let hid = McuHid::with_phy(FakePhy(p.clone()), McuParams::default(), None);
    let rx = super::super::HidBackend::state(&hid);
    let end = Instant::now() + Duration::from_secs(5);
    loop {
        let s = rx.borrow().clone();
        if s.online && s.leds.caps && s.leds.num {
            break;
        }
        assert!(Instant::now() < end, "never online: {s:?}");
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(p.lock().unwrap().requests.contains(&REQUEST_PING));
}

#[test]
fn doctor_mentions_overlay_when_missing() {
    let cfg = SpiConfig {
        bus: 77,
        chip: 3,
        ..SpiConfig::default()
    };
    let out = doctor(&cfg).join("\n");
    assert!(out.contains("/dev/spidev77.3"));
    assert!(out.contains("dtoverlay=spi0-1cs"));
}

#[test]
fn config_defaults_match_kvmd() {
    let c = SpiConfig::default();
    assert_eq!(
        (c.max_freq, c.block_usec, c.read_timeout),
        (100_000, 1, 0.5)
    );
    assert!(!c.hw_cs && !c.sw_cs_per_byte && c.sw_cs_pin < 0);
}

#[test]
fn no_request_while_unpowered() {
    use std::sync::atomic::{AtomicBool, Ordering};
    let p = pico(vec![pong()]);
    let powered = Arc::new(AtomicBool::new(false));
    let flag = powered.clone();
    let hid = McuHid::with_phy_power(
        FakePhy(p.clone()),
        McuParams::default(),
        None,
        Some(Box::new(move || flag.load(Ordering::Relaxed))),
    );
    std::thread::sleep(Duration::from_millis(400));
    assert!(
        p.lock().unwrap().requests.is_empty(),
        "sent while unpowered"
    );
    assert!(!super::super::HidBackend::state(&hid).borrow().online);
    powered.store(true, Ordering::Relaxed);
    let end = Instant::now() + Duration::from_secs(5);
    while !super::super::HidBackend::state(&hid).borrow().online {
        assert!(Instant::now() < end, "never came online after power-up");
        std::thread::sleep(Duration::from_millis(5));
    }
}
