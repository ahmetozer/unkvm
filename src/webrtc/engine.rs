// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Ahmet OZER

//! The WebRTC thread: UDP sockets, the ICE-TCP listener and its
//! connections, all sessions, frame fan-out.
//!
//! Audio (Opus from `crate::audio`) rides in the same session as a second
//! media section when the page offers one; a session may also be audio only
//! (the page's "Lowest latency" mode shows MJPEG and has no video here).
//!
//! One `mio` poll waits for datagrams, commands (via a waker) and the
//! earliest str0m timeout. Every mutation of an `Rtc` is followed by a full
//! drain of `poll_output`, as str0m requires.

use super::egress::{EgressTracker, MAX_WAIT};
use super::keyframe::{KeyframeGate, MIN_INTERVAL};
use super::rate::{Limits, RateController, Reason};
use super::tcp::{self, Conn};
use super::throttle::Throttle;
use super::tunnel::{self, RawDatagram, Side, Tunnel, TunnelHook, TunnelInfo, Unclaimed};
use super::usable::{Load, Usable};
use super::{OfferAnswer, OfferError, Owner};
use crate::video::{now_us, Codec as VideoCodec, EncodedFrame, Pipeline, PipelineHandle};
use mio::net::{TcpListener, UdpSocket};
use mio::{Events, Interest, Poll, Token, Waker};
use std::collections::{HashMap, HashSet, VecDeque};
use std::io::ErrorKind;
use std::net::{IpAddr, SocketAddr};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};
use str0m::bwe::{Bitrate, BweKind};
use str0m::change::SdpOffer;
use str0m::format::{Codec, FormatParams};
use str0m::media::{Frequency, MediaKind, MediaTime, Mid, Pt};
use str0m::net::{Protocol, Receive, TcpType};
use str0m::rtp::Extension;
use str0m::{Candidate, Event, IceConnectionState, Input, Output, Rtc, RtcConfig};
use tokio::sync::oneshot;

const WAKER: Token = Token(0);
const TCP_LISTENER: Token = Token(1);
/// UDP socket `i` has token `UDP_BASE + i`.
const UDP_BASE: usize = 2;
/// TCP connection `k` has token `TCP_BASE + k`.
const TCP_BASE: usize = 1 << 20;
/// How often str0m reports stats (and our rates are measured over).
const STATS_INTERVAL: Duration = Duration::from_secs(1);
/// Housekeeping runs at least this often (idle timeouts, keyframe retries).
const TICK: Duration = Duration::from_millis(100);
/// Highest video bitrate we size buffers for.
const MAX_VIDEO_KBPS: usize = 20_000;
/// Start value of a new session's bandwidth estimate (lower if the cap is lower).
const INITIAL_ESTIMATE_KBPS: u32 = 1500;
/// Most extra send-wait allowed for draining a keyframe at the estimated rate.
const MAX_KEYFRAME_DRAIN: Duration = Duration::from_millis(1500);
/// str0m's send and resend buffer, in packets: one second at
/// [`MAX_VIDEO_KBPS`] with about 1100 payload bytes per packet (2273).
const SEND_BUFFER_PACKETS: usize = (MAX_VIDEO_KBPS * 1000 / 8).div_ceil(1100);
/// Local payload types offered for H.264 (packetization-mode 1 only):
/// Constrained Baseline first, then Baseline. str0m answers with the
/// browser's numbers.
const H264_PARAMS: [(u8, u8, u32); 2] = [(108, 109, 0x42e01f), (127, 121, 0x42001f)];
/// Local payload type and RTX type offered for VP8 (software encoder).
#[cfg(feature = "sw-encoder")]
const VP8_PARAMS: (u8, u8) = (96, 97);
/// Our id for the playout-delay RTP header extension (free in str0m's
/// standard map; str0m answers with the viewer's id).
const PLAYOUT_DELAY_EXT_ID: u8 = 5;
/// How often the delay figures are logged.
const LATENCY_LOG_INTERVAL: Duration = Duration::from_secs(10);
/// Until the viewer reports a picture, a keyframe is repeated this long after
/// the last one it was sent (see `EngineConfig::first_frame_keyframes`).
const KEYFRAME_REPEAT: Duration = Duration::from_secs(1);
/// Payload type offered for Opus (str0m answers with the viewer's number).
const OPUS_PT: u8 = 111;
/// Stream id put on every media section of an offer that has none, so the
/// answer puts audio and video in one MediaStream and the browser plays
/// them in sync (it pairs streams by this id; see `with_stream_id`).
const STREAM_ID: &str = "unkvm";
/// How often the interface addresses are read again to bind new ones and close
/// vanished ones (`EngineConfig::rescan`; see `Engine::sync_addresses`).
pub(super) const ADDRESS_RESCAN: Duration = Duration::from_secs(2);

/// Lists the addresses of the running interfaces (replaceable in tests).
pub(super) type Interfaces = Arc<dyn Fn() -> Vec<IpAddr> + Send + Sync>;

pub(super) struct EngineConfig {
    pub udp_port: u16,
    /// ICE-TCP listen port; `None` = no ICE-TCP, `Some(0)` = any free port.
    pub tcp_port: Option<u16>,
    pub addresses: Vec<IpAddr>,
    pub idle_timeout: Duration,
    /// UDP port advertised with external addresses, 0 = our UDP port.
    pub external_port: u16,
    pub max_sessions: usize,
    pub interfaces: Interfaces,
    /// How often `interfaces` is read again when `addresses` is empty.
    pub rescan: Duration,
    /// The user's limits. `None`: the engine never touches the encoder's
    /// bitrate or fps (estimates are still measured and reported).
    pub limits: Option<Limits>,
    /// Below this the frame rate is reduced with the bitrate.
    pub floor_kbps: u32,
    /// The source's frame rate, the base for the floor rule.
    pub nominal_fps: u32,
    /// Debug bottleneck on outgoing UDP, 0 = off.
    pub throttle_kbps: u32,
    /// Largest playout delay asked of the viewer with the playout-delay RTP
    /// header extension (smallest is always 0); `None` = extension not offered.
    pub playout_delay_max_ms: Option<u16>,
    /// Minimum given to str0m's estimator (it pads up to it), kbit/s; 0 = none.
    pub bwe_min_kbps: u32,
    /// Keyframes repeated, one per [`KEYFRAME_REPEAT`], after a session's
    /// first one until its page reports a picture (`POST .../playing`).
    pub first_frame_keyframes: u32,
    /// Target sound; `None` when `audio.enabled = false` (an audio section
    /// is still answered, it just never carries packets).
    pub audio: Option<crate::audio::Audio>,
    /// The viewer's microphone: Opus the pages send on their audio section goes here
    /// (`None`: ignored).
    pub mic: Option<crate::mic::Mic>,
}

impl EngineConfig {
    /// Loopback-only config for tests.
    #[cfg(test)]
    pub fn test(idle_timeout: Duration) -> Self {
        Self {
            udp_port: 0,
            tcp_port: None,
            addresses: vec!["127.0.0.1".parse().unwrap()],
            idle_timeout,
            external_port: 0,
            max_sessions: 4,
            interfaces: Arc::new(system_ips),
            rescan: Duration::from_millis(100),
            limits: None,
            floor_kbps: 300,
            nominal_fps: 30,
            throttle_kbps: 0,
            playout_delay_max_ms: Some(100),
            bwe_min_kbps: 0,
            // Off: most tests count keyframes; the repeat has its own tests.
            first_frame_keyframes: 0,
            audio: None,
            mic: None,
        }
    }
}

pub(super) enum Cmd {
    Offer {
        sdp: String,
        owner: Owner,
        /// Resolved `external_addresses`.
        external: Vec<IpAddr>,
        /// Public `ip:port`s of our UDP socket (NAT discovery, `remote.public_address`).
        public: Vec<SocketAddr>,
        reply: oneshot::Sender<Result<OfferAnswer, OfferError>>,
    },
    Close {
        id: String,
        reply: oneshot::Sender<bool>,
    },
    Snapshot {
        reply: oneshot::Sender<Snapshot>,
    },
    /// The user changed cap, fps limit or Auto.
    Limits(Limits),
    /// Debug bottleneck, 0 = off.
    Throttle(u32),
    /// Something the session's page reports or asks for.
    Viewer {
        id: String,
        event: ViewerEvent,
        reply: oneshot::Sender<ViewerReply>,
    },
    /// Start admitting dial-ins with this hook (replaces any earlier one).
    Tunnels(Box<TunnelHook>),
    /// Admit browser dials again through the installed hook (it stayed for helpers); false
    /// when there is no hook.
    BrowsersOn {
        accept: tokio::sync::mpsc::Sender<tunnel::TunnelConn>,
        reply: oneshot::Sender<bool>,
    },
    /// Stop admitting browser dial-ins and close every browser tunnel; `keep` (the one a
    /// request to turn remote access off came through) is closed by its application side once
    /// it answered, at the latest after [`tunnel::KEEP_GRACE`]. Without helpers the hook goes
    /// and the reply has its gate (the replay cache is kept); with helpers (`link.accept`) the
    /// hook stays for them and the reply is `None`.
    TunnelsOff {
        keep: Option<u64>,
        reply: oneshot::Sender<Option<crate::remote::dial::Gate>>,
    },
    /// Open the raw seam (NAT discovery): STUN responses nobody claims go to `tx`.
    Raw {
        tx: tokio::sync::mpsc::Sender<RawDatagram>,
        pending: Arc<AtomicUsize>,
    },
}

/// What a page says about its session (`POST /api/webrtc/session/{id}/...`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ViewerEvent {
    /// The `<video>` element shows frames.
    Playing,
    /// No picture yet: send a keyframe.
    Keyframe,
    /// The page's sound is on (true) or off: send audio packets or not.
    Audio(bool),
    /// The page sends its microphone on the audio section (true) or stopped.
    Mic(bool),
}

/// The engine's answer to a [`ViewerEvent`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ViewerReply {
    Done,
    /// No such session.
    NotFound,
    /// Not done, and why (the page shows it).
    Refused(String),
}

enum Pump {
    Frame(EncodedFrame),
    /// The frame task fell behind the encoder: every session must resync on a keyframe.
    Lagged,
    /// An Opus packet of target sound.
    Audio(crate::audio::AudioPacket),
}

/// Engine state for a stats endpoint.
#[derive(Debug, Clone, serde::Serialize)]
pub struct Snapshot {
    pub udp_port: u16,
    /// The addresses a UDP socket is bound on now (they follow the interfaces).
    pub udp_addresses: Vec<SocketAddr>,
    /// `None` when ICE-TCP is off.
    pub tcp_port: Option<u16>,
    pub max_sessions: usize,
    pub sessions: Vec<SessionInfo>,
    /// Times the encoder was asked for a keyframe.
    pub keyframes_asked: u64,
    /// Viewer keyframe requests merged into an earlier ask.
    pub keyframe_requests_merged: u64,
    /// Merged requests no keyframe answered, asked for when the interval ended.
    pub keyframe_requests_deferred: u64,
    /// Packets dropped because a UDP socket or a TCP connection's send
    /// buffer was full.
    pub tx_dropped: u64,
    pub bandwidth: Bandwidth,
    /// Debug bottleneck (`--throttle-kbps`), `None` when off.
    pub throttle_kbps: Option<u32>,
    /// Datagrams the debug bottleneck dropped.
    pub throttle_dropped: u64,
    /// Remote dial-in tunnels.
    pub tunnels: Vec<TunnelInfo>,
}

/// The encoder's rate and what set it.
#[derive(Debug, Clone, Default, serde::Serialize)]
pub struct Bandwidth {
    /// The user's settings; `None` when the engine does not manage the encoder.
    pub auto: Option<bool>,
    pub cap_kbps: Option<u32>,
    pub fps_limit: Option<u32>,
    pub floor_kbps: u32,
    /// Lowest estimate among connected sessions.
    pub estimate_kbps: Option<f64>,
    /// The session with that estimate, when the estimate limits the encoder.
    pub limiting_session: Option<String>,
    /// Connected sessions sharing the encoder.
    pub viewers: usize,
    /// What the encoder is set to.
    pub effective_kbps: Option<u32>,
    pub effective_fps_limit: Option<u32>,
    pub reason: Option<Reason>,
    /// Encoder changes made by the estimate (not by the user).
    pub auto_changes: u64,
    /// Encoder output / setting, smoothed, while the estimate limits it
    /// (1.0 = on target); the setting is divided by it.
    pub overshoot: f64,
}

/// The selected ICE candidate pair.
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub struct CandidatePair {
    /// "udp" or "tcp".
    pub protocol: &'static str,
    pub local: SocketAddr,
    pub remote: SocketAddr,
    /// "local" when the viewer's address is private, else "external".
    pub network: &'static str,
}

#[derive(Debug, Clone, Default, serde::Serialize)]
pub struct SessionInfo {
    pub id: String,
    pub client_id: Option<String>,
    /// ICE connection state.
    pub state: &'static str,
    /// DTLS is up and media can flow.
    pub connected: bool,
    /// Waiting for a keyframe before sending again.
    pub waiting_keyframe: bool,
    pub frames_sent: u64,
    pub frames_skipped: u64,
    /// Keyframes written to this session.
    pub keyframes_sent: u64,
    /// Keyframes asked for because the page had not reported a picture yet.
    pub keyframe_repeats: u32,
    /// Keyframes the page asked for (`POST .../keyframe`).
    pub page_keyframe_requests: u64,
    /// RTP retransmissions (RTX packets) sent. str0m also sends bandwidth
    /// probes as RTX copies of recent packets, which count here too.
    pub rtx_packets: u64,
    /// The page reported that its video plays.
    pub playing: bool,
    /// From DTLS connected to the page's first "playing", ms.
    pub first_picture_ms: Option<u64>,
    /// PLI/FIR received from the viewer.
    pub keyframe_requests: u64,
    /// Times the send side fell behind (packets waiting over 200 ms).
    pub egress_stalls: u64,
    pub age_ms: u64,
    pub candidate: Option<CandidatePair>,
    pub rtt_ms: Option<f64>,
    /// Cumulative, from the viewer's receiver reports.
    pub packets_lost: Option<u64>,
    pub loss_fraction: Option<f32>,
    pub nacks: u64,
    pub plis: u64,
    pub firs: u64,
    /// RTP bytes sent per second over the last stats interval, in kbit/s.
    pub sent_kbps: f64,
    /// Frames written to this session per second over the last stats interval.
    pub fps: f64,
    /// The H.264 profile-level-id the viewer offered for the payload type we send.
    pub offered_profile_level_id: Option<String>,
    /// Bandwidth estimate for this viewer, kbit/s, as str0m (or REMB) gives it.
    pub estimate_kbps: Option<f64>,
    /// The estimate without decreases measured while application-limited
    /// (see `usable.rs`), kbit/s: what Auto follows.
    pub usable_kbps: Option<f64>,
    /// The last lower estimate was measured while sending little, and is ignored.
    pub app_limited: bool,
    /// Times str0m's estimator was reset to the usable rate before a frame
    /// the pacer would have held back.
    pub bwe_resets: u64,
    /// "twcc" (str0m's estimator) or "remb" (the browser's own estimate).
    pub estimate_source: Option<&'static str>,
    /// Encoded video written to this session, kbit/s.
    pub media_kbps: f64,
    /// RTP padding packets (BWE probing and keep-up), kbit/s.
    pub padding_kbps: f64,
    /// Everything sent to this viewer (media, resends, padding, RTCP, STUN,
    /// SRTP/UDP payload overhead), kbit/s.
    pub wire_kbps: f64,
    /// Longest time a written frame waited in str0m's send queue (pacer)
    /// before its packets left, over the last stats interval, ms.
    pub send_wait_ms: f64,
    /// The viewer accepted the playout-delay header extension (asks its
    /// jitter buffer for at most `playout_delay_max_ms`).
    pub playout_delay: bool,
    /// The session has a video section (false: audio only).
    pub video: bool,
    /// The session has an audio section.
    pub audio: bool,
    /// The page's sound is on: audio packets are sent.
    pub audio_on: bool,
    pub audio_packets_sent: u64,
    /// Opus RTP sent over the last stats interval, kbit/s.
    pub audio_kbps: f64,
    /// The page sends its microphone (and holds it, unless a newer session took it).
    pub mic_on: bool,
    /// Microphone packets received from the page.
    pub mic_packets: u64,
}

/// Per-session counters for the 10 s log line.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
struct Tally {
    frames: u64,
    keys: u64,
    plis: u64,
    firs: u64,
    nacks: u64,
    rtx: u64,
}

impl Tally {
    fn of(i: &SessionInfo) -> Self {
        Self {
            frames: i.frames_sent,
            keys: i.keyframes_sent,
            plis: i.plis,
            firs: i.firs,
            nacks: i.nacks,
            rtx: i.rtx_packets,
        }
    }

    fn since(self, before: Self) -> Self {
        Self {
            frames: self.frames.saturating_sub(before.frames),
            keys: self.keys.saturating_sub(before.keys),
            plis: self.plis.saturating_sub(before.plis),
            firs: self.firs.saturating_sub(before.firs),
            nacks: self.nacks.saturating_sub(before.nacks),
            rtx: self.rtx.saturating_sub(before.rtx),
        }
    }

    fn describe(self) -> String {
        format!(
            "{} frames ({} key), PLI {}, FIR {}, NACK {}, rtx {}",
            self.frames, self.keys, self.plis, self.firs, self.nacks, self.rtx
        )
    }
}

/// Counters at the previous egress stats event.
#[derive(Clone, Copy)]
struct Counters {
    at: Instant,
    rtp: u64,
    frames: u64,
    media: u64,
    padding: u64,
    wire: u64,
}

struct Session {
    info: SessionInfo,
    owner: Owner,
    last_stats: Option<Counters>,
    /// Bytes of encoded frames written, padding packets and all datagrams sent.
    media_bytes: u64,
    padding_bytes: u64,
    wire_bytes: u64,
    est_twcc: Option<f64>,
    est_remb: Option<f64>,
    /// Logged that the stream's level exceeds the offered level.
    level_warned: bool,
    rtc: Rtc,
    mid: Option<Mid>,
    pt: Option<Pt>,
    /// The RTX payload type paired with `pt`.
    rtx_pt: Option<Pt>,
    /// Every negotiated video codec with its payload and RTX types. `pt` and
    /// `rtx_pt` follow the codec of the frames being sent (the encoder can
    /// change from hardware H.264 to software VP8 mid-session).
    video_pts: Vec<(VideoCodec, Pt, Option<Pt>)>,
    /// Candidate types by address from the offer ("host", "srflx", ...).
    offered_candidates: HashMap<SocketAddr, String>,
    /// The candidate pair last logged.
    logged_pair: Option<CandidatePair>,
    connected_at: Option<Instant>,
    first_key_at: Option<Instant>,
    playing_at: Option<Instant>,
    /// When to repeat a keyframe while no picture is reported.
    next_repeat: Option<Instant>,
    /// Counters at the last latency log line.
    logged: Tally,
    created: Instant,
    last_rx: Instant,
    next_timeout: Instant,
    egress: EgressTracker,
    /// Why the session ends; it is removed on the next housekeeping pass.
    end: Option<String>,
    /// Longest send wait since the last latency log line, ms.
    send_wait_log_ms: f64,
    usable: Usable,
    /// Encoded frames written over the last second: (when, bytes).
    written: VecDeque<(Instant, usize)>,
    audio_mid: Option<Mid>,
    audio_pt: Option<Pt>,
    /// RTP bytes of the audio stream at the last stats event.
    audio_stats: Option<(Instant, u64)>,
    /// Where this session's microphone packets go.
    mic: Option<crate::mic::Mic>,
}

struct Net {
    poll: Poll,
    /// UDP sockets by slot (the slot is the poll token); `None`: closed, reusable.
    socks: Vec<Option<UdpSocket>>,
    by_addr: HashMap<SocketAddr, usize>,
    port: u16,
    tx_dropped: u64,
    tcp: Option<TcpListener>,
    tcp_port: Option<u16>,
    conns: HashMap<usize, Conn>,
    /// (local, peer) to connection key.
    conn_by_addr: HashMap<(SocketAddr, SocketAddr), usize>,
    next_conn: usize,
    throttle: Option<Throttle>,
    throttle_dropped: u64,
}

impl Net {
    fn token(i: usize) -> Token {
        Token(UDP_BASE + i)
    }

    /// Listen for ICE-TCP on every address (dual-stack when IPv6 exists).
    /// An accepted connection's local address is the address the viewer
    /// dialled, which is what str0m matches against its candidates.
    fn listen_tcp(&mut self, port: u16) {
        let any6 = SocketAddr::from((std::net::Ipv6Addr::UNSPECIFIED, port));
        let any4 = SocketAddr::from((std::net::Ipv4Addr::UNSPECIFIED, port));
        let bound = TcpListener::bind(any6).or_else(|_| TcpListener::bind(any4));
        match bound.and_then(|mut l| {
            self.poll
                .registry()
                .register(&mut l, TCP_LISTENER, Interest::READABLE)?;
            Ok(l)
        }) {
            Ok(l) => {
                let port = l.local_addr().map(|a| a.port()).unwrap_or(port);
                tracing::info!("webrtc: ICE-TCP listening on tcp port {port}");
                self.tcp_port = Some(port);
                self.tcp = Some(l);
            }
            Err(e) => tracing::warn!("webrtc: ICE-TCP off, cannot listen on tcp port {port}: {e}"),
        }
    }

    fn accept(&mut self) {
        let Some(l) = &self.tcp else {
            return;
        };
        loop {
            let (mut stream, peer) = match l.accept() {
                Ok(v) => v,
                Err(e) if e.kind() == ErrorKind::WouldBlock => return,
                Err(e) => {
                    tracing::debug!("webrtc: tcp accept: {e}");
                    return;
                }
            };
            if self.conns.len() >= tcp::MAX_CONNS {
                tracing::debug!("webrtc: too many tcp connections, refusing {peer}");
                continue;
            }
            let Ok(local) = stream.local_addr() else {
                continue;
            };
            let (local, peer) = (tcp::canonical(local), tcp::canonical(peer));
            let _ = stream.set_nodelay(true);
            let mut key = self.next_conn;
            while self.conns.contains_key(&key) {
                key = (key + 1) % (usize::MAX - TCP_BASE);
            }
            self.next_conn = (key + 1) % (usize::MAX - TCP_BASE);
            if let Err(e) = self.poll.registry().register(
                &mut stream,
                Token(TCP_BASE + key),
                Interest::READABLE | Interest::WRITABLE,
            ) {
                tracing::debug!("webrtc: register tcp {peer}: {e}");
                continue;
            }
            tracing::debug!("webrtc: tcp connection from {peer} to {local}");
            self.conns.insert(key, Conn::new(stream, local, peer));
            self.conn_by_addr.insert((local, peer), key);
        }
    }

    fn remove_conn(&mut self, key: usize) {
        if let Some(mut c) = self.conns.remove(&key) {
            let _ = self.poll.registry().deregister(&mut c.stream);
            self.conn_by_addr.remove(&(c.local, c.peer));
            tracing::debug!("webrtc: tcp connection from {} closed", c.peer);
        }
    }

    /// The socket for `ip` on our port, binding it if new.
    fn ensure(&mut self, ip: IpAddr) -> anyhow::Result<SocketAddr> {
        if let Some((a, _)) = self.by_addr.iter().find(|(a, _)| a.ip() == ip) {
            return Ok(*a);
        }
        let mut s = UdpSocket::bind(SocketAddr::new(ip, self.port))?;
        let addr = s.local_addr()?;
        if self.port == 0 {
            self.port = addr.port();
        }
        let i = match self.socks.iter().position(Option::is_none) {
            Some(i) => i,
            None => {
                self.socks.push(None);
                self.socks.len() - 1
            }
        };
        self.poll
            .registry()
            .register(&mut s, Self::token(i), Interest::READABLE)?;
        self.socks[i] = Some(s);
        self.by_addr.insert(addr, i);
        tracing::info!("webrtc: listening on udp {addr}");
        Ok(addr)
    }

    /// Close the socket on `addr` (its address is gone). Its slot is reused.
    fn release(&mut self, addr: SocketAddr) {
        let Some(i) = self.by_addr.remove(&addr) else {
            return;
        };
        if let Some(mut s) = self.socks[i].take() {
            let _ = self.poll.registry().deregister(&mut s);
        }
        tracing::info!("webrtc: address gone, closed udp {addr}");
    }

    fn send(&mut self, proto: Protocol, from: SocketAddr, to: SocketAddr, data: &[u8]) {
        if proto == Protocol::Tcp {
            let Some(c) = self
                .conn_by_addr
                .get(&(from, to))
                .and_then(|k| self.conns.get_mut(k))
            else {
                tracing::debug!("webrtc: no tcp connection {from} -> {to}");
                return;
            };
            if !c.queue(data) {
                self.tx_dropped += 1;
            }
            c.flush();
            return;
        }
        if let Some(t) = &mut self.throttle {
            if !t.push(Instant::now(), from, to, data) {
                self.throttle_dropped += 1;
            }
            return;
        }
        self.send_udp(from, to, data);
    }

    fn send_udp(&mut self, from: SocketAddr, to: SocketAddr, data: &[u8]) {
        let Some(&i) = self.by_addr.get(&from) else {
            tracing::debug!("webrtc: no socket for {from}");
            return;
        };
        let Some(sock) = &self.socks[i] else {
            return;
        };
        match sock.send_to(data, to) {
            Ok(_) => {}
            Err(e) if e.kind() == ErrorKind::WouldBlock => self.tx_dropped += 1,
            Err(e) => tracing::debug!("webrtc: send to {to}: {e}"),
        }
    }

    /// Send what the debug bottleneck has let through by `now`.
    fn flush_throttle(&mut self, now: Instant) {
        let due = match &mut self.throttle {
            Some(t) => t.due(now),
            None => return,
        };
        for p in due {
            self.send_udp(p.from, p.to, &p.data);
        }
    }

    fn set_throttle(&mut self, kbps: u32) {
        let old = self.throttle.take();
        if let Some(mut t) = old {
            for p in t.drain() {
                self.send_udp(p.from, p.to, &p.data);
            }
        }
        if kbps > 0 {
            tracing::warn!("webrtc: debug throttle on outgoing UDP: {kbps} kbit/s");
            self.throttle = Some(Throttle::new(kbps));
        } else {
            tracing::info!("webrtc: debug throttle off");
        }
    }
}

/// Addresses to offer as host candidates.
fn candidate_ips(cfg: &EngineConfig) -> Vec<IpAddr> {
    if !cfg.addresses.is_empty() {
        return cfg.addresses.clone();
    }
    (cfg.interfaces)()
}

/// Whether a viewer at `ip` is on a private network (LAN, VPN) rather than
/// reaching us from the internet.
pub(super) fn is_private(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v) => {
            let o = v.octets();
            v.is_private()
                || v.is_loopback()
                || v.is_link_local()
                // 100.64.0.0/10, carrier-grade NAT; Tailscale uses it.
                || (o[0] == 100 && (o[1] & 0xc0) == 64)
        }
        IpAddr::V6(v) => match v.to_ipv4_mapped() {
            Some(v4) => is_private(IpAddr::V4(v4)),
            None => {
                let s0 = v.segments()[0];
                v.is_loopback() || (s0 & 0xfe00) == 0xfc00 || (s0 & 0xffc0) == 0xfe80
            }
        },
    }
}

/// Addresses of every running, non-loopback interface.
pub(crate) fn system_ips() -> Vec<IpAddr> {
    match if_addrs::get_if_addrs() {
        Ok(ifs) => ifs
            .into_iter()
            .filter(|i| i.is_oper_up() && !i.is_loopback() && !i.is_link_local())
            .map(|i| i.ip())
            .filter(|ip| match ip {
                IpAddr::V4(v) => !v.is_unspecified(),
                // fe80::/10 needs a scope id the SDP cannot carry.
                IpAddr::V6(v) => !v.is_unspecified() && (v.segments()[0] & 0xffc0) != 0xfe80,
            })
            .collect(),
        Err(e) => {
            tracing::warn!("webrtc: listing interfaces: {e}");
            Vec::new()
        }
    }
}

/// What `spawn` reports back.
pub(super) struct Started {
    pub tx: mpsc::Sender<Cmd>,
    pub side: mpsc::Sender<Side>,
    pub waker: Arc<Waker>,
    pub udp_port: u16,
    pub tcp_port: Option<u16>,
}

pub(super) fn spawn(
    cfg: EngineConfig,
    pipeline: Pipeline,
    rt: tokio::runtime::Handle,
) -> anyhow::Result<Started> {
    str0m::crypto::from_feature_flags().install_process_default();
    let poll = Poll::new()?;
    let waker = Arc::new(Waker::new(poll.registry(), WAKER)?);
    let mut net = Net {
        poll,
        socks: Vec::new(),
        by_addr: HashMap::new(),
        port: cfg.udp_port,
        tx_dropped: 0,
        tcp: None,
        tcp_port: None,
        conns: HashMap::new(),
        conn_by_addr: HashMap::new(),
        next_conn: 0,
        throttle: None,
        throttle_dropped: 0,
    };
    if cfg.throttle_kbps > 0 {
        net.set_throttle(cfg.throttle_kbps);
    }
    if let Some(p) = cfg.tcp_port {
        net.listen_tcp(p);
    }
    let (tx, rx) = mpsc::channel();
    let (side_tx, side_rx) = mpsc::channel();
    let (ftx, frx) = mpsc::channel();
    let managed = cfg.limits.is_some();
    let rate = RateController::new(
        cfg.limits.unwrap_or(Limits {
            cap_kbps: 4000,
            fps_limit: 0,
            auto: true,
        }),
        cfg.floor_kbps,
        cfg.nominal_fps,
    );
    let mut engine = Engine {
        rate,
        managed,
        last_key_bytes: 0,
        last_output_check: None,
        handle: pipeline.handle(),
        pipeline,
        cfg,
        net,
        sessions: Vec::new(),
        kf: KeyframeGate::new(MIN_INTERVAL),
        rt,
        pump: None,
        audio_pump: None,
        ftx,
        frx,
        waker: waker.clone(),
        level_idc: None,
        written_ms: Vec::new(),
        latency_logged: Instant::now(),
        tunnels: Vec::new(),
        hook: None,
        raw: None,
        next_tunnel: 1,
        side_tx: side_tx.clone(),
        side_rx,
        drops_logged: Instant::now(),
        addresses_synced: Instant::now(),
        bind_failed: HashSet::new(),
    };
    engine.sync_addresses();
    if engine.net.by_addr.is_empty() {
        tracing::warn!("webrtc: no usable address yet; sockets are bound when one appears");
    }
    let (udp_port, tcp_port) = (engine.net.port, engine.net.tcp_port);
    std::thread::Builder::new()
        .name("webrtc".into())
        .spawn(move || engine.run(rx))?;
    Ok(Started {
        tx,
        side: side_tx,
        waker,
        udp_port,
        tcp_port,
    })
}

struct Engine {
    rate: RateController,
    /// The engine sets the encoder's bitrate and fps limit.
    managed: bool,
    /// Size of the last keyframe, for the send-wait allowance.
    last_key_bytes: usize,
    last_output_check: Option<Instant>,
    pipeline: Pipeline,
    handle: PipelineHandle,
    cfg: EngineConfig,
    net: Net,
    sessions: Vec<Session>,
    kf: KeyframeGate,
    rt: tokio::runtime::Handle,
    pump: Option<tokio::task::JoinHandle<()>>,
    /// Forwards audio packets while a session listens.
    audio_pump: Option<tokio::task::JoinHandle<()>>,
    ftx: mpsc::Sender<Pump>,
    frx: mpsc::Receiver<Pump>,
    waker: Arc<Waker>,
    /// `level_idc` of the last keyframe's SPS.
    level_idc: Option<u8>,
    /// Capture-to-written delays (ms) of the frames fanned out since the
    /// last latency log line, and when that line was written.
    written_ms: Vec<f32>,
    latency_logged: Instant,
    /// Remote dial-in tunnels (`tunnel.rs`).
    tunnels: Vec<Tunnel>,
    /// Set once dial-ins are admitted.
    hook: Option<TunnelHook>,
    /// The raw seam: where unclaimed STUN responses go, and its send counter.
    raw: Option<(tokio::sync::mpsc::Sender<RawDatagram>, Arc<AtomicUsize>)>,
    next_tunnel: u64,
    /// For tunnel handles (a separate channel, so they do not keep the engine alive).
    side_tx: mpsc::Sender<Side>,
    side_rx: mpsc::Receiver<Side>,
    drops_logged: Instant,
    /// Last time the UDP sockets were matched to the interface addresses.
    addresses_synced: Instant,
    /// Addresses whose bind failed (warned once; retried on every sync).
    bind_failed: HashSet<IpAddr>,
}

/// Forward encoded frames from the pipeline to the engine thread. Holding the
/// subscription keeps the pipeline running; aborting the task stops it.
async fn pump(pipeline: Pipeline, tx: mpsc::Sender<Pump>, waker: Arc<Waker>) {
    use tokio::sync::broadcast::error::RecvError;
    let mut sub = match pipeline.subscribe() {
        Ok(s) => s,
        Err(e) => {
            tracing::error!("webrtc: cannot start video pipeline: {e:#}");
            return;
        }
    };
    loop {
        let msg = match sub.recv().await {
            Ok(f) => Pump::Frame(f),
            Err(RecvError::Lagged(_)) => Pump::Lagged,
            Err(RecvError::Closed) => return,
        };
        if tx.send(msg).is_err() || waker.wake().is_err() {
            return;
        }
    }
}

/// Forward Opus packets to the engine thread. Holding the subscription keeps
/// capture running; aborting the task stops it.
async fn audio_pump(audio: crate::audio::Audio, tx: mpsc::Sender<Pump>, waker: Arc<Waker>) {
    let mut sub = audio.subscribe();
    while let Some(p) = sub.recv().await {
        if tx.send(Pump::Audio(p)).is_err() || waker.wake().is_err() {
            return;
        }
    }
}

/// Drain one `Rtc` until it returns a timeout. Returns true if the session
/// wants a keyframe (PLI/FIR).
fn drain(s: &mut Session, net: &mut Net, now: Instant) -> bool {
    let mut want_key = false;
    loop {
        match s.rtc.poll_output() {
            Ok(Output::Timeout(t)) => {
                s.next_timeout = t;
                return want_key;
            }
            Ok(Output::Transmit(t)) => {
                if let Some(pt) = s.pt {
                    s.egress.on_transmit(&t.contents, *pt, now);
                }
                if let (Some(rtx), Some((p, _))) = (s.rtx_pt, super::egress::rtp_pt_ts(&t.contents))
                {
                    if p == *rtx && !super::egress::is_rtp_padding(&t.contents) {
                        s.info.rtx_packets += 1;
                    }
                }
                s.wire_bytes += t.contents.len() as u64;
                if super::egress::is_rtp_padding(&t.contents) {
                    s.padding_bytes += t.contents.len() as u64;
                }
                net.send(t.proto, t.source, t.destination, &t.contents);
            }
            Ok(Output::Event(e)) => match e {
                Event::Connected => {
                    tracing::info!(
                        "webrtc {}: connected {} ms after the offer",
                        s.info.id,
                        now.saturating_duration_since(s.created).as_millis()
                    );
                    s.info.connected = true;
                    s.info.waiting_keyframe = true;
                    s.connected_at = Some(now);
                }
                Event::MediaAdded(m) if m.kind == MediaKind::Video && s.mid.is_none() => {
                    s.mid = Some(m.mid);
                    s.video_pts = pick_pts(&mut s.rtc, m.mid);
                    (s.pt, s.rtx_pt) = s
                        .video_pts
                        .first()
                        .map(|&(_, p, r)| (Some(p), r))
                        .unwrap_or_default();
                }
                Event::MediaAdded(m) if m.kind == MediaKind::Audio && s.audio_mid.is_none() => {
                    s.audio_mid = Some(m.mid);
                    s.audio_pt = pick_opus(&mut s.rtc, m.mid);
                }
                Event::MediaData(d) if Some(d.mid) == s.audio_mid => {
                    // The page's microphone (Opus); only while it says it is on. Empty
                    // payloads are the sender's padding (bandwidth probes), not audio.
                    if let (true, false, Some(m)) = (s.info.mic_on, d.data.is_empty(), &s.mic) {
                        s.info.mic_packets += 1;
                        m.packet(
                            &s.info.id,
                            crate::mic::player::MicPacket {
                                seq: d.seq_range.end().as_u16(),
                                ts: d.time.numer() as u32,
                                data: d.data.to_vec(),
                            },
                        );
                    }
                }
                Event::KeyframeRequest(_) => {
                    s.info.keyframe_requests += 1;
                    want_key = true;
                }
                Event::IceConnectionStateChange(st) => {
                    s.info.state = ice_state(st);
                    if st == IceConnectionState::Disconnected {
                        s.end.get_or_insert_with(|| "ICE disconnected".into());
                    }
                }
                Event::PeerStats(p) => {
                    if let Some(c) = p.selected_candidate_pair {
                        let pair = CandidatePair {
                            protocol: if c.protocol == Protocol::Udp {
                                "udp"
                            } else {
                                "tcp"
                            },
                            local: c.local.addr,
                            remote: c.remote.addr,
                            network: if is_private(c.remote.addr.ip()) {
                                "local"
                            } else {
                                "external"
                            },
                        };
                        if s.logged_pair.as_ref() != Some(&pair) {
                            tracing::info!(
                                "webrtc {}: candidate pair {} {} (ours) <- {} ({}, {}){}",
                                s.info.id,
                                pair.protocol,
                                pair.local,
                                pair.remote,
                                s.remote_type(pair.remote),
                                pair.network,
                                if s.logged_pair.is_some() {
                                    ", changed"
                                } else {
                                    ""
                                }
                            );
                            s.logged_pair = Some(pair.clone());
                        }
                        s.info.candidate = Some(pair);
                    }
                    if let Some(rtt) = p.rtt {
                        s.info.rtt_ms = Some(rtt.as_secs_f64() * 1000.0);
                    }
                }
                Event::MediaEgressStats(m) if Some(m.mid) == s.audio_mid => s.on_audio_stats(&m),
                Event::MediaEgressStats(m) => s.on_egress_stats(&m),
                Event::Closed => {
                    s.end.get_or_insert_with(|| "DTLS closed by viewer".into());
                }
                Event::EgressBitrateEstimate(BweKind::Twcc {
                    estimate,
                    can_probe,
                }) => {
                    // Without probing (no TWCC negotiated) the value is stale.
                    s.est_twcc = can_probe.then(|| estimate.as_f64() / 1000.0);
                    s.update_estimate();
                }
                Event::EgressBitrateEstimate(BweKind::Remb { estimate, .. }) => {
                    s.est_remb = Some(estimate.as_f64() / 1000.0);
                    s.update_estimate();
                }
                _ => {}
            },
            Err(e) => {
                s.end.get_or_insert_with(|| format!("error: {e}"));
                s.next_timeout = now + TICK;
                return want_key;
            }
        }
    }
}

fn ice_state(s: IceConnectionState) -> &'static str {
    match s {
        IceConnectionState::New => "new",
        IceConnectionState::Checking => "checking",
        IceConnectionState::Connected => "connected",
        IceConnectionState::Completed => "completed",
        IceConnectionState::Disconnected => "disconnected",
    }
}

impl Session {
    /// The viewer's candidate type for `addr`: the type the offer gave it,
    /// else "prflx" (learned from its checks: an mDNS-hidden host address,
    /// a NAT mapping, or an offer sent before its candidates were gathered).
    fn remote_type(&self, addr: SocketAddr) -> &str {
        self.offered_candidates
            .get(&addr)
            .map_or("prflx", |t| t.as_str())
    }

    /// One line of totals for the end of the session.
    fn summary(&self, now: Instant) -> String {
        let ms = |a: Option<Instant>, b: Option<Instant>| match (a, b) {
            (Some(a), Some(b)) => format!("{} ms", b.saturating_duration_since(a).as_millis()),
            _ => "never".into(),
        };
        let first_picture = match (self.connected_at, self.playing_at) {
            (Some(_), Some(_)) => ms(self.connected_at, self.playing_at),
            (Some(_), None) => "never reported by the page".into(),
            (None, _) => "-".into(),
        };
        format!(
            "after {:.1} s: {}, {} repeated keyframes, {} asked by the page; first keyframe {} \
             after connect, first picture {}",
            now.saturating_duration_since(self.created).as_secs_f64(),
            Tally::of(&self.info).describe(),
            self.info.keyframe_repeats,
            self.info.page_keyframe_requests,
            ms(self.connected_at, self.first_key_at),
            first_picture,
        )
    }

    /// Connected, no picture reported, and a keyframe repeat is due.
    fn repeat_due(&self, now: Instant, max: u32) -> bool {
        self.info.connected
            && self.mid.is_some()
            && self.end.is_none()
            && self.playing_at.is_none()
            && self.info.keyframe_repeats < max
            && self.next_repeat.is_some_and(|t| now >= t)
    }

    /// Encoded video written over the last second, kbit/s.
    fn written_kbps(&mut self, now: Instant) -> f64 {
        while self
            .written
            .front()
            .is_some_and(|w| now.saturating_duration_since(w.0) > Duration::from_secs(1))
        {
            self.written.pop_front();
        }
        self.written.iter().map(|w| w.1).sum::<usize>() as f64 * 8.0 / 1000.0
    }

    /// Recompute the usable rate from the estimate and what was sent.
    fn update_usable(&mut self, cap_kbps: u32, now: Instant) {
        let Some(est) = self.info.estimate_kbps else {
            self.info.usable_kbps = None;
            return;
        };
        let load = Load {
            sent_kbps: self.written_kbps(now),
            queued: self.egress.queued(now),
            cap_kbps: f64::from(cap_kbps),
        };
        let was = self.usable.app_limited;
        let u = self.usable.update(est, load, now);
        if self.usable.app_limited && !was {
            tracing::debug!(
                "webrtc {}: estimate {est:.0} kbps measured while sending {:.0} kbps \
                 (application-limited), keeping {u:.0} kbps",
                self.info.id,
                load.sent_kbps
            );
        }
        self.info.usable_kbps = Some(u);
        self.info.app_limited = self.usable.app_limited;
    }

    /// Before writing a frame of `bytes`: if str0m's estimate is an
    /// application-limited one, its pacer (1.1 x the estimate) would hold the
    /// frame back; start str0m's estimator from the usable rate instead.
    fn maybe_reset_bwe(&mut self, bytes: usize, now: Instant) {
        if self.est_twcc.is_none() {
            return; // REMB only: str0m does not pace
        }
        let (Some(est), Some(usable)) = (self.info.estimate_kbps, self.info.usable_kbps) else {
            return;
        };
        let Some(to) = self.usable.reset_to(est, usable, bytes, now) else {
            return;
        };
        tracing::info!(
            "webrtc {}: estimate {est:.0} kbps is application-limited; estimator reset to \
             {to:.0} kbps before a {bytes}-byte frame",
            self.info.id
        );
        self.rtc.bwe().reset(Bitrate::kbps(to as u64));
        self.est_twcc = Some(to);
        self.update_estimate();
        self.info.usable_kbps = Some(to);
        self.info.app_limited = false;
        self.info.bwe_resets = self.usable.resets;
    }

    /// TWCC (str0m's own estimator) when available, else the browser's REMB.
    fn update_estimate(&mut self) {
        let (e, src) = match (self.est_twcc, self.est_remb) {
            (Some(e), _) => (Some(e), Some("twcc")),
            (None, Some(e)) => (Some(e), Some("remb")),
            (None, None) => (None, None),
        };
        self.info.estimate_kbps = e;
        self.info.estimate_source = src;
    }

    fn on_audio_stats(&mut self, m: &str0m::stats::MediaEgressStats) {
        if let Some((at, bytes)) = self.audio_stats {
            let dt = m.timestamp.saturating_duration_since(at).as_secs_f64();
            if dt > 0.0 {
                self.info.audio_kbps = m.bytes.saturating_sub(bytes) as f64 * 8.0 / 1000.0 / dt;
            }
        }
        self.audio_stats = Some((m.timestamp, m.bytes));
    }

    /// Wants audio packets now.
    fn hears(&self) -> bool {
        self.info.audio_on
            && self.audio_mid.is_some()
            && self.audio_pt.is_some()
            && self.end.is_none()
    }

    fn on_egress_stats(&mut self, m: &str0m::stats::MediaEgressStats) {
        let i = &mut self.info;
        i.nacks = m.nacks;
        i.plis = m.plis;
        i.firs = m.firs;
        if let Some(rtt) = m.rtt {
            i.rtt_ms = Some(rtt.as_secs_f64() * 1000.0);
        }
        if let Some(l) = m.loss {
            i.loss_fraction = Some(l);
        }
        if let Some(r) = &m.remote {
            i.packets_lost = Some(r.packets_lost);
        }
        let now = Counters {
            at: m.timestamp,
            rtp: m.bytes,
            frames: i.frames_sent,
            media: self.media_bytes,
            padding: self.padding_bytes,
            wire: self.wire_bytes,
        };
        let wait = self.egress.take_interval(m.timestamp).as_secs_f64() * 1000.0;
        i.send_wait_ms = wait;
        self.send_wait_log_ms = self.send_wait_log_ms.max(wait);
        if let Some(p) = self.last_stats {
            let dt = now.at.saturating_duration_since(p.at).as_secs_f64();
            if dt > 0.0 {
                let kbps = |a: u64, b: u64| a.saturating_sub(b) as f64 * 8.0 / 1000.0 / dt;
                i.sent_kbps = kbps(now.rtp, p.rtp);
                i.fps = now.frames.saturating_sub(p.frames) as f64 / dt;
                i.media_kbps = kbps(now.media, p.media);
                i.padding_kbps = kbps(now.padding, p.padding);
                i.wire_kbps = kbps(now.wire, p.wire);
            }
        }
        self.last_stats = Some(now);
    }
}

/// `level_idc` from the SPS of an Annex-B access unit.
pub(crate) fn h264_level_idc(au: &[u8]) -> Option<u8> {
    let i = au
        .windows(4)
        .position(|w| w[..3] == [0, 0, 1] && w[3] & 0x1f == 7)?;
    au.get(i + 6).copied()
}

/// Whether the offer allows TWCC: the transport-wide sequence number header
/// extension and `transport-cc` feedback.
pub(super) fn offers_twcc(sdp: &str) -> bool {
    sdp.contains("transport-wide-cc-extensions") && sdp.contains(" transport-cc")
}

/// `a=fmtp:<pt> ...profile-level-id=<hex>` of the offer, by payload type.
fn offered_plids(sdp: &str) -> HashMap<u8, String> {
    sdp.lines()
        .filter_map(|l| {
            let rest = l.trim_end().strip_prefix("a=fmtp:")?;
            let (pt, params) = rest.split_once(' ')?;
            let plid = params
                .split(';')
                .find_map(|p| p.trim().strip_prefix("profile-level-id="))?;
            Some((pt.parse().ok()?, plid.to_ascii_lowercase()))
        })
        .collect()
}

/// `a=candidate` lines of an SDP: address to type ("host", "srflx", ...).
fn sdp_candidates(sdp: &str) -> HashMap<SocketAddr, String> {
    sdp.lines()
        .filter_map(|l| {
            let f: Vec<&str> = l
                .trim_end()
                .strip_prefix("a=candidate:")?
                .split_whitespace()
                .collect();
            let ip: IpAddr = f.get(4)?.parse().ok()?;
            let port: u16 = f.get(5)?.parse().ok()?;
            let typ = f
                .iter()
                .position(|w| *w == "typ")
                .and_then(|i| f.get(i + 1))?;
            Some((SocketAddr::new(ip, port), (*typ).to_owned()))
        })
        .collect()
}

/// The negotiated H.264 payload type with packetization-mode 1, preferring
/// Constrained Baseline, and its RTX payload type.
fn pick_pt(rtc: &mut Rtc, mid: Mid) -> Option<(Pt, Option<Pt>)> {
    let w = rtc.writer(mid)?;
    w.payload_params()
        .filter(|p| {
            let s = p.spec();
            s.codec == Codec::H264 && s.format.packetization_mode == Some(1)
        })
        .min_by_key(|p| match p.spec().format.profile_level_id.map(|v| v >> 8) {
            Some(0x42e0) => 0,
            Some(0x4200) => 1,
            _ => 2,
        })
        .map(|p| (p.pt(), p.resend()))
}

/// Every negotiated video codec the encoders can produce: H.264 (see
/// [`pick_pt`]) first, then VP8.
fn pick_pts(rtc: &mut Rtc, mid: Mid) -> Vec<(VideoCodec, Pt, Option<Pt>)> {
    let mut v: Vec<_> = pick_pt(rtc, mid)
        .map(|(p, r)| (VideoCodec::H264, p, r))
        .into_iter()
        .collect();
    if let Some(w) = rtc.writer(mid) {
        if let Some(p) = w.payload_params().find(|p| p.spec().codec == Codec::Vp8) {
            v.push((VideoCodec::Vp8, p.pt(), p.resend()));
        }
    }
    v
}

/// The negotiated Opus payload type.
fn pick_opus(rtc: &mut Rtc, mid: Mid) -> Option<Pt> {
    let w = rtc.writer(mid)?;
    let pt = w
        .payload_params()
        .find(|p| p.spec().codec == Codec::Opus)
        .map(|p| p.pt());
    pt
}

/// The media sections of an offer we serve.
#[derive(Debug, PartialEq)]
pub(super) struct Offered {
    pub video: Option<Mid>,
    pub audio: Option<Mid>,
}

/// Check the offer: at most one video section (recvonly) and at most one
/// audio section, at least one of them, nothing else. The audio section may
/// be recvonly or sendrecv: a page that later sends its microphone on the
/// same section needs no other change here (what it sends is not used yet).
/// An inactive audio section is ignored.
pub(super) fn check_offer(sdp: &str) -> Result<Offered, String> {
    let mut o = Offered {
        video: None,
        audio: None,
    };
    let mid_of = |sec: &str, what: &str| -> Result<Mid, String> {
        sec.lines()
            .find_map(|l| l.trim_end().strip_prefix("a=mid:"))
            .map(Mid::from)
            .ok_or_else(|| format!("the {what} section has no a=mid"))
    };
    for sec in sdp.split("\nm=").skip(1) {
        if sec.starts_with("video ") {
            if o.video.is_some() {
                return Err("offer has more than one video section".into());
            }
            if sec.contains("a=sendonly") || sec.contains("a=inactive") {
                return Err("the video section must be recvonly".into());
            }
            o.video = Some(mid_of(sec, "video")?);
        } else if sec.starts_with("audio ") {
            if o.audio.is_some() {
                return Err("offer has more than one audio section".into());
            }
            if sec.contains("a=sendonly") {
                return Err("the audio section must be recvonly or sendrecv".into());
            }
            let mid = mid_of(sec, "audio")?;
            if !sec.contains("a=inactive") {
                o.audio = Some(mid);
            }
        } else {
            return Err("offer may only have one video and one audio section".into());
        }
    }
    if o.video.is_none() && o.audio.is_none() {
        return Err("offer has no media section".into());
    }
    Ok(o)
}

/// Put every audio and video section of an offer in the stream
/// [`STREAM_ID`] (its `a=msid` lines are replaced). str0m answers with the
/// offer's msid, so audio and video end up in the same stream and the
/// browser synchronises their playout using the RTCP sender reports (both
/// are stamped from the same capture clock). A browser's recvonly sections
/// carry no stream of their own (no msid, or "-"); in a sendrecv section
/// the msid names the viewer's outgoing track, which we do not use.
pub(super) fn with_stream_id(sdp: &str) -> String {
    let nl = if sdp.contains("\r\n") { "\r\n" } else { "\n" };
    let mut out = String::with_capacity(sdp.len() + 128);
    let mut parts = sdp.split("\nm=");
    out.push_str(parts.next().unwrap_or(""));
    for sec in parts {
        out.push_str("\nm=");
        let kind = sec.split(' ').next().unwrap_or("");
        if !(kind == "audio" || kind == "video") {
            out.push_str(sec);
            continue;
        }
        for line in sec.split_inclusive('\n') {
            if line.starts_with("a=msid:") {
                continue;
            }
            out.push_str(line);
            if line.starts_with("a=mid:") {
                out.push_str(&format!("a=msid:{STREAM_ID} {STREAM_ID}-{kind}{nl}"));
            }
        }
    }
    out
}

fn new_session_id() -> String {
    use std::io::Read;
    let mut b = [0u8; 16];
    if std::fs::File::open("/dev/urandom")
        .and_then(|mut f| f.read_exact(&mut b))
        .is_err()
    {
        // Not a secret (the endpoint is behind auth), only needs to be unique.
        let t = now_us().to_le_bytes();
        b[..8].copy_from_slice(&t);
        b[8..12].copy_from_slice(&std::process::id().to_le_bytes());
    }
    b.iter().map(|x| format!("{x:02x}")).collect()
}

impl Engine {
    fn run(mut self, rx: mpsc::Receiver<Cmd>) {
        let mut events = Events::with_capacity(64);
        let mut buf = vec![0u8; 2048];
        loop {
            let now = Instant::now();
            let mut deadline = now + TICK;
            for s in &self.sessions {
                deadline = deadline.min(s.next_timeout);
            }
            for t in &self.tunnels {
                deadline = deadline.min(t.next_timeout);
            }
            if self.any_waiting() || self.kf.has_pending() {
                if let Some(t) = self.kf.next_allowed() {
                    deadline = deadline.min(t);
                }
            }
            if let Some(t) = self.net.throttle.as_ref().and_then(|t| t.next_due()) {
                deadline = deadline.min(t);
            }
            let wait = deadline.saturating_duration_since(now);
            if let Err(e) = self.net.poll.poll(&mut events, Some(wait)) {
                if e.kind() != ErrorKind::Interrupted {
                    tracing::error!("webrtc: poll: {e}");
                    std::thread::sleep(TICK);
                }
            }
            for ev in events.iter() {
                match ev.token() {
                    WAKER => {}
                    TCP_LISTENER => self.net.accept(),
                    Token(t) if t >= TCP_BASE => self.read_conn(t - TCP_BASE),
                    Token(t) => self.read_socket(t - UDP_BASE, &mut buf),
                }
            }
            loop {
                match rx.try_recv() {
                    Ok(cmd) => self.command(cmd),
                    Err(mpsc::TryRecvError::Empty) => break,
                    Err(mpsc::TryRecvError::Disconnected) => {
                        self.shutdown();
                        return;
                    }
                }
            }
            while let Ok(side) = self.side_rx.try_recv() {
                self.side(side);
            }
            while let Ok(msg) = self.frx.try_recv() {
                match msg {
                    Pump::Frame(f) => self.fan_out(&f),
                    Pump::Lagged => {
                        for s in &mut self.sessions {
                            s.info.waiting_keyframe = true;
                        }
                    }
                    Pump::Audio(p) => self.fan_out_audio(&p),
                }
            }
            let now = Instant::now();
            let mut want_key = false;
            for s in &mut self.sessions {
                if s.next_timeout <= now {
                    if let Err(e) = s.rtc.handle_input(Input::Timeout(now)) {
                        s.end.get_or_insert_with(|| format!("error: {e}"));
                    }
                    want_key |= drain(s, &mut self.net, now);
                }
            }
            for t in &mut self.tunnels {
                if t.next_timeout <= now {
                    if let Err(e) = t.rtc.handle_input(Input::Timeout(now)) {
                        t.end.get_or_insert_with(|| format!("error: {e}"));
                    }
                    let net = &mut self.net;
                    t.drain(&mut |p, f, to, d| net.send(p, f, to, d));
                }
            }
            if want_key && self.kf.request(now) {
                self.handle.request_keyframe();
            }
            self.housekeeping(now);
            if now.duration_since(self.addresses_synced) >= self.cfg.rescan {
                self.sync_addresses();
            }
            self.net.flush_throttle(Instant::now());
            self.update_rate(now);
        }
    }

    /// Lowest usable estimate among connected sessions, and whose it is.
    fn lowest_estimate(&self) -> Option<(f64, &str)> {
        self.sessions
            .iter()
            .filter(|s| s.info.connected && s.end.is_none() && s.mid.is_some())
            .filter_map(|s| s.info.usable_kbps.map(|e| (e, s.info.id.as_str())))
            .min_by(|a, b| a.0.total_cmp(&b.0))
    }

    fn update_rate(&mut self, now: Instant) {
        let cap = self.rate.limits.cap_kbps;
        for s in &mut self.sessions {
            s.update_usable(cap, now);
        }
        let est = self.lowest_estimate().map(|e| e.0);
        if !self.managed {
            return;
        }
        if self
            .last_output_check
            .is_none_or(|t| now.duration_since(t) >= STATS_INTERVAL)
        {
            self.last_output_check = Some(now);
            let st = self.handle.stats();
            if st.running {
                self.rate.observe_output(f64::from(st.bitrate_kbps), now);
            }
        }
        if let Some(d) = self.rate.update(est, now) {
            tracing::info!(
                "webrtc: encoder {} kbps, fps limit {} ({:?}, lowest estimate {:?} kbps)",
                d.bitrate_kbps,
                d.fps_limit,
                self.rate.reason,
                est.map(|e| e.round())
            );
            self.apply(d);
        }
    }

    fn apply(&self, d: super::rate::Decision) {
        self.handle.set_bitrate(d.bitrate_kbps);
        self.handle.set_fps_limit(d.fps_limit);
    }

    fn set_limits(&mut self, l: Limits) {
        self.managed = true;
        let est = self.lowest_estimate().map(|e| e.0);
        let d = self.rate.set_limits(l, est, Instant::now());
        tracing::info!(
            "webrtc: limits cap {} kbps, fps limit {}, auto {}: encoder {} kbps, fps limit {}",
            l.cap_kbps,
            l.fps_limit,
            l.auto,
            d.bitrate_kbps,
            d.fps_limit
        );
        self.apply(d);
        let now = Instant::now();
        let (min, desired) = bwe_rates(l.cap_kbps, self.cfg.bwe_min_kbps);
        for s in &mut self.sessions {
            s.rtc.bwe().set_bitrate(min, desired);
            drain(s, &mut self.net, now);
        }
    }

    fn bandwidth(&self) -> Bandwidth {
        let low = self.lowest_estimate();
        let applied = self.rate.applied().filter(|_| self.managed);
        let reason = applied.map(|_| self.rate.reason);
        let l = self.managed.then_some(self.rate.limits);
        Bandwidth {
            auto: l.map(|l| l.auto),
            cap_kbps: l.map(|l| l.cap_kbps),
            fps_limit: l.map(|l| l.fps_limit),
            floor_kbps: self.rate.floor_kbps(),
            estimate_kbps: low.map(|e| e.0),
            limiting_session: low
                .filter(|_| matches!(reason, Some(Reason::Estimate | Reason::Floor)))
                .map(|e| e.1.to_owned()),
            viewers: self
                .sessions
                .iter()
                .filter(|s| s.info.connected && s.end.is_none() && s.mid.is_some())
                .count(),
            effective_kbps: applied.map(|d| d.bitrate_kbps),
            effective_fps_limit: applied.map(|d| d.fps_limit),
            reason,
            auto_changes: self.rate.auto_changes,
            overshoot: self.rate.overshoot,
        }
    }

    fn any_waiting(&self) -> bool {
        self.sessions.iter().any(|s| {
            s.info.connected && s.info.waiting_keyframe && s.end.is_none() && s.mid.is_some()
        })
    }

    fn read_socket(&mut self, i: usize, buf: &mut [u8]) {
        let Some(Some(sock)) = self.net.socks.get(i) else {
            return;
        };
        let Ok(local) = sock.local_addr() else {
            return;
        };
        loop {
            let Some(Some(sock)) = self.net.socks.get(i) else {
                return;
            };
            let (n, source) = match sock.recv_from(buf) {
                Ok(v) => v,
                Err(e) if e.kind() == ErrorKind::WouldBlock => return,
                Err(e) => {
                    // e.g. ICMP port unreachable surfacing as ECONNREFUSED
                    tracing::trace!("webrtc: recv on {local}: {e}");
                    continue;
                }
            };
            self.deliver(Protocol::Udp, source, local, &buf[..n], None);
        }
    }

    /// A TCP connection is readable or writable.
    fn read_conn(&mut self, key: usize) {
        let Some(c) = self.net.conns.get_mut(&key) else {
            return;
        };
        c.flush();
        let frames = c.read();
        let (peer, local) = (c.peer, c.local);
        for f in frames {
            self.deliver(Protocol::Tcp, peer, local, &f, Some(key));
        }
        if self.net.conns.get(&key).is_some_and(|c| c.dead) {
            self.net.remove_conn(key);
        }
    }

    /// Hand one received packet to the session it belongs to.
    fn deliver(
        &mut self,
        proto: Protocol,
        source: SocketAddr,
        destination: SocketAddr,
        data: &[u8],
        conn: Option<usize>,
    ) {
        let now = Instant::now();
        // Every session and tunnel is ICE-lite and never sends a STUN request,
        // so a STUN response is always for the raw seam (NAT discovery).
        if matches!(tunnel::stun_class(data), Some(2 | 3)) {
            if proto == Protocol::Udp {
                self.raw_response(source, destination, data);
            }
            return;
        }
        let Ok(contents) = data.try_into() else {
            return; // not STUN/DTLS/RTP/RTCP
        };
        let input = Input::Receive(
            now,
            Receive {
                proto,
                source,
                destination,
                contents,
            },
        );
        let bound = conn
            .and_then(|k| self.net.conns.get(&k))
            .and_then(|c| c.session.clone());
        if let Some(tid) = bound.as_deref().and_then(tunnel_id) {
            self.deliver_tunnel(tid, input, data.len(), now);
            return;
        }
        let found = match bound.as_deref() {
            Some(id) => self.sessions.iter_mut().find(|s| s.info.id == id),
            None => self.sessions.iter_mut().find(|s| s.rtc.accepts(&input)),
        };
        let Some(s) = found else {
            if bound.is_none() {
                if let Some(t) = self.tunnels.iter().find(|t| t.rtc.accepts(&input)) {
                    let tid = t.id;
                    if let Some(c) = conn.and_then(|k| self.net.conns.get_mut(&k)) {
                        c.session = Some(tunnel_key(tid));
                    }
                    self.deliver_tunnel(tid, input, data.len(), now);
                    return;
                }
                self.unclaimed(proto, source, destination, data, conn, now);
            }
            return;
        };
        if let Some(c) = conn.and_then(|k| self.net.conns.get_mut(&k)) {
            c.session.get_or_insert_with(|| s.info.id.clone());
        }
        s.last_rx = now;
        if let Err(e) = s.rtc.handle_input(input) {
            tracing::debug!("webrtc {}: input: {e}", s.info.id);
        }
        if drain(s, &mut self.net, now) && self.kf.request(now) {
            self.handle.request_keyframe();
        }
    }

    fn command(&mut self, cmd: Cmd) {
        match cmd {
            Cmd::Offer {
                sdp,
                owner,
                external,
                public,
                reply,
            } => {
                let r = self.offer(&sdp, owner, &external, &public);
                let _ = reply.send(r);
            }
            Cmd::Close { id, reply } => {
                let now = Instant::now();
                let found = match self.sessions.iter_mut().find(|s| s.info.id == id) {
                    Some(s) => {
                        let _ = s.rtc.close();
                        drain(s, &mut self.net, now);
                        s.end = Some("closed by DELETE".into());
                        true
                    }
                    None => false,
                };
                self.housekeeping(now);
                let _ = reply.send(found);
            }
            Cmd::Snapshot { reply } => {
                let now = Instant::now();
                let mut udp_addresses: Vec<SocketAddr> = self.net.by_addr.keys().copied().collect();
                udp_addresses.sort();
                let _ = reply.send(Snapshot {
                    udp_port: self.net.port,
                    udp_addresses,
                    tcp_port: self.net.tcp_port,
                    max_sessions: self.cfg.max_sessions,
                    sessions: self
                        .sessions
                        .iter()
                        .map(|s| SessionInfo {
                            age_ms: now.duration_since(s.created).as_millis() as u64,
                            ..s.info.clone()
                        })
                        .collect(),
                    keyframes_asked: self.kf.asks,
                    keyframe_requests_merged: self.kf.merged,
                    keyframe_requests_deferred: self.kf.deferred,
                    tx_dropped: self.net.tx_dropped,
                    bandwidth: self.bandwidth(),
                    throttle_kbps: self.net.throttle.as_ref().map(|t| t.kbps()),
                    throttle_dropped: self.net.throttle_dropped,
                    tunnels: self.tunnels.iter().map(|t| t.info(now)).collect(),
                });
            }
            Cmd::Limits(l) => self.set_limits(l),
            Cmd::Throttle(kbps) => self.net.set_throttle(kbps),
            Cmd::Viewer { id, event, reply } => {
                let found = self.viewer_event(&id, event, Instant::now());
                let _ = reply.send(found);
            }
            Cmd::Tunnels(h) => {
                let ports = format!(
                    "udp port {}{}",
                    self.net.port,
                    self.net
                        .tcp_port
                        .map_or(String::new(), |p| format!(" and tcp port {p}"))
                );
                if h.accept.is_some() {
                    tracing::info!("remote: dial-ins admitted on {ports}");
                }
                if h.helpers.is_some() {
                    tracing::info!("link: helper dials admitted on {ports}");
                }
                let mut h = *h;
                h.gate.set_browsers(h.accept.is_some());
                self.hook = Some(h);
            }
            Cmd::BrowsersOn { accept, reply } => {
                let ok = match self.hook.as_mut() {
                    Some(h) => {
                        h.accept = Some(accept);
                        h.gate.set_browsers(true);
                        tracing::info!("remote: dial-ins admitted on udp port {}", self.net.port);
                        true
                    }
                    None => false,
                };
                let _ = reply.send(ok);
            }
            Cmd::TunnelsOff { keep, reply } => {
                let gate = match self.hook.take() {
                    Some(mut h) if h.helpers.is_some() => {
                        h.accept = None;
                        h.gate.set_browsers(false);
                        self.hook = Some(h);
                        tracing::info!(
                            "remote: dial-ins no longer admitted (helper dials still are)"
                        );
                        None
                    }
                    Some(h) => {
                        tracing::info!("remote: dial-ins no longer admitted");
                        Some(h.gate)
                    }
                    None => None,
                };
                let now = Instant::now();
                for t in &mut self.tunnels {
                    if t.end.is_some() || t.kind != crate::remote::dial::Kind::Browser {
                        continue;
                    }
                    if Some(t.id) == keep {
                        t.close_by = Some(now + tunnel::KEEP_GRACE);
                        continue;
                    }
                    let _ = t.rtc.close();
                    let net = &mut self.net;
                    t.drain(&mut |p, f, to, d| net.send(p, f, to, d));
                    t.end = Some("remote access turned off".into());
                }
                self.tunnel_housekeeping(now);
                let _ = reply.send(gate);
            }
            Cmd::Raw { tx, pending } => self.raw = Some((tx, pending)),
        }
    }

    fn offer(
        &mut self,
        sdp: &str,
        owner: Owner,
        external: &[IpAddr],
        public: &[SocketAddr],
    ) -> Result<OfferAnswer, OfferError> {
        let media = check_offer(sdp).map_err(OfferError::BadOffer)?;
        let sdp = &with_stream_id(sdp);
        let offer = SdpOffer::from_sdp_string(sdp)
            .map_err(|e| OfferError::BadOffer(format!("cannot parse SDP: {e}")))?;
        // A reconnect replaces the owner's session, so it never counts against the limit.
        let others = self
            .sessions
            .iter()
            .filter(|s| s.end.is_none() && s.owner != owner)
            .count();
        if others >= self.cfg.max_sessions {
            return Err(OfferError::Limit(format!(
                "too many video sessions (limit {})",
                self.cfg.max_sessions
            )));
        }
        let now = Instant::now();
        let cap = self.rate.limits.cap_kbps;
        // Without TWCC feedback str0m's estimator never moves off its start
        // value, yet its pacer would still hold media to 1.1 x that value:
        // such a viewer gets no BWE (and no pacing), as before.
        let twcc = offers_twcc(sdp) && media.video.is_some();
        let mut rc = RtcConfig::new()
            .enable_bwe(twcc.then(|| Bitrate::kbps(u64::from(cap.min(INITIAL_ESTIMATE_KBPS)))))
            // We have our own hysteresis (rate.rs): take every move over 5 %.
            .set_bwe_smoothing(false)
            .set_ice_lite(true)
            .clear_codecs()
            .set_stats_interval(Some(STATS_INTERVAL))
            .set_send_buffer_video(SEND_BUFFER_PACKETS);
        if self.cfg.playout_delay_max_ms.is_some() {
            rc.extension_map()
                .set(PLAYOUT_DELAY_EXT_ID, Extension::PlayoutDelay);
        }
        for (pt, rtx, plid) in H264_PARAMS {
            rc.codec_config()
                .add_h264(pt.into(), Some(rtx.into()), true, plid);
        }
        #[cfg(feature = "sw-encoder")]
        rc.codec_config().add_config(
            VP8_PARAMS.0.into(),
            Some(VP8_PARAMS.1.into()),
            Codec::Vp8,
            Frequency::NINETY_KHZ,
            None,
            FormatParams::default(),
        );
        // Stereo Opus, 20 ms frames (see crate::audio). In-band FEC is not
        // used by our encoder; the parameter only says the decoder can.
        rc.codec_config().add_config(
            OPUS_PT.into(),
            None,
            Codec::Opus,
            Frequency::FORTY_EIGHT_KHZ,
            Some(2),
            FormatParams {
                min_p_time: Some(10),
                use_inband_fec: Some(true),
                stereo: Some(true),
                sprop_stereo: Some(true),
                ..Default::default()
            },
        );
        let mut rtc = rc.build(now);
        let (min, desired) = bwe_rates(cap, self.cfg.bwe_min_kbps);
        rtc.bwe().set_bitrate(min, desired);
        let mut n = 0;
        let mut add = |rtc: &mut Rtc, c: Result<Candidate, _>, what: &str| match c {
            Ok(c) => {
                if rtc.add_local_candidate(c).is_some() {
                    n += 1;
                }
            }
            Err(e) => tracing::debug!("webrtc: {what} candidate: {e}"),
        };
        let mut ips = Vec::new();
        for ip in candidate_ips(&self.cfg) {
            if let Some(addr) = self.bind(ip) {
                add(&mut rtc, Candidate::host(addr, "udp"), "udp");
                ips.push(ip);
            }
        }
        let ext_port = match self.cfg.external_port {
            0 => self.net.port,
            p => p,
        };
        let mut offered: Vec<SocketAddr> = Vec::new();
        for &ip in external {
            if !(ips.contains(&ip) && ext_port == self.net.port) {
                let addr = SocketAddr::new(ip, ext_port);
                offered.push(addr);
                add(&mut rtc, Candidate::host(addr, "udp"), "external udp");
            }
        }
        // The socket's public address(es) as seen from outside (NAT discovery
        // or configured): what a remote viewer's checks reach us through.
        for &addr in public {
            let local = ips.contains(&addr.ip()) && addr.port() == self.net.port;
            if !local && !offered.contains(&addr) {
                offered.push(addr);
                add(&mut rtc, Candidate::host(addr, "udp"), "public udp");
            }
        }
        if let Some(port) = self.net.tcp_port {
            let mut tcp_ips = ips.clone();
            tcp_ips.extend(external.iter().filter(|ip| !ips.contains(ip)));
            for ip in tcp_ips {
                let c = Candidate::builder()
                    .tcp()
                    .host(SocketAddr::new(ip, port))
                    .tcptype(TcpType::Passive)
                    .build();
                add(&mut rtc, c, "tcp");
            }
        }
        if n == 0 {
            return Err(OfferError::Unavailable(
                "no network address to offer as a WebRTC candidate".into(),
            ));
        }
        let answer = rtc
            .sdp_api()
            .accept_offer(offer)
            .map_err(|e| OfferError::BadOffer(format!("cannot accept offer: {e}")))?;
        let video_pts = media
            .video
            .map(|mid| pick_pts(&mut rtc, mid))
            .unwrap_or_default();
        let (pt, rtx_pt) = video_pts
            .first()
            .map(|&(_, p, r)| (Some(p), r))
            .unwrap_or_default();
        let audio_pt = media.audio.and_then(|mid| pick_opus(&mut rtc, mid));
        let playout_delay = media.video.is_some_and(|mid| {
            rtc.media(mid)
                .is_some_and(|m| m.remote_extmap().id_of(Extension::PlayoutDelay).is_some())
        });
        let mut s = Session {
            info: SessionInfo {
                id: new_session_id(),
                client_id: owner.client_id.clone(),
                state: "new",
                waiting_keyframe: true,
                offered_profile_level_id: pt.and_then(|p| offered_plids(sdp).remove(&*p)),
                playout_delay,
                video: media.video.is_some(),
                audio: audio_pt.is_some(),
                ..Default::default()
            },
            owner,
            last_stats: None,
            media_bytes: 0,
            padding_bytes: 0,
            wire_bytes: 0,
            est_twcc: None,
            est_remb: None,
            level_warned: false,
            pt,
            rtx_pt,
            video_pts,
            offered_candidates: sdp_candidates(sdp),
            logged_pair: None,
            connected_at: None,
            first_key_at: None,
            playing_at: None,
            next_repeat: None,
            logged: Tally::default(),
            mid: media.video,
            rtc,
            created: now,
            last_rx: now,
            next_timeout: now,
            egress: EgressTracker::default(),
            end: None,
            send_wait_log_ms: 0.0,
            usable: Usable::new(
                f64::from(self.rate.floor_kbps()) / super::rate::MARGIN,
                f64::from(cap.min(INITIAL_ESTIMATE_KBPS)),
            ),
            written: VecDeque::new(),
            audio_mid: media.audio.filter(|_| audio_pt.is_some()),
            audio_pt,
            audio_stats: None,
            mic: self.cfg.mic.clone(),
        };
        drain(&mut s, &mut self.net, now);
        if media.video.is_some() && s.pt.is_none() {
            return Err(OfferError::BadOffer(
                if cfg!(feature = "sw-encoder") {
                    "offer has neither VP8 nor H.264 with packetization-mode=1 in Baseline or Constrained Baseline profile"
                } else {
                    "offer has no H.264 with packetization-mode=1 in Baseline or Constrained Baseline profile"
                }
                    .into(),
            ));
        }
        let sdp = answer.to_sdp_string();
        let id = s.info.id.clone();
        for old in &mut self.sessions {
            if old.owner == s.owner && old.end.is_none() {
                tracing::info!("webrtc {}: replaced by {id}", old.info.id);
                let _ = old.rtc.close();
                drain(old, &mut self.net, now);
                old.end = Some(format!("replaced by {id}"));
            }
        }
        tracing::info!(
            "webrtc {id}: new session ({} total), {}, TWCC {}, playout-delay extension {}",
            self.sessions.len() + 1,
            match (media.video.is_some(), s.audio_mid.is_some()) {
                (true, true) => "video and audio",
                (true, false) => "video",
                _ => "audio only",
            },
            if twcc { "yes" } else { "no" },
            if playout_delay { "yes" } else { "no" }
        );
        let video = media.video.is_some();
        self.sessions.push(s);
        self.housekeeping(now);
        if video {
            self.ensure_pump();
        }
        Ok(OfferAnswer {
            session_id: id,
            sdp,
        })
    }

    /// Write one Opus packet to every session whose sound is on. Cheap
    /// (one small packet, no pacing): it never holds video back.
    fn fan_out_audio(&mut self, p: &crate::audio::AudioPacket) {
        let now = Instant::now();
        let age = Duration::from_micros(now_us().saturating_sub(p.captured_us));
        // The sender reports map RTP time to this wall clock, the same capture
        // clock video frames use, which is what the browser syncs on.
        let wallclock = now.checked_sub(age).unwrap_or(now);
        let time = MediaTime::new(p.ts48, Frequency::FORTY_EIGHT_KHZ);
        for s in &mut self.sessions {
            if !s.info.connected || !s.hears() {
                continue;
            }
            let (Some(mid), Some(pt)) = (s.audio_mid, s.audio_pt) else {
                continue;
            };
            let Some(w) = s.rtc.writer(mid) else {
                continue;
            };
            match w.write(pt, wallclock, time, p.data.clone()) {
                Ok(()) => s.info.audio_packets_sent += 1,
                Err(e) => tracing::debug!("webrtc {}: audio write: {e}", s.info.id),
            }
            drain(s, &mut self.net, now);
        }
    }

    /// Capture sound while a session wants it, and only then.
    fn update_audio(&mut self) {
        let Some(audio) = &self.cfg.audio else {
            return;
        };
        let want = self.sessions.iter().any(|s| s.hears());
        let running = self.audio_pump.as_ref().is_some_and(|p| !p.is_finished());
        if want && !running {
            self.audio_pump = Some(self.rt.spawn(audio_pump(
                audio.clone(),
                self.ftx.clone(),
                self.waker.clone(),
            )));
        } else if !want {
            if let Some(p) = self.audio_pump.take() {
                p.abort();
            }
        }
    }

    fn fan_out(&mut self, f: &EncodedFrame) {
        let now = Instant::now();
        let age = Duration::from_micros(now_us().saturating_sub(f.captured_us));
        let wallclock = now.checked_sub(age).unwrap_or(now);
        let ts90 = f.captured_us * 9 / 100;
        let data: Arc<[u8]> = Arc::from(&f.data[..]);
        self.written_ms.push(age.as_secs_f32() * 1000.0);
        if f.key && f.codec == VideoCodec::H264 {
            self.level_idc = h264_level_idc(&f.data).or(self.level_idc);
        }
        if f.key {
            self.last_key_bytes = f.data.len();
            self.kf.keyframe_written(now);
        }
        for s in &mut self.sessions {
            let Some(mid) = s.mid else {
                continue;
            };
            // The payload type of this frame's codec. A viewer that did not
            // negotiate it cannot play this stream: end the session (the page
            // then uses MJPEG) rather than leave it waiting.
            let Some(&(_, pt, rtx)) = s.video_pts.iter().find(|(c, ..)| *c == f.codec) else {
                if s.end.is_none() {
                    s.end = Some(format!(
                        "the viewer did not offer {:?}, which the encoder produces",
                        f.codec
                    ));
                }
                continue;
            };
            if s.pt != Some(pt) {
                // Codec switch: the receiver needs a keyframe in the new codec.
                (s.pt, s.rtx_pt) = (Some(pt), rtx);
                s.info.waiting_keyframe = true;
            }
            if !s.info.connected || s.end.is_some() {
                s.info.waiting_keyframe = true;
                continue;
            }
            if s.info.waiting_keyframe && !f.key {
                s.info.frames_skipped += 1;
                continue;
            }
            s.update_usable(self.rate.limits.cap_kbps, now);
            s.maybe_reset_bwe(f.data.len(), now);
            let Some(mut w) = s.rtc.writer(mid) else {
                continue;
            };
            if let Some(max) = self
                .cfg
                .playout_delay_max_ms
                .filter(|_| s.info.playout_delay)
            {
                w = w.playout_delay(
                    MediaTime::from_millis(0),
                    MediaTime::from_millis(u64::from(max)),
                );
            }
            match w.write(pt, wallclock, MediaTime::from_90khz(ts90), data.clone()) {
                Ok(()) => {
                    if f.key && !s.level_warned {
                        warn_level(s, self.level_idc);
                    }
                    if f.key {
                        s.info.keyframes_sent += 1;
                        if s.first_key_at.is_none() {
                            s.first_key_at = Some(now);
                            tracing::info!(
                                "webrtc {}: first keyframe ({} bytes) written {} ms after connect",
                                s.info.id,
                                f.data.len(),
                                s.connected_at
                                    .map_or(0, |c| now.saturating_duration_since(c).as_millis())
                            );
                        }
                        // Until the page reports a picture, the next one follows a second later.
                        if s.playing_at.is_none() {
                            s.next_repeat = Some(now + KEYFRAME_REPEAT);
                        }
                    }
                    s.info.waiting_keyframe = false;
                    s.info.frames_sent += 1;
                    s.media_bytes += f.data.len() as u64;
                    s.written.push_back((now, f.data.len()));
                    s.egress.on_write(ts90 as u32, now);
                }
                Err(e) => tracing::debug!("webrtc {}: write: {e}", s.info.id),
            }
            if drain(s, &mut self.net, now) && self.kf.request(now) {
                self.handle.request_keyframe();
            }
        }
    }

    fn housekeeping(&mut self, now: Instant) {
        // TCP connections: dead, never used by a session, or whose session is gone.
        let idle = self.cfg.idle_timeout;
        let stale: Vec<usize> = self
            .net
            .conns
            .iter()
            .filter(|(_, c)| {
                c.dead
                    || match &c.session {
                        None => now.duration_since(c.created) > idle,
                        Some(id) => match tunnel_id(id) {
                            Some(tid) => {
                                !self.tunnels.iter().any(|t| t.id == tid && t.end.is_none())
                            }
                            None => !self
                                .sessions
                                .iter()
                                .any(|s| &s.info.id == id && s.end.is_none()),
                        },
                    }
            })
            .map(|(k, _)| *k)
            .collect();
        for s in &mut self.sessions {
            if s.end.is_none() && now.duration_since(s.last_rx) > self.cfg.idle_timeout {
                s.end = Some(format!(
                    "no packet from viewer for {} s",
                    self.cfg.idle_timeout.as_secs()
                ));
            }
            if s.end.is_none() && !s.rtc.is_alive() {
                s.end = Some("connection closed".into());
            }
            // A keyframe needs its size / pacing rate to leave; that is not
            // falling behind.
            let drain = s
                .info
                .estimate_kbps
                .filter(|e| *e > 0.0)
                .map(|e| {
                    Duration::from_secs_f64(self.last_key_bytes as f64 * 8.0 / (e * 1000.0 * 1.1))
                })
                .unwrap_or_default()
                .min(MAX_KEYFRAME_DRAIN);
            if s.info.connected && s.egress.wait(now) > MAX_WAIT + drain {
                s.info.egress_stalls += 1;
                s.info.waiting_keyframe = true;
                s.egress.reset(now);
                tracing::debug!(
                    "webrtc {}: send side behind, skipping to next keyframe",
                    s.info.id
                );
            }
        }
        self.tunnel_housekeeping(now);
        let before = self.sessions.len();
        self.sessions.retain_mut(|s| match &s.end {
            Some(why) => {
                tracing::info!(
                    "webrtc {}: session ended: {why}; {}",
                    s.info.id,
                    s.summary(now)
                );
                if let (true, Some(m)) = (s.info.mic_on, &s.mic) {
                    m.set(&s.info.id, false);
                }
                s.rtc.disconnect();
                false
            }
            None => true,
        });
        if self.sessions.len() != before {
            tracing::info!("webrtc: {} session(s) left", self.sessions.len());
        }
        for k in stale {
            self.net.remove_conn(k);
        }
        if self.any_waiting() && self.kf.retry(now) {
            self.handle.request_keyframe();
        }
        if self.kf.take_due(now) {
            tracing::debug!("webrtc: keyframe request merged earlier and not answered; asking now");
            self.handle.request_keyframe();
        }
        self.repeat_keyframes(now);
        if now.duration_since(self.latency_logged) >= LATENCY_LOG_INTERVAL {
            self.log_latency(now);
        }
        if !self.sessions.iter().any(|s| s.mid.is_some()) {
            if let Some(p) = self.pump.take() {
                p.abort();
                tracing::info!("webrtc: last video session gone, releasing the video pipeline");
            }
        }
        self.update_audio();
    }

    /// One line with the delay of each stage we can see, so a run on the
    /// device measures instead of guessing.
    fn log_latency(&mut self, now: Instant) {
        self.latency_logged = now;
        let mut ms = std::mem::take(&mut self.written_ms);
        let connected = self.sessions.iter().any(|s| s.info.connected);
        if !connected {
            return;
        }
        let st = self.handle.stats();
        let (med, max) = median_max(&mut ms);
        let mut line = format!(
            "webrtc: delay over {} s: {} frames, capture to WebRTC median {med:.1} / max {max:.1} ms (encode {:.1} ms)",
            LATENCY_LOG_INTERVAL.as_secs(),
            ms.len(),
            st.encode_ms_avg,
        );
        for s in &mut self.sessions.iter_mut().filter(|s| s.info.connected) {
            if s.mid.is_none() {
                let i = &s.info;
                line.push_str(&format!(
                    "; {}: audio only, {:.0} kbps ({} packets), rtt {} ms",
                    &i.id[..8.min(i.id.len())],
                    i.audio_kbps,
                    i.audio_packets_sent,
                    i.rtt_ms.map_or("-".into(), |r| format!("{r:.0}")),
                ));
                continue;
            }
            let i = &s.info;
            let tally = Tally::of(i);
            let window = tally.since(s.logged);
            s.logged = tally;
            line.push_str(&format!(
                "; {}: {}{}, send queue max {:.0} ms, estimate {} kbps (usable {}{}, resets {}), sent {:.0} kbps (padding {:.0}), rtt {} ms, stalls {}",
                &i.id[..8.min(i.id.len())],
                window.describe(),
                if s.playing_at.is_some() { ", playing" } else { ", no picture reported" },
                s.send_wait_log_ms,
                i.estimate_kbps.map_or("-".into(), |e| format!("{e:.0}")),
                i.usable_kbps.map_or("-".into(), |e| format!("{e:.0}")),
                if i.app_limited { ", app-limited" } else { "" },
                i.bwe_resets,
                i.sent_kbps,
                i.padding_kbps,
                i.rtt_ms.map_or("-".into(), |r| format!("{r:.0}")),
                i.egress_stalls,
            ));
            s.send_wait_log_ms = 0.0;
            if s.hears() {
                line.push_str(&format!(
                    ", audio {:.0} kbps ({} packets)",
                    i.audio_kbps, i.audio_packets_sent
                ));
            }
        }
        if let Some(st) = self
            .cfg
            .audio
            .as_ref()
            .map(|a| a.status())
            .filter(|st| st.listeners > 0)
        {
            line.push_str(&format!(
                "; audio {}: capture to packet median {:.1} / max {:.1} ms, encode {:.0} us, peak {} dBFS, xruns {}",
                st.state,
                st.capture_to_packet_ms,
                st.capture_to_packet_max_ms,
                st.encode_us_avg,
                st.peak_dbfs.map_or("-".into(), |p| format!("{p:.0}")),
                st.xruns
            ));
        }
        tracing::info!("{line}");
    }

    /// Keyframes for sessions whose page has not reported a picture yet.
    fn repeat_keyframes(&mut self, now: Instant) {
        let max = self.cfg.first_frame_keyframes;
        if !self.sessions.iter().any(|s| s.repeat_due(now, max)) || !self.kf.retry(now) {
            return;
        }
        self.handle.request_keyframe();
        for s in self.sessions.iter_mut().filter(|s| s.repeat_due(now, max)) {
            s.info.keyframe_repeats += 1;
            s.next_repeat = Some(now + KEYFRAME_REPEAT);
            tracing::info!(
                "webrtc {}: no picture reported yet; keyframe repeated ({} of {max})",
                s.info.id,
                s.info.keyframe_repeats
            );
        }
    }

    fn viewer_event(&mut self, id: &str, event: ViewerEvent, now: Instant) -> ViewerReply {
        let Some(s) = self
            .sessions
            .iter_mut()
            .find(|s| s.info.id == id && s.end.is_none())
        else {
            return ViewerReply::NotFound;
        };
        match event {
            ViewerEvent::Playing => {
                s.info.playing = true;
                s.next_repeat = None;
                if s.playing_at.is_none() {
                    s.playing_at = Some(now);
                    let since = |t: Option<Instant>| {
                        t.map_or("-".into(), |t| {
                            format!("{} ms", now.saturating_duration_since(t).as_millis())
                        })
                    };
                    s.info.first_picture_ms = s
                        .connected_at
                        .map(|c| now.saturating_duration_since(c).as_millis() as u64);
                    tracing::info!(
                        "webrtc {}: page shows video: {} after the offer, {} after connect, {} after \
                         the first keyframe; {} keyframes sent ({} repeated)",
                        s.info.id,
                        since(Some(s.created)),
                        since(s.connected_at),
                        since(s.first_key_at),
                        s.info.keyframes_sent,
                        s.info.keyframe_repeats
                    );
                } else {
                    tracing::debug!("webrtc {}: page shows video again", s.info.id);
                }
            }
            ViewerEvent::Audio(on) => {
                if s.info.audio_on != on {
                    tracing::info!(
                        "webrtc {}: sound {}{}",
                        s.info.id,
                        if on { "on" } else { "off" },
                        if s.audio_pt.is_none() {
                            " (no audio section)"
                        } else {
                            ""
                        }
                    );
                }
                s.info.audio_on = on;
                self.update_audio();
            }
            ViewerEvent::Mic(on) => {
                // A session that cannot carry a microphone never takes it from the one that
                // holds it.
                let refused = if !on {
                    None
                } else if s.mic.is_none() {
                    Some("this device has no microphone router".to_owned())
                } else if !mic_capable(s) {
                    Some(
                        "this connection has no audio section the microphone can be sent on \
                         (none, or receive-only): reconnect"
                            .to_owned(),
                    )
                } else {
                    None
                };
                if let Some(why) = refused {
                    tracing::info!("webrtc {}: microphone on refused: {why}", s.info.id);
                    return ViewerReply::Refused(why);
                }
                if s.info.mic_on != on {
                    tracing::info!(
                        "webrtc {}: microphone {}",
                        s.info.id,
                        if on { "on" } else { "off" }
                    );
                }
                s.info.mic_on = on;
                if let Some(m) = &s.mic {
                    m.set(&s.info.id, on);
                }
            }
            ViewerEvent::Keyframe => {
                s.info.page_keyframe_requests += 1;
                s.info.playing = false;
                tracing::info!(
                    "webrtc {}: page asks for a keyframe (no picture shown), {} frames ({} key) sent so far",
                    s.info.id,
                    s.info.frames_sent,
                    s.info.keyframes_sent
                );
                if self.kf.request(now) {
                    self.handle.request_keyframe();
                }
            }
        }
        ViewerReply::Done
    }

    fn ensure_pump(&mut self) {
        if self.pump.as_ref().is_some_and(|p| !p.is_finished()) {
            return;
        }
        // Drop frames left over from an earlier run.
        while self.frx.try_recv().is_ok() {}
        self.pump = Some(self.rt.spawn(pump(
            self.pipeline.clone(),
            self.ftx.clone(),
            self.waker.clone(),
        )));
    }

    /// The socket for `ip`, bound if new; a failure is warned about once per address.
    fn bind(&mut self, ip: IpAddr) -> Option<SocketAddr> {
        match self.net.ensure(ip) {
            Ok(addr) => {
                self.bind_failed.remove(&ip);
                Some(addr)
            }
            Err(e) => {
                if self.bind_failed.insert(ip) {
                    tracing::warn!("webrtc: cannot bind {ip} port {}: {e}", self.net.port);
                } else {
                    tracing::debug!("webrtc: cannot bind {ip} port {}: {e}", self.net.port);
                }
                None
            }
        }
    }

    /// Match the UDP sockets to the addresses now: bind each new address, and
    /// (unless `webrtc.addresses` fixes the list) close the sockets of addresses
    /// that are gone. Sockets of the other addresses, and the sessions and
    /// tunnels on them, are untouched. Runs at start and every
    /// `EngineConfig::rescan`; offers bind new addresses at once too.
    fn sync_addresses(&mut self) {
        self.addresses_synced = Instant::now();
        let want = candidate_ips(&self.cfg);
        for &ip in &want {
            self.bind(ip);
        }
        self.bind_failed.retain(|ip| want.contains(ip));
        if !self.cfg.addresses.is_empty() {
            return;
        }
        let gone: Vec<SocketAddr> = self
            .net
            .by_addr
            .keys()
            .filter(|a| !want.contains(&a.ip()))
            .copied()
            .collect();
        for a in gone {
            self.net.release(a);
        }
    }

    fn shutdown(&mut self) {
        let now = Instant::now();
        for t in &mut self.tunnels {
            let _ = t.rtc.close();
            let net = &mut self.net;
            t.drain(&mut |p, f, to, d| net.send(p, f, to, d));
            t.finish("server shutting down");
        }
        self.tunnels.clear();
        for s in &mut self.sessions {
            let _ = s.rtc.close();
            drain(s, &mut self.net, now);
        }
        self.sessions.clear();
        if let Some(p) = self.pump.take() {
            p.abort();
        }
        if let Some(p) = self.audio_pump.take() {
            p.abort();
        }
    }
}

/// The session's audio section can carry the page's microphone: it has Opus and receives
/// (the page offered it sendrecv).
fn mic_capable(s: &Session) -> bool {
    s.audio_pt.is_some()
        && s.audio_mid
            .and_then(|mid| s.rtc.media(mid))
            .is_some_and(|m| m.direction().is_receiving())
}

/// The id a TCP connection records for a tunnel (video session ids are hex).
fn tunnel_key(id: u64) -> String {
    format!("tunnel-{id}")
}

fn tunnel_id(key: &str) -> Option<u64> {
    key.strip_prefix("tunnel-")?.parse().ok()
}

impl Engine {
    fn deliver_tunnel(&mut self, id: u64, input: Input<'_>, len: usize, now: Instant) {
        let Some(t) = self.tunnels.iter_mut().find(|t| t.id == id) else {
            return;
        };
        t.last_rx = now;
        t.traffic().rx(len);
        if let Err(e) = t.rtc.handle_input(input) {
            tracing::debug!("remote: tunnel {id}: input: {e}");
        }
        let net = &mut self.net;
        t.drain(&mut |p, f, to, d| net.send(p, f, to, d));
    }

    /// A packet no session or tunnel accepts: a dial-in to admit, a STUN
    /// response for the raw seam, or nothing (dropped, never answered).
    fn unclaimed(
        &mut self,
        proto: Protocol,
        source: SocketAddr,
        destination: SocketAddr,
        data: &[u8],
        conn: Option<usize>,
        now: Instant,
    ) {
        match tunnel::classify(self.hook.as_mut().map(|h| &mut h.gate), data, source, now) {
            Unclaimed::Drop => {
                tracing::trace!("webrtc: no session for {proto:?} packet from {source}");
            }
            Unclaimed::StunResponse => {
                if proto == Protocol::Udp {
                    self.raw_response(source, destination, data);
                }
            }
            Unclaimed::Dial(d) => self.admit(d, proto, source, destination, data, conn, now),
        }
    }

    /// Hand a STUN response to the raw seam; dropped when nobody listens or
    /// its queue is full.
    fn raw_response(&mut self, source: SocketAddr, destination: SocketAddr, data: &[u8]) {
        if let Some((tx, _)) = &self.raw {
            let _ = tx.try_send(RawDatagram {
                local: destination,
                remote: source,
                data: data.to_vec(),
            });
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn admit(
        &mut self,
        d: crate::remote::dial::Dial,
        proto: Protocol,
        source: SocketAddr,
        destination: SocketAddr,
        data: &[u8],
        conn: Option<usize>,
        now: Instant,
    ) {
        let Some(hook) = self.hook.as_mut() else {
            return;
        };
        let Some(queue) = hook.queue(d.kind) else {
            return; // the gate admits only kinds with a queue; a race with a switch-off
        };
        if queue.capacity() == 0 {
            hook.gate.dropped(crate::remote::dial::Drop::Busy);
            return;
        }
        match tunnel::admit(&self.tunnels, &hook.limits, d.kind) {
            tunnel::Admit::Yes => {}
            tunnel::Admit::Evict(old) => {
                if let Some(t) = self.tunnels.iter_mut().find(|t| t.id == old) {
                    match t.kind {
                        crate::remote::dial::Kind::Browser => tracing::info!(
                            "remote: tunnel {old} (not logged in) closed for a newer dial-in"
                        ),
                        crate::remote::dial::Kind::Helper => tracing::info!(
                            "link: helper tunnel {old} closed for a newer helper dial"
                        ),
                    }
                    let _ = t.rtc.close();
                    let net = &mut self.net;
                    t.drain(&mut |p, f, to, d| net.send(p, f, to, d));
                    t.end = Some("replaced by a newer dial-in".into());
                }
            }
            tunnel::Admit::No => {
                hook.gate.dropped(crate::remote::dial::Drop::Busy);
                return;
            }
        }
        let id = self.next_tunnel;
        self.next_tunnel += 1;
        let made = tunnel::create(
            hook,
            tunnel::NewTunnel {
                id,
                dial: &d,
                proto,
                source,
                destination,
                now,
                tx: self.side_tx.clone(),
                waker: self.waker.clone(),
            },
        );
        let (t, conn_handle) = match made {
            Ok(v) => v,
            Err(e) => {
                tracing::warn!("remote: cannot make a tunnel for {source}: {e}");
                return;
            }
        };
        let queue = hook.queue(d.kind).expect("checked above");
        if queue.try_send(conn_handle).is_err() {
            hook.gate.dropped(crate::remote::dial::Drop::Busy);
            return;
        }
        hook.gate.commit(&d, now);
        tracing::info!(
            "{}: dial-in from {source} over {} accepted as tunnel {id}{}",
            t.log_name(),
            if proto == Protocol::Tcp { "tcp" } else { "udp" },
            match (d.kind, d.time_unchecked) {
                (crate::remote::dial::Kind::Helper, _) => " (a helper: dial time not checked)",
                (_, true) => " (clock not synchronised: time not checked)",
                _ => "",
            }
        );
        self.tunnels.push(t);
        if let Some(c) = conn.and_then(|k| self.net.conns.get_mut(&k)) {
            c.session = Some(tunnel_key(id));
        }
        let Ok(contents) = data.try_into() else {
            return;
        };
        let input = Input::Receive(
            now,
            Receive {
                proto,
                source,
                destination,
                contents,
            },
        );
        self.deliver_tunnel(id, input, data.len(), now);
    }

    fn side(&mut self, s: Side) {
        match s {
            Side::TunnelSend {
                id,
                stream,
                binary,
                data,
            } => {
                if let Some(t) = self.tunnels.iter_mut().find(|t| t.id == id) {
                    t.queue(stream, binary, data);
                    let net = &mut self.net;
                    t.drain(&mut |p, f, to, d| net.send(p, f, to, d));
                }
            }
            Side::TunnelCamera { id, seq, data, bps } => {
                if let Some(t) = self.tunnels.iter_mut().find(|t| t.id == id) {
                    t.queue_camera(seq, data, bps);
                    let net = &mut self.net;
                    t.drain(&mut |p, f, to, d| net.send(p, f, to, d));
                }
            }
            Side::TunnelBulk { id, data } => {
                if let Some(t) = self.tunnels.iter_mut().find(|t| t.id == id) {
                    t.queue_bulk(data);
                    let net = &mut self.net;
                    t.drain(&mut |p, f, to, d| net.send(p, f, to, d));
                }
            }
            Side::TunnelMedia { id, stream, data } => {
                if let Some(t) = self.tunnels.iter_mut().find(|t| t.id == id) {
                    t.queue_media(stream, data);
                    let net = &mut self.net;
                    t.drain(&mut |p, f, to, d| net.send(p, f, to, d));
                }
            }
            Side::TunnelFrame {
                id,
                seq,
                head,
                body,
            } => {
                if let Some(t) = self.tunnels.iter_mut().find(|t| t.id == id) {
                    t.queue_frame(seq, head, body);
                    let net = &mut self.net;
                    t.drain(&mut |p, f, to, d| net.send(p, f, to, d));
                }
            }
            Side::TunnelClose { id } => {
                if let Some(t) = self.tunnels.iter_mut().find(|t| t.id == id) {
                    let _ = t.rtc.close();
                    let net = &mut self.net;
                    t.drain(&mut |p, f, to, d| net.send(p, f, to, d));
                    t.end.get_or_insert_with(|| "closed by the server".into());
                }
            }
            Side::TunnelAuth { id, yes } => {
                if let Some(t) = self.tunnels.iter_mut().find(|t| t.id == id) {
                    t.authed = yes;
                }
            }
            Side::RawSend { from, to, data } => {
                if let Some((_, pending)) = &self.raw {
                    let _ = pending.try_update(Ordering::AcqRel, Ordering::Acquire, |v| {
                        Some(v.saturating_sub(1))
                    });
                }
                let ip = from.or_else(|| tunnel::route_source(to));
                let local =
                    ip.and_then(|ip| self.net.by_addr.keys().find(|a| a.ip() == ip).copied());
                // Fall back to any socket of the same family.
                let local = local.or_else(|| {
                    self.net
                        .by_addr
                        .keys()
                        .find(|a| a.is_ipv4() == to.is_ipv4() && !a.ip().is_loopback())
                        .copied()
                });
                match local {
                    Some(l) => self.net.send_udp(l, to, &data),
                    None => tracing::debug!("webrtc: raw send to {to}: no socket"),
                }
            }
        }
    }

    fn tunnel_housekeeping(&mut self, now: Instant) {
        for t in &mut self.tunnels {
            if t.end.is_none() && t.close_by.is_some_and(|c| now >= c) {
                let _ = t.rtc.close();
                let net = &mut self.net;
                t.drain(&mut |p, f, to, d| net.send(p, f, to, d));
                t.end = Some("remote access turned off".into());
            }
            if t.end.is_none() {
                if let Some(why) = t.expired(now) {
                    t.end = Some(why);
                }
            }
        }
        self.tunnels.retain_mut(|t| match t.end.take() {
            Some(why) => {
                tracing::info!(
                    "{}: tunnel {} from {} ended after {:.1} s: {why}; {}",
                    t.log_name(),
                    t.id,
                    t.peer,
                    now.saturating_duration_since(t.created).as_secs_f64(),
                    t.traffic().summary()
                );
                t.finish(&why);
                false
            }
            None => true,
        });
        if now.saturating_duration_since(self.drops_logged) >= Duration::from_secs(60) {
            self.drops_logged = now;
            if let Some(h) = &mut self.hook {
                tunnel::log_drops(&mut h.gate);
            }
        }
    }
}

/// Minimum and desired rate for str0m's estimator: `webrtc.bwe_min_kbps`
/// (at most the cap) and the cap, which str0m probes toward. str0m pads up
/// to the minimum while media is below it, so the acknowledged rate that its
/// estimator multiplies by 0.85 on a delay spike is not the near-zero rate of
/// a still screen (on the device the estimate, and the pacer with it, fell
/// to ~41 kbit/s that way). Off by default: it costs idle traffic (the
/// still-picture test measured about 650 instead of 140 kbit/s with 300) and
/// its benefit is not measured on a device yet.
pub(super) fn bwe_rates(cap_kbps: u32, min_kbps: u32) -> (Bitrate, Bitrate) {
    (
        Bitrate::kbps(u64::from(min_kbps.min(cap_kbps))),
        Bitrate::kbps(u64::from(cap_kbps)),
    )
}

/// Median and maximum, 0 when empty. Sorts `v`.
fn median_max(v: &mut [f32]) -> (f32, f32) {
    v.sort_by(f32::total_cmp);
    (
        v.get(v.len() / 2).copied().unwrap_or(0.0),
        v.last().copied().unwrap_or(0.0),
    )
}

/// Log once per session when the stream's H.264 level is above the level
/// the viewer offered.
fn warn_level(s: &mut Session, level_idc: Option<u8>) {
    let (Some(level), Some(plid)) = (level_idc, s.info.offered_profile_level_id.as_deref()) else {
        return;
    };
    s.level_warned = true;
    let offered = u32::from_str_radix(plid, 16).map(|v| (v & 0xff) as u8);
    if let Ok(offered) = offered {
        if level > offered {
            tracing::info!(
                "webrtc {}: stream is H.264 level {}.{}, viewer offered {}.{} ({plid}); sending anyway",
                s.info.id,
                level / 10,
                level % 10,
                offered / 10,
                offered % 10
            );
        }
    }
}

#[cfg(test)]
mod unit {
    use super::*;

    #[test]
    fn tally_counts_the_window() {
        let mut i = SessionInfo {
            frames_sent: 300,
            keyframes_sent: 2,
            plis: 1,
            nacks: 4,
            rtx_packets: 6,
            ..Default::default()
        };
        let before = Tally::of(&i);
        i.frames_sent = 330;
        i.keyframes_sent = 3;
        i.firs = 1;
        let w = Tally::of(&i).since(before);
        assert_eq!(
            w.describe(),
            "30 frames (1 key), PLI 0, FIR 1, NACK 0, rtx 0"
        );
    }

    #[test]
    fn candidate_types_from_the_offer() {
        let sdp = "v=0\r\na=candidate:1 1 udp 2122260223 192.168.1.20 54321 typ host generation 0\r\n\
                   a=candidate:2 1 udp 1686052607 203.0.113.9 40000 typ srflx raddr 192.168.1.20 rport 54321\r\n\
                   a=candidate:3 1 udp 2122260223 abcd.local 5000 typ host\r\n";
        let c = sdp_candidates(sdp);
        assert_eq!(c.len(), 2, "mDNS names are not addresses");
        assert_eq!(c[&"192.168.1.20:54321".parse().unwrap()], "host");
        assert_eq!(c[&"203.0.113.9:40000".parse().unwrap()], "srflx");
    }
}
