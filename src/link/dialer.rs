// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Ahmet OZER

//! The dialing side of a tunnel (docs/remote.md "Dialing", docs/link.md): a full-ICE str0m
//! `Rtc` that makes a local offer with negotiated data channels, builds the server's answer
//! itself from what it knows (the server's address and pinned certificate fingerprint) and
//! puts the tagged ICE username into it. The server rebuilds the offer from the first STUN
//! request (`webrtc::tunnel`).
//!
//! A helper uses it to dial its primary ([`dial::Kind::Helper`], the link secret); the remote
//! tests use it as their "browser" ([`dial::Kind::Browser`], the gate key).
//!
//! The connection runs on a thread of its own until the [`Dialer`] is dropped (then it sends a
//! DTLS close, like `pc.close()`), or until it fails or the server closes it
//! ([`DEvent::Closed`]).

use crate::remote::{dial, identity, sdp};
use crate::webrtc::tunnel::{errno_counts, errno_name, Traffic};
use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};
use str0m::change::SdpAnswer;
use str0m::channel::{ChannelConfig, ChannelId};
use str0m::config::DtlsCert;
use str0m::net::{Protocol, Receive};
use str0m::{Candidate, Event, IceConnectionState, IceCreds, Input, Output, Rtc, RtcConfig};
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender};

/// A negotiated data channel the dialer opens.
#[derive(Debug, Clone, Copy)]
pub struct Chan {
    pub id: u16,
    pub label: &'static str,
    pub ordered: bool,
    /// False: never retransmitted (real-time media).
    pub reliable: bool,
}

/// How to dial.
#[derive(Clone)]
pub struct DialOpts {
    pub server: SocketAddr,
    /// The fingerprint of the server's DTLS certificate (pinned).
    pub server_fp: [u8; 32],
    /// The gate key ([`dial::Kind::Browser`]) or the link secret ([`dial::Kind::Helper`]).
    pub key: [u8; 32],
    pub kind: dial::Kind,
    /// Our ICE credentials; the ufrag goes into the tag (a new one for every dial).
    pub creds: IceCreds,
    /// Our DTLS certificate (the server pins its fingerprint from the tagged ufrag).
    pub cert: DtlsCert,
    /// Dial time, Unix seconds.
    pub t: u32,
    pub channels: Vec<Chan>,
    /// Local address to bind; its IP is our ICE candidate, so not unspecified (port 0: any).
    pub bind: SocketAddr,
    /// While set, nothing is read from the network (tests: a stalled link). Becomes
    /// [`Dialer::stall`].
    pub stall: Arc<AtomicBool>,
    /// At most this many bytes a second are read from the network (0: no limit; tests: a slow
    /// link, whose queue is the socket's receive buffer).
    pub read_bps: Arc<AtomicU64>,
}

impl DialOpts {
    /// Fresh ICE credentials (the ufrag goes into the tag, so a new one per dial).
    pub fn fresh_creds() -> IceCreds {
        IceCreds {
            ufrag: random_ice_chars(8),
            pass: random_ice_chars(24),
        }
    }

    /// A new random DTLS certificate.
    pub fn new_cert() -> anyhow::Result<DtlsCert> {
        str0m::crypto::from_feature_flags()
            .dtls_provider
            .generate_certificate()
            .ok_or_else(|| anyhow::anyhow!("cannot generate a DTLS certificate"))
    }
}

/// Letters and digits from the system's random source (ICE ufrag and password).
pub fn random_ice_chars(n: usize) -> String {
    const A: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789";
    let mut b = vec![0u8; n];
    aws_lc_rs::rand::fill(&mut b).expect("system random source");
    b.iter().map(|x| A[*x as usize % A.len()] as char).collect()
}

/// What the dialer reports.
#[derive(Debug)]
pub enum DEvent {
    Open(u16),
    Data(u16, Vec<u8>),
    /// The connection ended (failed, or closed by the server); nothing follows.
    Closed(String),
}

/// A running dial. Dropping it closes the connection.
pub struct Dialer {
    tx: mpsc::Sender<(u16, bool, Vec<u8>)>,
    pub rx: UnboundedReceiver<DEvent>,
    stop: Arc<AtomicBool>,
    /// While set, nothing is read from the network (a stalled link; tests).
    #[cfg_attr(not(test), allow(dead_code))]
    pub stall: Arc<AtomicBool>,
    /// Datagrams received from the server.
    #[cfg_attr(not(test), allow(dead_code))]
    pub received: Arc<AtomicUsize>,
    /// Datagrams and bytes both ways, failed sends (the log line when the link ends).
    pub traffic: Arc<Traffic>,
    waker: Arc<mio::Waker>,
    thread: Option<std::thread::JoinHandle<()>>,
    /// Our socket's address.
    pub local: SocketAddr,
}

impl Drop for Dialer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        let _ = self.waker.wake();
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

impl Dialer {
    /// Send one message on a channel (queued until it is open). False once the dialer ended.
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn write(&self, stream: u16, binary: bool, data: Vec<u8>) -> bool {
        self.tx.send((stream, binary, data)).is_ok() && self.waker.wake().is_ok()
    }

    /// A handle that writes like [`Dialer::write`] (for other tasks).
    pub fn writer(&self) -> DialWriter {
        DialWriter {
            tx: self.tx.clone(),
            waker: self.waker.clone(),
        }
    }
}

/// Writes to a dialer's channels from anywhere.
#[derive(Clone)]
pub struct DialWriter {
    tx: mpsc::Sender<(u16, bool, Vec<u8>)>,
    waker: Arc<mio::Waker>,
}

impl DialWriter {
    pub fn write(&self, stream: u16, binary: bool, data: Vec<u8>) -> bool {
        self.tx.send((stream, binary, data)).is_ok() && self.waker.wake().is_ok()
    }
}

const SOCK: mio::Token = mio::Token(0);
const WAKE: mio::Token = mio::Token(1);

/// Dial: local offer, synthesized answer, then run the connection on a thread.
pub fn dial(o: DialOpts) -> std::io::Result<Dialer> {
    let (tx, crx) = mpsc::channel::<(u16, bool, Vec<u8>)>();
    let (etx, rx) = tokio::sync::mpsc::unbounded_channel();
    let stop = Arc::new(AtomicBool::new(false));
    let stall = o.stall.clone();
    let received = Arc::new(AtomicUsize::new(0));
    let traffic = Arc::new(Traffic::default());
    let poll = mio::Poll::new()?;
    let mut sock = mio::net::UdpSocket::bind(o.bind)?;
    let local = sock.local_addr()?;
    poll.registry()
        .register(&mut sock, SOCK, mio::Interest::READABLE)?;
    let waker = Arc::new(mio::Waker::new(poll.registry(), WAKE)?);
    let (stop2, received2, stall2) = (stop.clone(), received.clone(), stall.clone());
    let traffic2 = traffic.clone();
    let thread = std::thread::Builder::new()
        .name("dialer".into())
        .spawn(move || {
            let mut r = Run {
                sock,
                me: local,
                chans: Vec::new(),
                open: Vec::new(),
                etx,
                traffic: traffic2,
                errs: SendErrLog::default(),
            };
            if let Err(e) = r.run(o, poll, crx, &stop2, &stall2, &received2) {
                let _ = r.etx.send(DEvent::Closed(e));
            }
        })?;
    Ok(Dialer {
        tx,
        rx,
        stop,
        stall,
        received,
        traffic,
        waker,
        thread: Some(thread),
        local,
    })
}

struct Run {
    sock: mio::net::UdpSocket,
    me: SocketAddr,
    chans: Vec<(ChannelId, u16)>,
    open: Vec<u16>,
    etx: UnboundedSender<DEvent>,
    traffic: Arc<Traffic>,
    errs: SendErrLog,
}

/// Failed UDP sends are logged once at the first, then as a summary at most every
/// [`SendErrLog::EVERY`] (a Wi-Fi that drops out fails every send: thousands a second).
#[derive(Default)]
struct SendErrLog {
    first_logged: bool,
    /// Errors since the last line, by errno.
    since: BTreeMap<i32, u64>,
    logged_at: Option<Instant>,
}

impl SendErrLog {
    const EVERY: Duration = Duration::from_secs(10);

    /// A send to `to` failed; the line to log now, if any.
    fn failed(&mut self, e: &std::io::Error, to: SocketAddr, now: Instant) -> Option<String> {
        let errno = e.raw_os_error().unwrap_or(0);
        if !self.first_logged {
            self.first_logged = true;
            self.logged_at = Some(now);
            return Some(format!(
                "link: UDP send to {to} failed: {e} ({}); further failures are summarised every \
                 {} s",
                errno_name(errno),
                Self::EVERY.as_secs()
            ));
        }
        *self.since.entry(errno).or_default() += 1;
        self.due(now)
    }

    /// The summary line, when one is due.
    fn due(&mut self, now: Instant) -> Option<String> {
        if self.since.is_empty()
            || self
                .logged_at
                .is_some_and(|t| now.saturating_duration_since(t) < Self::EVERY)
        {
            return None;
        }
        let n: u64 = self.since.values().sum();
        let secs = self
            .logged_at
            .map_or(0.0, |t| now.saturating_duration_since(t).as_secs_f64());
        let line = format!(
            "link: {n} UDP sends failed in the last {secs:.0} s: {}",
            errno_counts(&self.since)
        );
        self.since.clear();
        self.logged_at = Some(now);
        Some(line)
    }
}

impl Run {
    fn setup(&mut self, o: &DialOpts) -> Result<Rtc, String> {
        let mut rtc = RtcConfig::new()
            .set_local_ice_credentials(o.creds.clone())
            .set_dtls_cert(o.cert.clone())
            .set_sctp_max_message_size(sdp::MAX_MESSAGE_SIZE as u32)
            .build(Instant::now());
        rtc.add_local_candidate(Candidate::host(self.me, "udp").map_err(|e| e.to_string())?);
        let mut api = rtc.sdp_api();
        for c in &o.channels {
            let id = api.add_channel_with_config(ChannelConfig {
                label: c.label.into(),
                negotiated: Some(c.id),
                ordered: c.ordered,
                reliability: if c.reliable {
                    str0m::channel::Reliability::Reliable
                } else {
                    str0m::channel::Reliability::MaxRetransmits { retransmits: 0 }
                },
                ..Default::default()
            });
            self.chans.push((id, c.id));
        }
        let (offer, pending) = api.apply().ok_or("no offer")?;
        let offer = offer.to_sdp_string();
        let fp = sdp::sdp_value(&offer, "a=fingerprint:sha-256")
            .and_then(identity::parse_fingerprint)
            .ok_or("no fingerprint in our offer")?;
        let mid = sdp::sdp_value(&offer, "a=mid:")
            .ok_or("no mid in our offer")?
            .to_owned();
        let ufrag = dial::build_kind(o.kind, &o.key, &fp, o.t, &o.creds.ufrag);
        let answer = sdp::server_answer(&mid, &ufrag, &o.server_fp, &[sdp::Cand::Udp(o.server)]);
        let answer = SdpAnswer::from_sdp_string(&answer).map_err(|e| e.to_string())?;
        rtc.sdp_api()
            .accept_answer(pending, answer)
            .map_err(|e| e.to_string())?;
        Ok(rtc)
    }

    fn run(
        &mut self,
        o: DialOpts,
        mut poll: mio::Poll,
        crx: mpsc::Receiver<(u16, bool, Vec<u8>)>,
        stop: &AtomicBool,
        stall: &AtomicBool,
        received: &AtomicUsize,
    ) -> Result<(), String> {
        let mut rtc = self.setup(&o)?;
        let mut queued: Vec<(u16, bool, Vec<u8>)> = Vec::new();
        let mut buf = vec![0u8; 2048];
        let mut events = mio::Events::with_capacity(16);
        let mut closing = false;
        // Slow link (tests): bytes that may be read now, refilled at `read_bps`.
        let read_bps = o.read_bps.clone();
        let mut tokens = 0f64;
        let mut refilled = Instant::now();
        // The last read stopped before the socket was empty (the read budget or the slow
        // link's tokens): read again without waiting for a new readiness edge (mio's are edge
        // triggered, and a sender waiting for our acknowledgements sends nothing new).
        let mut more = false;
        loop {
            if stop.load(Ordering::Acquire) {
                if closing {
                    return Ok(());
                }
                // Like pc.close(): the server should hear about it.
                let _ = rtc.close();
                closing = true;
            }
            let mut next = self.pump(&mut rtc)?;
            while let Ok(m) = crx.try_recv() {
                queued.push(m);
            }
            if !queued.is_empty() {
                let open = &self.open;
                let chans = &self.chans;
                queued.retain(|(s, binary, data)| {
                    if !open.contains(s) {
                        return true;
                    }
                    let Some(c) = chans.iter().find(|x| x.1 == *s).map(|x| x.0) else {
                        return false; // not one of ours: dropped
                    };
                    !rtc.channel(c)
                        .is_some_and(|mut ch| ch.write(*binary, data).unwrap_or(false))
                });
                next = self.pump(&mut rtc)?;
            }
            if closing {
                continue;
            }
            let bps = read_bps.load(Ordering::Relaxed);
            if bps > 0 {
                let now = Instant::now();
                tokens =
                    (tokens + now.duration_since(refilled).as_secs_f64() * bps as f64).min(4096.0);
                refilled = now;
            }
            let stalled = stall.load(Ordering::Acquire) || (bps > 0 && tokens <= 0.0);
            let wait = if stalled {
                Duration::from_millis(2)
            } else if more {
                Duration::ZERO
            } else {
                next.saturating_duration_since(Instant::now())
                    .min(Duration::from_millis(100))
            };
            if let Err(e) = poll.poll(&mut events, Some(wait)) {
                if e.kind() != std::io::ErrorKind::Interrupted {
                    return Err(format!("poll: {e}"));
                }
            }
            if !stalled {
                // Everything waiting (pictures come in bursts), then the timers.
                more = true;
                for _ in 0..256 {
                    if bps > 0 && tokens <= 0.0 {
                        break;
                    }
                    let (n, from) = match self.sock.recv_from(&mut buf) {
                        Ok(v) => v,
                        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                            more = false;
                            break;
                        }
                        Err(_) => {
                            // e.g. ICMP port unreachable reported on the socket
                            more = false;
                            break;
                        }
                    };
                    received.fetch_add(1, Ordering::Relaxed);
                    self.traffic.rx(n);
                    if bps > 0 {
                        tokens -= n as f64;
                    }
                    let Ok(contents) = buf[..n].try_into() else {
                        continue;
                    };
                    let _ = rtc.handle_input(Input::Receive(
                        Instant::now(),
                        Receive {
                            proto: Protocol::Udp,
                            source: from,
                            destination: self.me,
                            contents,
                        },
                    ));
                    self.pump(&mut rtc)?;
                }
            }
            let _ = rtc.handle_input(Input::Timeout(Instant::now()));
            if let Some(l) = self.errs.due(Instant::now()) {
                tracing::warn!("{l}");
            }
        }
    }

    /// Drain str0m's output: datagrams out, channel events to the owner. The next timeout, or
    /// why the connection ended.
    fn pump(&mut self, rtc: &mut Rtc) -> Result<Instant, String> {
        loop {
            match rtc.poll_output() {
                Ok(Output::Timeout(t)) => return Ok(t),
                Ok(Output::Transmit(t)) => match self.sock.send_to(&t.contents, t.destination) {
                    Ok(_) => self.traffic.tx(t.contents.len()),
                    Err(e) => {
                        self.traffic.send_error(e.raw_os_error().unwrap_or(0));
                        if let Some(l) = self.errs.failed(&e, t.destination, Instant::now()) {
                            tracing::warn!("{l}");
                        }
                    }
                },
                Ok(Output::Event(Event::ChannelOpen(c, _))) => {
                    if let Some(&(_, s)) = self.chans.iter().find(|x| x.0 == c) {
                        if !self.open.contains(&s) {
                            self.open.push(s);
                            let _ = self.etx.send(DEvent::Open(s));
                        }
                    }
                }
                Ok(Output::Event(Event::ChannelData(d))) => {
                    self.traffic.data();
                    if let Some(&(_, s)) = self.chans.iter().find(|x| x.0 == d.id) {
                        let _ = self.etx.send(DEvent::Data(s, d.data));
                    }
                }
                Ok(Output::Event(Event::ChannelClose(c))) => {
                    if let Some(&(_, s)) = self.chans.iter().find(|x| x.0 == c) {
                        return Err(format!("channel {s} closed by the server"));
                    }
                }
                Ok(Output::Event(Event::IceConnectionStateChange(
                    IceConnectionState::Disconnected,
                ))) => return Err("ICE disconnected".into()),
                Ok(Output::Event(Event::Closed)) => return Err("closed by the server".into()),
                Ok(Output::Event(_)) => {}
                // e.g. the server's certificate does not match the pin
                Err(e) => return Err(format!("{e}")),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn send_errors_are_logged_once_then_summarised() {
        let mut l = SendErrLog::default();
        let to: SocketAddr = "192.0.2.1:9".parse().unwrap();
        let t0 = Instant::now();
        let unreach = std::io::Error::from_raw_os_error(libc::ENETUNREACH);
        let full = std::io::Error::from_raw_os_error(libc::ENOBUFS);
        let first = l.failed(&unreach, to, t0).expect("the first is logged");
        assert!(
            first.contains("192.0.2.1:9") && first.contains("ENETUNREACH"),
            "{first}"
        );
        for k in 0..1000 {
            let e = if k % 2 == 0 { &unreach } else { &full };
            assert!(l.failed(e, to, t0 + Duration::from_millis(k)).is_none());
        }
        assert!(l.due(t0 + Duration::from_secs(5)).is_none());
        let s = l.due(t0 + SendErrLog::EVERY).expect("a summary");
        assert_eq!(
            s,
            "link: 1000 UDP sends failed in the last 10 s: ENETUNREACH 500, ENOBUFS 500"
        );
        assert!(l.due(t0 + SendErrLog::EVERY * 3).is_none(), "nothing new");
    }

    #[test]
    fn traffic_tells_no_udp_from_no_data() {
        let t = Traffic::default();
        assert!(
            t.summary()
                .contains("udp in 0 datagrams / 0 B (last never)"),
            "{}",
            t.summary()
        );
        t.rx(100);
        t.rx(50);
        t.tx(70);
        t.send_error(libc::EAGAIN);
        let s = t.summary();
        assert!(
            s.starts_with("udp in 2 datagrams / 150 B (last 0.0 s ago), out 1 / 70 B"),
            "{s}"
        );
        assert!(s.contains("channel data last never"), "{s}");
        assert!(s.ends_with("send errors: EAGAIN 1"), "{s}");
        t.data();
        assert!(t.summary().contains("channel data last 0.0 s ago"));
    }

    /// Sends that the kernel refuses are counted (by errno), not silently ignored.
    #[test]
    fn a_dial_whose_sends_fail_counts_them() {
        str0m::crypto::from_feature_flags().install_process_default();
        let d = dial(DialOpts {
            // From a socket bound to loopback to an address beyond it: every send fails
            // (EINVAL).
            server: "192.0.2.1:9".parse().unwrap(),
            server_fp: [0; 32],
            key: [1; 32],
            kind: dial::Kind::Helper,
            creds: DialOpts::fresh_creds(),
            cert: DialOpts::new_cert().unwrap(),
            t: 0,
            channels: crate::link::helper::CHANNELS.to_vec(),
            bind: "127.0.0.1:0".parse().unwrap(),
            stall: Default::default(),
            read_bps: Default::default(),
        })
        .unwrap();
        let t0 = Instant::now();
        while d.traffic.send_errors().is_empty() && t0.elapsed() < Duration::from_secs(3) {
            std::thread::sleep(Duration::from_millis(20));
        }
        let errs = d.traffic.send_errors();
        println!("{}", d.traffic.summary());
        assert!(!errs.is_empty(), "{}", d.traffic.summary());
        assert_eq!(d.traffic.tx_pkts.load(Ordering::Relaxed), 0);
    }
}
