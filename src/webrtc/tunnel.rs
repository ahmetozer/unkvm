// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Ahmet OZER

//! Remote dial-in tunnels on the engine's sockets (docs/remote.md).
//!
//! A packet that no video session and no tunnel accepts comes here. A STUN
//! binding request whose USERNAME passes the gate (`remote::dial`) becomes a
//! tunnel: an ICE-lite `Rtc` with the ICE credentials from the username, the
//! derived DTLS certificate, the browser's fingerprint (str0m checks the
//! browser's certificate against it) and two negotiated data channels. A STUN
//! response goes to the raw seam (NAT discovery); everything else is dropped
//! without a reply.
//!
//! The engine thread owns the `Rtc`s; the tunnel's application side (a tokio
//! task, `remote::service`) gets [`TunnelEvent`]s and writes through
//! [`TunnelOut`]. Both directions are bounded: inbound by bytes not yet taken
//! by the application, outbound by bytes queued here plus str0m's SCTP buffer.

use crate::remote::dial::{Dial, Gate, Kind};
use crate::remote::sdp;
use std::collections::VecDeque;
use std::net::{IpAddr, SocketAddr};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};
use str0m::change::SdpOffer;
use str0m::channel::{ChannelConfig, ChannelId};
use str0m::net::{Protocol, TcpType};
use str0m::{Candidate, Event, IceConnectionState, IceCreds, Output, Rtc, RtcConfig};
use tokio::sync::Notify;

/// Negotiated data channel ids (SCTP stream ids), the same on both sides.
pub const STREAM_API: u16 = 1;
pub const STREAM_CONTROL: u16 = 2;
/// MJPEG pictures (unordered, reliable), in chunks (`remote::chunk`).
pub const STREAM_MJPEG: u16 = 3;
/// The viewer's camera (docs/camera.md), browser to device: frame messages in chunks
/// (`remote::chunk`), and the device's JSON answers; ordered and reliable.
pub const STREAM_CAMERA: u16 = 4;
/// A helper's tunnel (docs/link.md): `link` JSON messages, both ways.
pub const STREAM_LINK: u16 = 1;
/// A helper's tunnel: the control protocol, primary to helper.
pub const STREAM_LINK_CONTROL: u16 = 2;
/// A helper's tunnel: the viewer's microphone (Opus, `crate::mic::encode`), primary to
/// helper; unordered and never retransmitted (a late packet is useless).
pub const STREAM_LINK_MIC: u16 = 3;
/// A helper's tunnel: the viewer's camera, primary to helper (docs/camera.md): frame messages
/// in chunks, ordered and reliable, newest frame first ([`TunnelOut::send_camera`]).
pub const STREAM_LINK_CAMERA: u16 = 4;
/// A helper's tunnel: virtual media requests (docs/virtual-media.md "Over the link"), both
/// ways, ordered and reliable; the primary's side moves into SCTP only what [`BULK_WINDOW`]
/// allows ([`TunnelOut::send_bulk`]).
pub const STREAM_LINK_MEDIA: u16 = 5;
/// Bulk data (a helper's `media` channel, image uploads): messages move into SCTP only while
/// nothing else waits and the channel holds less than this, so a key press waits behind at
/// most this much of an upload (as [`CAMERA_WINDOW`] for pictures). Throughput is about this
/// much per round trip: 5 MB/s at the 6 ms measured phone to Pi Zero.
pub const BULK_WINDOW: usize = 32 * 1024;
/// Camera frames: chunks move into SCTP only while nothing else waits and the channel holds
/// less than this (sent and not yet acknowledged, or not yet sent), so a key press or a
/// microphone packet never waits behind more than this plus one chunk of a picture: SCTP sends
/// the ordered streams first come, first served (about 40 ms at 500 kB/s; measured 6 ms round
/// trip phone to Pi Zero, so this still carries 2.5 MB/s).
pub const CAMERA_WINDOW: usize = 16 * 1024;
/// Camera frames go into SCTP in chunks of this size (the reassembler takes any size): a
/// smaller step past the window than the 16 KiB of the `mjpeg` channel.
pub const CAMERA_CHUNK: usize = 4 * 1024;

/// MJPEG: chunks move into SCTP while the channel holds less than this
/// (sent and not yet acknowledged by the browser, or not yet sent). Bounds
/// the throughput to about this much per round trip, and how long `api` and
/// `control` messages wait behind pictures.
pub const MJPEG_PUMP_WINDOW: usize = 128 * 1024;
/// MJPEG: the application side hands over the next picture only while the
/// backlog (bytes of held pictures not yet in SCTP plus the channel's
/// buffered amount) is at most this; otherwise it skips pictures at the
/// source and later sends the newest.
pub const MJPEG_LOW_WATER: usize = 64 * 1024;
/// MJPEG: messages the engine holds per tunnel at most (the application
/// side's ack window keeps it at 4); more are refused.
pub const MJPEG_HELD: usize = 8;
/// Real-time media (a helper's `mic` channel): bytes the channel may hold in SCTP (written and
/// not yet acknowledged or abandoned). SCTP sends unordered chunks before ordered ones, so this
/// is also the most audio that can go out ahead of keyboard and mouse after a stall; about
/// 0.4 s of 60 kbit/s Opus, several round trips of a slow Wi-Fi link.
pub const MEDIA_WINDOW: usize = 3 * 1024;
/// Real-time media held by the engine while the channel is at [`MEDIA_WINDOW`]; beyond this the
/// oldest packets are dropped (old audio is worth less than new) and counted.
pub const MEDIA_HELD: usize = 1024;
/// SCTP send buffer of a tunnel (str0m's default is 128 KiB, shared by every
/// channel): room for the MJPEG window plus `api` and `control`.
pub const SCTP_BUFFER: usize = 512 * 1024;

/// Limits for a Pi Zero 2 W.
#[derive(Debug, Clone)]
pub struct TunnelLimits {
    /// Tunnels at once (any state).
    pub max_tunnels: usize,
    /// Tunnels whose channels are not open yet.
    pub max_pending: usize,
    /// From the first STUN request to the channels' opening.
    pub handshake_timeout: Duration,
    /// No packet from the browser for this long ends the tunnel (browsers
    /// send an ICE consent check every ~5 s).
    pub idle_timeout: Duration,
    /// Received bytes not yet taken by the application side.
    pub inbound_max: usize,
    /// The application's writes wait while this much is queued.
    pub outbound_high: usize,
    /// Event queue to the application side, in messages.
    pub events: usize,
    /// Helper tunnels at once (a slot of their own, beside `max_tunnels`).
    pub max_helpers: usize,
    /// No packet from a helper for this long ends its tunnel (it pings 4 times a second).
    pub helper_idle: Duration,
}

impl Default for TunnelLimits {
    fn default() -> Self {
        Self {
            max_tunnels: 2,
            max_pending: 2,
            handshake_timeout: Duration::from_secs(10),
            idle_timeout: Duration::from_secs(15),
            inbound_max: 1 << 20,
            outbound_high: 256 * 1024,
            events: 256,
            max_helpers: 1,
            helper_idle: Duration::from_secs(3),
        }
    }
}

/// Everything the engine needs to admit dial-ins.
pub struct TunnelHook {
    pub gate: Gate,
    pub dtls: str0m::config::DtlsCert,
    /// New browser tunnels go here (the remote service's accept queue); `None` while remote
    /// access is off (the gate then drops browser dials).
    pub accept: Option<tokio::sync::mpsc::Sender<TunnelConn>>,
    /// New helper tunnels go here (the link service, docs/link.md); `None` without
    /// `link.accept`.
    pub helpers: Option<tokio::sync::mpsc::Sender<TunnelConn>>,
    pub limits: TunnelLimits,
}

impl TunnelHook {
    /// The accept queue for a kind of dial.
    pub(super) fn queue(&self, kind: Kind) -> Option<&tokio::sync::mpsc::Sender<TunnelConn>> {
        match kind {
            Kind::Browser => self.accept.as_ref(),
            Kind::Helper => self.helpers.as_ref(),
        }
    }
}

/// From the engine to the tunnel's application side.
#[derive(Debug)]
pub enum TunnelEvent {
    /// A data channel is open.
    Open(u16),
    Data {
        stream: u16,
        /// Binary (true) or text message.
        binary: bool,
        data: Vec<u8>,
    },
    /// The tunnel ended; nothing follows.
    Closed(String),
}

/// A new tunnel, handed to the application side.
pub struct TunnelConn {
    pub id: u64,
    pub kind: Kind,
    /// The browser's address of the first request (the login limiter's key).
    pub peer: SocketAddr,
    pub tcp: bool,
    pub events: tokio::sync::mpsc::Receiver<TunnelEvent>,
    pub out: TunnelOut,
}

/// Requests from tunnel handles and the raw seam to the engine thread (a
/// channel of their own: holding one does not keep the engine alive).
#[allow(dead_code)] // RawSend: used once src/nat/ opens the raw seam
pub(super) enum Side {
    TunnelSend {
        id: u64,
        stream: u16,
        binary: bool,
        data: Vec<u8>,
    },
    /// An MJPEG message (`head` ++ `body`), chunked by the engine.
    TunnelFrame {
        id: u64,
        seq: u32,
        head: Vec<u8>,
        body: bytes::Bytes,
    },
    /// A camera frame ([`TunnelOut::send_camera`]).
    TunnelCamera {
        id: u64,
        seq: u32,
        data: bytes::Bytes,
        /// Pace: bytes a second (0: no limit).
        bps: u64,
    },
    /// Bulk data ([`TunnelOut::send_bulk`]).
    TunnelBulk {
        id: u64,
        data: Vec<u8>,
    },
    /// Real-time media ([`TunnelOut::send_media`]).
    TunnelMedia {
        id: u64,
        stream: u16,
        data: Vec<u8>,
    },
    TunnelClose {
        id: u64,
    },
    TunnelAuth {
        id: u64,
        yes: bool,
    },
    RawSend {
        from: Option<IpAddr>,
        to: SocketAddr,
        data: Vec<u8>,
    },
}

/// Flow-control state shared between the engine and the application side.
#[derive(Default)]
pub struct Pressure {
    /// Queued in the engine plus buffered in SCTP.
    pub outbound: AtomicUsize,
    /// Delivered as events and not yet [`TunnelOut::consumed`].
    pub inbound: AtomicUsize,
    pub closed: AtomicBool,
    pub notify: Notify,
    /// MJPEG: bytes of held pictures not yet in SCTP plus the channel's buffered amount.
    pub mjpeg_backlog: AtomicUsize,
    /// MJPEG: signalled (one permit) when the backlog falls to [`MJPEG_LOW_WATER`]
    /// or the tunnel closes.
    pub mjpeg_room: Notify,
    /// MJPEG messages refused because [`MJPEG_HELD`] were held already.
    pub mjpeg_refused: AtomicUsize,
    /// Real-time media: bytes held by the engine plus the channel's buffered amount.
    pub media_backlog: AtomicUsize,
    /// Real-time media packets dropped to keep the backlog within [`MEDIA_WINDOW`] +
    /// [`MEDIA_HELD`].
    pub media_dropped: AtomicU64,
    /// Camera: bytes of held frames not yet in SCTP plus the channel's buffered amount.
    pub camera_backlog: AtomicUsize,
    /// Camera frames replaced by a newer one before they went out whole.
    pub camera_dropped: AtomicU64,
    /// Bulk data: bytes held by the engine plus the channel's buffered amount.
    pub bulk_backlog: AtomicUsize,
    /// Datagrams and bytes both ways (for the log line when the tunnel ends).
    pub traffic: Traffic,
}

/// Datagrams and bytes of a tunnel or a dial, both ways, when they last came, and failed
/// sends by errno: tells "no UDP at all" from "UDP, but no SCTP data" when a link is lost.
#[derive(Debug)]
pub struct Traffic {
    epoch: Instant,
    pub rx_pkts: AtomicU64,
    pub rx_bytes: AtomicU64,
    pub tx_pkts: AtomicU64,
    pub tx_bytes: AtomicU64,
    /// Milliseconds after `epoch` (plus one; 0: never) of the last datagram received and the
    /// last channel message received.
    last_rx: AtomicU64,
    last_data: AtomicU64,
    /// Failed sends by errno (0: no errno).
    send_errors: std::sync::Mutex<std::collections::BTreeMap<i32, u64>>,
}

impl Default for Traffic {
    fn default() -> Self {
        Self {
            epoch: Instant::now(),
            rx_pkts: AtomicU64::new(0),
            rx_bytes: AtomicU64::new(0),
            tx_pkts: AtomicU64::new(0),
            tx_bytes: AtomicU64::new(0),
            last_rx: AtomicU64::new(0),
            last_data: AtomicU64::new(0),
            send_errors: Default::default(),
        }
    }
}

/// A short name for the errnos a UDP send gives.
pub fn errno_name(e: i32) -> String {
    match e {
        libc::EAGAIN => "EAGAIN".into(),
        libc::ENOBUFS => "ENOBUFS".into(),
        libc::ENOMEM => "ENOMEM".into(),
        libc::ENETUNREACH => "ENETUNREACH".into(),
        libc::EHOSTUNREACH => "EHOSTUNREACH".into(),
        libc::ENETDOWN => "ENETDOWN".into(),
        libc::ECONNREFUSED => "ECONNREFUSED".into(),
        libc::EADDRNOTAVAIL => "EADDRNOTAVAIL".into(),
        libc::EPERM => "EPERM".into(),
        libc::EACCES => "EACCES".into(),
        libc::EMSGSIZE => "EMSGSIZE".into(),
        libc::EINVAL => "EINVAL".into(),
        0 => "no errno".into(),
        n => format!("errno {n}"),
    }
}

/// `EAGAIN 3, ENETUNREACH 1`.
pub fn errno_counts(m: &std::collections::BTreeMap<i32, u64>) -> String {
    m.iter()
        .map(|(e, n)| format!("{} {n}", errno_name(*e)))
        .collect::<Vec<_>>()
        .join(", ")
}

impl Traffic {
    fn stamp(&self) -> u64 {
        self.epoch.elapsed().as_millis() as u64 + 1
    }
    /// A datagram of `n` bytes came in.
    pub fn rx(&self, n: usize) {
        self.rx_pkts.fetch_add(1, Ordering::Relaxed);
        self.rx_bytes.fetch_add(n as u64, Ordering::Relaxed);
        self.last_rx.store(self.stamp(), Ordering::Relaxed);
    }
    /// A datagram of `n` bytes went out.
    pub fn tx(&self, n: usize) {
        self.tx_pkts.fetch_add(1, Ordering::Relaxed);
        self.tx_bytes.fetch_add(n as u64, Ordering::Relaxed);
    }
    /// A channel message came in (SCTP data got through).
    pub fn data(&self) {
        self.last_data.store(self.stamp(), Ordering::Relaxed);
    }
    /// A send failed with `errno` (0: none).
    pub fn send_error(&self, errno: i32) {
        *self
            .send_errors
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .entry(errno)
            .or_default() += 1;
    }
    pub fn send_errors(&self) -> std::collections::BTreeMap<i32, u64> {
        self.send_errors
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }
    /// One line for the log: `udp in 812 datagrams / 95321 B (last 3.2 s ago), out 1630 /
    /// 210334 B; channel data last 3.4 s ago; send errors: ENOBUFS 4`.
    pub fn summary(&self) -> String {
        let now = self.stamp();
        let ago = |t: u64| {
            if t == 0 {
                "never".to_owned()
            } else {
                format!("{:.1} s ago", now.saturating_sub(t) as f64 / 1000.0)
            }
        };
        let errs = self.send_errors();
        format!(
            "udp in {} datagrams / {} B (last {}), out {} / {} B; channel data last {}{}",
            self.rx_pkts.load(Ordering::Relaxed),
            self.rx_bytes.load(Ordering::Relaxed),
            ago(self.last_rx.load(Ordering::Relaxed)),
            self.tx_pkts.load(Ordering::Relaxed),
            self.tx_bytes.load(Ordering::Relaxed),
            ago(self.last_data.load(Ordering::Relaxed)),
            if errs.is_empty() {
                String::new()
            } else {
                format!("; send errors: {}", errno_counts(&errs))
            }
        )
    }
}

impl Pressure {
    /// The MJPEG channel can take a picture now (or the tunnel is gone, which the next send reports).
    pub fn mjpeg_has_room(&self) -> bool {
        self.closed.load(Ordering::Acquire)
            || self.mjpeg_backlog.load(Ordering::Acquire) <= MJPEG_LOW_WATER
    }
}

/// The application side's handle for writing to and closing a tunnel.
#[derive(Clone)]
pub struct TunnelOut {
    pub(super) id: u64,
    pub(super) tx: mpsc::Sender<Side>,
    pub(super) waker: Arc<mio::Waker>,
    pub(super) pressure: Arc<Pressure>,
    pub(super) high: usize,
}

impl TunnelOut {
    fn cmd(&self, c: Side) -> bool {
        self.tx.send(c).is_ok() && self.waker.wake().is_ok()
    }

    /// The tunnel's id (as in the engine's log lines and snapshot).
    pub fn id(&self) -> u64 {
        self.id
    }

    /// Send one message on a channel. Waits while too much is queued; false
    /// once the tunnel is gone.
    pub async fn send(&self, stream: u16, binary: bool, data: Vec<u8>) -> bool {
        let p = &self.pressure;
        loop {
            let n = p.notify.notified();
            tokio::pin!(n);
            n.as_mut().enable();
            if p.closed.load(Ordering::Acquire) {
                return false;
            }
            if p.outbound.load(Ordering::Acquire) <= self.high {
                break;
            }
            n.await;
        }
        p.outbound.fetch_add(data.len(), Ordering::AcqRel);
        self.cmd(Side::TunnelSend {
            id: self.id,
            stream,
            binary,
            data,
        })
    }

    /// Send one packet of real-time media (a helper's microphone) on its unreliable channel.
    /// Never waits, and never holds up the other channels: the engine keeps at most
    /// [`MEDIA_WINDOW`] of it in SCTP and [`MEDIA_HELD`] waiting, dropping the oldest beyond
    /// that ([`Pressure::media_dropped`]). False once the tunnel is gone.
    pub fn send_media(&self, stream: u16, data: Vec<u8>) -> bool {
        if self.pressure.closed.load(Ordering::Acquire) {
            return false;
        }
        self.cmd(Side::TunnelMedia {
            id: self.id,
            stream,
            data,
        })
    }

    /// Send a camera frame message (helper tunnels). Never waits: the engine holds the frame
    /// being sent and the next one; a newer frame replaces the next, or the one being sent if
    /// none of it went out yet ([`Pressure::camera_dropped`]). Its chunks go into SCTP at most
    /// at `bps` bytes a second (0: no limit), so a key never waits behind a burst of picture in
    /// the network's queues either. False once the tunnel is gone.
    pub fn send_camera(&self, seq: u32, data: bytes::Bytes, bps: u64) -> bool {
        if self.pressure.closed.load(Ordering::Acquire) {
            return false;
        }
        self.cmd(Side::TunnelCamera {
            id: self.id,
            seq,
            data,
            bps,
        })
    }

    /// Send one message of bulk data (a helper tunnel's `media` channel). Never waits and is
    /// never refused while the tunnel is up: the caller bounds what it hands over (the media
    /// forwarder's credit window); the engine moves it into SCTP only while nothing else waits
    /// and the channel holds less than [`BULK_WINDOW`]. False once the tunnel is gone.
    pub fn send_bulk(&self, data: Vec<u8>) -> bool {
        if self.pressure.closed.load(Ordering::Acquire) {
            return false;
        }
        self.pressure
            .bulk_backlog
            .fetch_add(data.len(), Ordering::AcqRel);
        self.cmd(Side::TunnelBulk { id: self.id, data })
    }

    /// Hand an MJPEG message (`head` ++ `body`) to the engine, which cuts it
    /// into chunks. Never waits: the caller checks [`Pressure::mjpeg_has_room`]
    /// first. The picture is shared, not copied. False once the tunnel is gone.
    pub fn send_frame(&self, seq: u32, head: Vec<u8>, body: bytes::Bytes) -> bool {
        let p = &self.pressure;
        if p.closed.load(Ordering::Acquire) {
            return false;
        }
        p.mjpeg_backlog
            .fetch_add(head.len() + body.len(), Ordering::AcqRel);
        self.cmd(Side::TunnelFrame {
            id: self.id,
            seq,
            head,
            body,
        })
    }

    /// Flow-control state (MJPEG backpressure).
    pub fn pressure(&self) -> &Arc<Pressure> {
        &self.pressure
    }

    /// The application took `n` bytes of received data.
    pub fn consumed(&self, n: usize) {
        let _ = self
            .pressure
            .inbound
            .try_update(Ordering::AcqRel, Ordering::Acquire, |v| {
                Some(v.saturating_sub(n))
            });
    }

    /// Mark the tunnel logged in (it is then not evicted for a newer dial).
    pub fn set_authenticated(&self, yes: bool) {
        self.cmd(Side::TunnelAuth { id: self.id, yes });
    }

    pub fn close(&self) {
        self.cmd(Side::TunnelClose { id: self.id });
    }
}

/// What a snapshot shows of a tunnel.
#[derive(Debug, Clone, serde::Serialize)]
pub struct TunnelInfo {
    pub id: u64,
    pub kind: Kind,
    pub peer: SocketAddr,
    pub protocol: &'static str,
    pub open: bool,
    pub authenticated: bool,
    pub age_ms: u64,
    /// MJPEG bytes held or in SCTP's buffer (see [`MJPEG_LOW_WATER`]).
    pub mjpeg_backlog: usize,
}

/// How a tunnel hands datagrams to the engine's sockets: (protocol, from, to, bytes).
pub(super) type SendFn<'a> = dyn FnMut(Protocol, SocketAddr, SocketAddr, &[u8]) + 'a;

pub(super) struct Tunnel {
    pub id: u64,
    pub kind: Kind,
    pub rtc: Rtc,
    pub peer: SocketAddr,
    pub tcp: bool,
    pub created: Instant,
    pub last_rx: Instant,
    pub next_timeout: Instant,
    /// Both channels open.
    pub open: bool,
    opened: Vec<u16>,
    pub authed: bool,
    chans: Vec<(ChannelId, u16)>,
    out: VecDeque<(u16, bool, Vec<u8>)>,
    out_bytes: usize,
    /// The channel of real-time media (a helper's `mic`), and its packets waiting, oldest first.
    media_stream: Option<u16>,
    media: VecDeque<Vec<u8>>,
    media_bytes: usize,
    /// The channel of camera frames (a helper's), the frame being sent and the next.
    camera_stream: Option<u16>,
    camera: Option<HeldFrame>,
    camera_next: Option<HeldFrame>,
    /// Camera pacing: bytes a second (0: no limit), bytes that may go now (at most one chunk
    /// ahead), when they were last refilled, and when the next chunk may go if it must wait.
    camera_bps: u64,
    camera_tokens: f64,
    camera_refill: Instant,
    camera_wake: Option<Instant>,
    /// The channel of bulk data (a helper's `media`), and its messages waiting, oldest first.
    bulk_stream: Option<u16>,
    bulk: VecDeque<Vec<u8>>,
    bulk_bytes: usize,
    /// The channel of MJPEG pictures (a browser's).
    mjpeg_stream: Option<u16>,
    /// MJPEG messages being chunked into SCTP, oldest first.
    frames: VecDeque<HeldFrame>,
    /// Bytes of `frames` not yet written to SCTP.
    frames_unsent: usize,
    /// The backlog was above the low-water mark at the last flush.
    mjpeg_high: bool,
    /// One chunk being built (reused: no allocation per chunk).
    scratch: Vec<u8>,
    events: tokio::sync::mpsc::Sender<TunnelEvent>,
    pressure: Arc<Pressure>,
    limits: TunnelLimits,
    pub end: Option<String>,
    /// Remote access was turned off through this tunnel: it ends at this time at the latest.
    pub close_by: Option<Instant>,
}

/// How long a tunnel that turned remote access off may live on, so its answer reaches the
/// browser (its application side closes it about a second after the answer).
pub const KEEP_GRACE: Duration = Duration::from_secs(10);

/// An MJPEG message the engine holds: the picture is shared with the tap.
struct HeldFrame {
    seq: u32,
    head: Vec<u8>,
    body: bytes::Bytes,
    /// Next chunk to write, and how many there are.
    next: usize,
    count: usize,
    /// Chunk size (message size on the channel).
    chunk: usize,
}

impl HeldFrame {
    fn unsent(&self) -> usize {
        let total = self.head.len() + self.body.len();
        total - crate::remote::chunk::range(self.next, total, self.chunk).start
    }
}

/// STUN message class of a datagram: 0 request, 1 indication, 2 success
/// response, 3 error response; `None` if it is not STUN (RFC 5389 header:
/// top two bits zero, magic cookie).
pub(super) fn stun_class(d: &[u8]) -> Option<u8> {
    if d.len() < 20 || d[0] & 0xc0 != 0 || d[4..8] != [0x21, 0x12, 0xa4, 0x42] {
        return None;
    }
    let t = u16::from_be_bytes([d[0], d[1]]);
    Some((((t >> 4) & 1) | ((t >> 7) & 2)) as u8)
}

impl Tunnel {
    pub fn traffic(&self) -> &Traffic {
        &self.pressure.traffic
    }

    pub fn info(&self, now: Instant) -> TunnelInfo {
        TunnelInfo {
            id: self.id,
            kind: self.kind,
            peer: self.peer,
            protocol: if self.tcp { "tcp" } else { "udp" },
            open: self.open,
            authenticated: self.authed,
            age_ms: now.saturating_duration_since(self.created).as_millis() as u64,
            mjpeg_backlog: self.pressure.mjpeg_backlog.load(Ordering::Acquire),
        }
    }

    fn stream_of(&self, c: ChannelId) -> Option<u16> {
        self.chans.iter().find(|x| x.0 == c).map(|x| x.1)
    }

    fn chan_of(&self, s: u16) -> Option<ChannelId> {
        self.chans.iter().find(|x| x.1 == s).map(|x| x.0)
    }

    fn event(&mut self, e: TunnelEvent) {
        if self.end.is_some() {
            return;
        }
        if self.events.try_send(e).is_err() {
            self.end = Some("application side not keeping up".into());
        }
    }

    /// Queue a message from the application side.
    pub fn queue(&mut self, stream: u16, binary: bool, data: Vec<u8>) {
        if self.end.is_some() || self.chan_of(stream).is_none() {
            self.pressure
                .outbound
                .fetch_sub(data.len(), Ordering::AcqRel);
            return;
        }
        self.out_bytes += data.len();
        self.out.push_back((stream, binary, data));
    }

    /// Hold a packet of real-time media; the oldest go when more than [`MEDIA_HELD`] wait.
    pub fn queue_media(&mut self, stream: u16, data: Vec<u8>) {
        if self.end.is_some() {
            return;
        }
        if self.media_stream != Some(stream) || self.chan_of(stream).is_none() {
            self.pressure.media_dropped.fetch_add(1, Ordering::Relaxed);
            return;
        }
        self.media_bytes += data.len();
        self.media.push_back(data);
        while self.media_bytes > MEDIA_HELD && self.media.len() > 1 {
            if let Some(old) = self.media.pop_front() {
                self.media_bytes -= old.len();
                self.pressure.media_dropped.fetch_add(1, Ordering::Relaxed);
            }
        }
    }

    /// Move real-time media into SCTP while its channel holds less than [`MEDIA_WINDOW`], then
    /// publish the backlog.
    fn pump_media(&mut self) {
        let Some(cid) = self.media_stream.and_then(|s| self.chan_of(s)) else {
            return;
        };
        let Some(mut ch) = self.rtc.channel(cid) else {
            return; // not open yet
        };
        while let Some(d) = self.media.front() {
            if ch.buffered_amount() >= MEDIA_WINDOW {
                break;
            }
            match ch.write(true, d) {
                Ok(true) => {
                    self.media_bytes -= d.len();
                    self.media.pop_front();
                }
                Ok(false) => break, // SCTP's buffer is full: on the next flush
                Err(e) => {
                    self.end = Some(format!("media channel write: {e}"));
                    break;
                }
            }
        }
        let backlog = self.media_bytes + ch.buffered_amount();
        self.pressure
            .media_backlog
            .store(backlog, Ordering::Release);
    }

    /// Hold a camera frame; latest frame wins (see [`TunnelOut::send_camera`]).
    pub fn queue_camera(&mut self, seq: u32, data: bytes::Bytes, bps: u64) {
        if self.end.is_some() {
            return;
        }
        self.camera_bps = bps;
        let p = &self.pressure;
        if self.camera_stream.and_then(|s| self.chan_of(s)).is_none() {
            p.camera_dropped.fetch_add(1, Ordering::Relaxed);
            return;
        }
        let count = crate::remote::chunk::count(data.len(), CAMERA_CHUNK);
        let f = HeldFrame {
            seq,
            head: Vec::new(),
            body: data,
            next: 0,
            count,
            chunk: CAMERA_CHUNK,
        };
        match &mut self.camera {
            Some(cur) if cur.next == 0 => {
                *cur = f;
                p.camera_dropped.fetch_add(1, Ordering::Relaxed);
            }
            Some(_) => {
                if self.camera_next.replace(f).is_some() {
                    p.camera_dropped.fetch_add(1, Ordering::Relaxed);
                }
            }
            None => self.camera = Some(f),
        }
        self.publish_camera(None);
    }

    fn publish_camera(&mut self, buffered: Option<usize>) {
        let held: usize = [&self.camera, &self.camera_next]
            .into_iter()
            .flatten()
            .map(HeldFrame::unsent)
            .sum();
        let buffered = buffered.unwrap_or_else(|| {
            self.camera_stream
                .and_then(|s| self.chan_of(s))
                .and_then(|c| self.rtc.channel(c))
                .map_or(0, |mut ch| ch.buffered_amount())
        });
        self.pressure
            .camera_backlog
            .store(held + buffered, Ordering::Release);
    }

    /// Move camera chunks into SCTP while nothing else waits and the channel holds less than
    /// [`CAMERA_WINDOW`].
    fn pump_camera(&mut self) {
        let Some(cid) = self.camera_stream.and_then(|s| self.chan_of(s)) else {
            return;
        };
        let Some(mut ch) = self.rtc.channel(cid) else {
            return;
        };
        self.camera_wake = None;
        let now = Instant::now();
        let bps = self.camera_bps as f64;
        if bps > 0.0 {
            let dt = now
                .saturating_duration_since(self.camera_refill)
                .as_secs_f64();
            self.camera_tokens = (self.camera_tokens + dt * bps).min(CAMERA_CHUNK as f64);
        }
        self.camera_refill = now;
        while self.out.is_empty() && self.media.is_empty() {
            if ch.buffered_amount() >= CAMERA_WINDOW {
                break;
            }
            let Some(f) = self.camera.as_mut() else {
                break;
            };
            if bps > 0.0 && self.camera_tokens < 0.0 {
                self.camera_wake = Some(now + Duration::from_secs_f64(-self.camera_tokens / bps));
                break;
            }
            crate::remote::chunk::fill(&mut self.scratch, f.seq, f.next, &f.head, &f.body, f.chunk);
            match ch.write(true, &self.scratch) {
                Ok(true) => {
                    if bps > 0.0 {
                        self.camera_tokens -= self.scratch.len() as f64;
                    }
                    f.next += 1;
                    if f.next >= f.count {
                        self.camera = self.camera_next.take();
                    }
                }
                Ok(false) => break,
                Err(e) => {
                    self.end = Some(format!("camera channel write: {e}"));
                    break;
                }
            }
        }
        let b = ch.buffered_amount();
        self.publish_camera(Some(b));
    }

    /// Hold a message of bulk data ([`TunnelOut::send_bulk`]).
    pub fn queue_bulk(&mut self, data: Vec<u8>) {
        if self.end.is_some() || self.bulk_stream.and_then(|s| self.chan_of(s)).is_none() {
            let _ =
                self.pressure
                    .bulk_backlog
                    .try_update(Ordering::AcqRel, Ordering::Acquire, |v| {
                        Some(v.saturating_sub(data.len()))
                    });
            return;
        }
        self.bulk_bytes += data.len();
        self.bulk.push_back(data);
    }

    /// Move bulk messages into SCTP while nothing else waits and the channel holds less than
    /// [`BULK_WINDOW`], then publish the backlog.
    fn pump_bulk(&mut self) {
        let Some(cid) = self.bulk_stream.and_then(|s| self.chan_of(s)) else {
            return;
        };
        let Some(mut ch) = self.rtc.channel(cid) else {
            return; // not open yet
        };
        while self.out.is_empty() && self.media.is_empty() {
            if ch.buffered_amount() >= BULK_WINDOW {
                break;
            }
            let Some(d) = self.bulk.front() else {
                break;
            };
            match ch.write(true, d) {
                Ok(true) => {
                    self.bulk_bytes -= d.len();
                    self.bulk.pop_front();
                }
                Ok(false) => break, // SCTP's buffer is full: on the next flush
                Err(e) => {
                    self.end = Some(format!("bulk channel write: {e}"));
                    break;
                }
            }
        }
        let backlog = self.bulk_bytes + ch.buffered_amount();
        self.pressure.bulk_backlog.store(backlog, Ordering::Release);
    }

    /// Hold an MJPEG message from the application side for chunking.
    pub fn queue_frame(&mut self, seq: u32, head: Vec<u8>, body: bytes::Bytes) {
        let n = head.len() + body.len();
        if self.end.is_some()
            || self.mjpeg_stream.and_then(|s| self.chan_of(s)).is_none()
            || self.frames.len() >= MJPEG_HELD
        {
            if self.end.is_none() {
                self.pressure.mjpeg_refused.fetch_add(1, Ordering::Relaxed);
            }
            let _ =
                self.pressure
                    .mjpeg_backlog
                    .try_update(Ordering::AcqRel, Ordering::Acquire, |v| {
                        Some(v.saturating_sub(n))
                    });
            return;
        }
        let count = crate::remote::chunk::count(n, crate::remote::chunk::MAX_MESSAGE);
        self.frames_unsent += n;
        self.frames.push_back(HeldFrame {
            seq,
            head,
            body,
            next: 0,
            count,
            chunk: crate::remote::chunk::MAX_MESSAGE,
        });
    }

    /// Move MJPEG chunks into SCTP while the channel holds less than the
    /// window, then publish the backlog (and signal room when it got low).
    fn pump_mjpeg(&mut self) {
        let Some(cid) = self.mjpeg_stream.and_then(|s| self.chan_of(s)) else {
            return;
        };
        let Some(mut ch) = self.rtc.channel(cid) else {
            return; // not open yet
        };
        while let Some(f) = self.frames.front_mut() {
            if ch.buffered_amount() >= MJPEG_PUMP_WINDOW {
                break;
            }
            crate::remote::chunk::fill(
                &mut self.scratch,
                f.seq,
                f.next,
                &f.head,
                &f.body,
                crate::remote::chunk::MAX_MESSAGE,
            );
            match ch.write(true, &self.scratch) {
                Ok(true) => {
                    self.frames_unsent -= self.scratch.len() - crate::remote::chunk::CHUNK_HEADER;
                    f.next += 1;
                    if f.next >= f.count {
                        self.frames.pop_front();
                    }
                }
                Ok(false) => break, // SCTP's buffer is full: on the next flush
                Err(e) => {
                    self.end = Some(format!("mjpeg channel write: {e}"));
                    break;
                }
            }
        }
        let backlog = self.frames_unsent + ch.buffered_amount();
        debug_assert_eq!(
            self.frames_unsent,
            self.frames.iter().map(HeldFrame::unsent).sum::<usize>()
        );
        self.pressure
            .mjpeg_backlog
            .store(backlog, Ordering::Release);
        let high = backlog > MJPEG_LOW_WATER;
        if self.mjpeg_high && !high {
            self.pressure.mjpeg_room.notify_one();
        }
        self.mjpeg_high = high;
    }

    /// Move queued messages into SCTP and publish the outbound pressure.
    fn flush(&mut self) {
        while let Some((stream, binary, data)) = self.out.front() {
            let Some(cid) = self.chan_of(*stream) else {
                break;
            };
            let Some(mut ch) = self.rtc.channel(cid) else {
                break; // not open yet
            };
            match ch.write(*binary, data) {
                Ok(true) => {
                    self.out_bytes -= data.len();
                    self.out.pop_front();
                }
                Ok(false) => {
                    ch.set_buffered_amount_low_threshold(self.limits.outbound_high / 2);
                    break;
                }
                Err(e) => {
                    self.end = Some(format!("channel write: {e}"));
                    break;
                }
            }
        }
        // api and control first; pictures take what is left of SCTP's buffer. Media is bounded
        // on its own and small.
        self.pump_media();
        self.pump_camera();
        self.pump_bulk();
        self.pump_mjpeg();
        let mut buffered = 0;
        for (cid, s) in self.chans.clone() {
            if Some(s) == self.mjpeg_stream
                || Some(s) == self.media_stream
                || Some(s) == self.camera_stream
                || Some(s) == self.bulk_stream
            {
                continue; // bounded on their own (MJPEG_PUMP_WINDOW, MEDIA_WINDOW, CAMERA_WINDOW,
                          // BULK_WINDOW)
            }
            if let Some(mut ch) = self.rtc.channel(cid) {
                buffered += ch.buffered_amount();
            }
        }
        let total = self.out_bytes + buffered;
        self.pressure.outbound.store(total, Ordering::Release);
        if total <= self.limits.outbound_high {
            self.pressure.notify.notify_waiters();
        }
    }

    /// Drain str0m's output: send datagrams, turn events into [`TunnelEvent`]s.
    pub fn drain(&mut self, send: &mut SendFn<'_>) {
        loop {
            self.flush();
            match self.rtc.poll_output() {
                Ok(Output::Timeout(t)) => {
                    // A camera chunk waiting for its pace wakes the engine too.
                    self.next_timeout = self.camera_wake.map_or(t, |w| w.min(t));
                    return;
                }
                Ok(Output::Transmit(t)) => {
                    self.pressure.traffic.tx(t.contents.len());
                    send(t.proto, t.source, t.destination, &t.contents)
                }
                Ok(Output::Event(e)) => match e {
                    Event::ChannelOpen(cid, _) => {
                        if let Some(s) = self.stream_of(cid) {
                            if !self.opened.contains(&s) {
                                self.opened.push(s);
                                self.event(TunnelEvent::Open(s));
                            }
                            if self.opened.len() == self.chans.len() && !self.open {
                                self.open = true;
                                tracing::info!(
                                    "{}: tunnel {} from {} open after {} ms",
                                    self.log_name(),
                                    self.id,
                                    self.peer,
                                    self.created.elapsed().as_millis()
                                );
                            }
                        }
                    }
                    Event::ChannelData(d) => {
                        let Some(stream) = self.stream_of(d.id) else {
                            continue; // a stream we did not create (reserved ids): ignored
                        };
                        self.pressure.traffic.data();
                        let n = d.data.len();
                        let held = self.pressure.inbound.fetch_add(n, Ordering::AcqRel) + n;
                        if held > self.limits.inbound_max {
                            self.end = Some("browser sends faster than the server takes".into());
                            continue;
                        }
                        self.event(TunnelEvent::Data {
                            stream,
                            binary: d.binary,
                            data: d.data,
                        });
                    }
                    Event::ChannelClose(cid) => {
                        if let Some(s) = self.stream_of(cid) {
                            let who = self.peer_name();
                            self.end
                                .get_or_insert_with(|| format!("channel {s} closed by the {who}"));
                        }
                    }
                    Event::IceConnectionStateChange(IceConnectionState::Disconnected) => {
                        self.end.get_or_insert_with(|| "ICE disconnected".into());
                    }
                    Event::Closed => {
                        let who = self.peer_name();
                        self.end
                            .get_or_insert_with(|| format!("DTLS closed by the {who}"));
                    }
                    _ => {}
                },
                Err(e) => {
                    self.end.get_or_insert_with(|| format!("error: {e}"));
                    self.next_timeout = Instant::now() + Duration::from_millis(100);
                    return;
                }
            }
        }
    }

    /// Why the tunnel should end now, if it should.
    pub fn expired(&self, now: Instant) -> Option<String> {
        if !self.open && now.saturating_duration_since(self.created) > self.limits.handshake_timeout
        {
            return Some(format!(
                "not open within {} s (ICE, DTLS or SCTP did not complete)",
                self.limits.handshake_timeout.as_secs()
            ));
        }
        let idle = match self.kind {
            Kind::Browser => self.limits.idle_timeout,
            Kind::Helper => self.limits.helper_idle,
        };
        if now.saturating_duration_since(self.last_rx) > idle {
            return Some(format!(
                "no packet from the {} for {:.1} s",
                self.peer_name(),
                idle.as_secs_f64()
            ));
        }
        if !self.rtc.is_alive() {
            return Some("connection closed".into());
        }
        None
    }

    /// Who dialed, for log lines.
    fn peer_name(&self) -> &'static str {
        match self.kind {
            Kind::Browser => "browser",
            Kind::Helper => "helper",
        }
    }

    /// The log target of this kind of tunnel.
    pub fn log_name(&self) -> &'static str {
        match self.kind {
            Kind::Browser => "remote",
            Kind::Helper => "link",
        }
    }

    /// Final cleanup: tell the application side, wake its writers.
    pub fn finish(&mut self, why: &str) {
        let _ = self.events.try_send(TunnelEvent::Closed(why.to_owned()));
        self.pressure.closed.store(true, Ordering::Release);
        self.pressure.notify.notify_waiters();
        self.pressure.mjpeg_room.notify_one();
        self.rtc.disconnect();
        self.out.clear();
        self.media.clear();
        self.media_bytes = 0;
        self.camera = None;
        self.camera_next = None;
        self.frames.clear();
        self.frames_unsent = 0;
    }
}

/// What to do with a dial that passed the gate, given the tunnels there are.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Admit {
    Yes,
    /// Yes, after ending this (oldest, not logged-in) tunnel.
    Evict(u64),
    No,
}

pub(super) fn admit(tunnels: &[Tunnel], limits: &TunnelLimits, kind: Kind) -> Admit {
    let live: Vec<&Tunnel> = tunnels
        .iter()
        .filter(|t| t.end.is_none() && t.kind == kind)
        .collect();
    if kind == Kind::Helper {
        // One helper slot: a newer helper dial (the helper restarted, or redials after a
        // lost link) replaces the older link.
        if limits.max_helpers == 0 {
            return Admit::No;
        }
        if live.len() >= limits.max_helpers {
            return match live.iter().min_by_key(|t| t.created) {
                Some(t) => Admit::Evict(t.id),
                None => Admit::No,
            };
        }
        return Admit::Yes;
    }
    let pending = live.iter().filter(|t| !t.open).count();
    let oldest_unauthed = || {
        live.iter()
            .filter(|t| !t.authed)
            .min_by_key(|t| t.created)
            .map(|t| t.id)
    };
    if live.len() >= limits.max_tunnels || pending >= limits.max_pending {
        // A pending tunnel only blocks the pending limit if it is not authed (it cannot be).
        return match oldest_unauthed() {
            Some(id) => Admit::Evict(id),
            None => Admit::No,
        };
    }
    Admit::Yes
}

/// Parameters for building a tunnel from an admitted dial.
pub(super) struct NewTunnel<'a> {
    pub id: u64,
    pub dial: &'a Dial,
    pub proto: Protocol,
    pub source: SocketAddr,
    pub destination: SocketAddr,
    pub now: Instant,
    pub tx: mpsc::Sender<Side>,
    pub waker: Arc<mio::Waker>,
}

/// Build the tunnel's `Rtc` and its application-side handle.
pub(super) fn create(hook: &TunnelHook, p: NewTunnel<'_>) -> Result<(Tunnel, TunnelConn), String> {
    let d = p.dial;
    let mut rtc = RtcConfig::new()
        .set_ice_lite(true)
        .set_local_ice_credentials(IceCreds {
            ufrag: d.local_ufrag.clone(),
            pass: d.local_ufrag.clone(),
        })
        .set_dtls_cert(hook.dtls.clone())
        .set_sctp_max_message_size(sdp::MAX_MESSAGE_SIZE as u32)
        .set_sctp_max_buffered_amount(SCTP_BUFFER)
        .clear_codecs()
        .build(p.now);
    let cand = match p.proto {
        Protocol::Tcp => Candidate::builder()
            .tcp()
            .host(p.destination)
            .tcptype(TcpType::Passive)
            .build(),
        _ => Candidate::host(p.destination, "udp"),
    }
    .map_err(|e| format!("candidate: {e}"))?;
    rtc.add_local_candidate(cand);
    let mut chans = Vec::new();
    // api and control ordered and reliable; mjpeg unordered and reliable
    // (docs/remote.md, "mjpeg channel": a lost packet delays only its own
    // picture, and a picture is never left incomplete). A helper: link and control, both
    // ordered and reliable (docs/link.md).
    // A helper's `mic`: unordered, no retransmissions (docs/link.md). `camera` (both kinds):
    // ordered and reliable (docs/camera.md).
    let set: &[(u16, &str, bool, bool)] = match d.kind {
        Kind::Browser => &[
            (STREAM_API, "api", true, true),
            (STREAM_CONTROL, "control", true, true),
            (STREAM_MJPEG, "mjpeg", false, true),
            (STREAM_CAMERA, "camera", true, true),
        ],
        Kind::Helper => &[
            (STREAM_LINK, "link", true, true),
            (STREAM_LINK_CONTROL, "control", true, true),
            (STREAM_LINK_MIC, "mic", false, false),
            (STREAM_LINK_CAMERA, "camera", true, true),
            (STREAM_LINK_MEDIA, "media", true, true),
        ],
    };
    for &(stream, label, ordered, reliable) in set {
        let cid = rtc.direct_api().create_data_channel(ChannelConfig {
            label: label.into(),
            negotiated: Some(stream),
            ordered,
            reliability: if reliable {
                str0m::channel::Reliability::Reliable
            } else {
                str0m::channel::Reliability::MaxRetransmits { retransmits: 0 }
            },
            ..Default::default()
        });
        chans.push((cid, stream));
    }
    let offer = SdpOffer::from_sdp_string(&sdp::browser_offer(&d.browser_ufrag, &d.fingerprint))
        .map_err(|e| format!("rebuilt offer: {e}"))?;
    rtc.sdp_api()
        .accept_offer(offer)
        .map_err(|e| format!("accept offer: {e}"))?;
    let (etx, erx) = tokio::sync::mpsc::channel(hook.limits.events);
    let pressure = Arc::new(Pressure::default());
    let out = TunnelOut {
        id: p.id,
        tx: p.tx,
        waker: p.waker,
        pressure: pressure.clone(),
        high: hook.limits.outbound_high,
    };
    let tcp = p.proto == Protocol::Tcp;
    let t = Tunnel {
        id: p.id,
        kind: d.kind,
        rtc,
        peer: p.source,
        tcp,
        created: p.now,
        last_rx: p.now,
        next_timeout: p.now,
        open: false,
        opened: Vec::new(),
        authed: false,
        chans,
        out: VecDeque::new(),
        out_bytes: 0,
        media_stream: (d.kind == Kind::Helper).then_some(STREAM_LINK_MIC),
        media: VecDeque::new(),
        media_bytes: 0,
        camera_stream: (d.kind == Kind::Helper).then_some(STREAM_LINK_CAMERA),
        camera: None,
        camera_next: None,
        camera_bps: 0,
        camera_tokens: 0.0,
        camera_refill: p.now,
        camera_wake: None,
        bulk_stream: (d.kind == Kind::Helper).then_some(STREAM_LINK_MEDIA),
        bulk: VecDeque::new(),
        bulk_bytes: 0,
        mjpeg_stream: (d.kind == Kind::Browser).then_some(STREAM_MJPEG),
        frames: VecDeque::new(),
        frames_unsent: 0,
        mjpeg_high: false,
        scratch: Vec::with_capacity(crate::remote::chunk::MAX_MESSAGE),
        events: etx,
        pressure,
        limits: hook.limits.clone(),
        end: None,
        close_by: None,
    };
    Ok((
        t,
        TunnelConn {
            id: p.id,
            kind: d.kind,
            peer: p.source,
            tcp,
            events: erx,
            out,
        },
    ))
}

/// A datagram for or from the raw seam (NAT discovery).
#[derive(Debug, Clone)]
#[allow(dead_code)] // read by src/nat/
pub struct RawDatagram {
    /// Our socket's address.
    pub local: SocketAddr,
    /// The other side.
    pub remote: SocketAddr,
    pub data: Vec<u8>,
}

/// Raw access to the engine's UDP sockets for STUN (NAT discovery): send
/// arbitrary datagrams from the WebRTC port, and receive the STUN responses
/// (success and error class) that match no session or tunnel. Bounded: at
/// most [`RAW_QUEUE`] datagrams wait in either direction; more are dropped.
#[allow(dead_code)] // used by src/nat/
pub struct RawUdp {
    pub(super) tx: mpsc::Sender<Side>,
    pub(super) waker: Arc<mio::Waker>,
    pub(super) pending: Arc<AtomicUsize>,
    /// STUN responses received on the WebRTC port that no session claimed.
    pub rx: tokio::sync::mpsc::Receiver<RawDatagram>,
    pub udp_port: u16,
}

pub const RAW_QUEUE: usize = 32;
/// Largest datagram the raw seam sends.
pub const RAW_MAX: usize = 1500;

#[allow(dead_code)] // used by src/nat/
impl RawUdp {
    /// Send `data` to `to` from the WebRTC UDP port. `from`: the local
    /// address to send from; `None` lets the engine pick the address the
    /// kernel would route `to` from. False if dropped (queue full, too
    /// large, engine gone); nothing is reported later if the send fails.
    pub fn send(&self, from: Option<IpAddr>, to: SocketAddr, data: Vec<u8>) -> bool {
        if data.len() > RAW_MAX {
            return false;
        }
        if self.pending.fetch_add(1, Ordering::AcqRel) >= RAW_QUEUE {
            self.pending.fetch_sub(1, Ordering::AcqRel);
            return false;
        }
        let ok =
            self.tx.send(Side::RawSend { from, to, data }).is_ok() && self.waker.wake().is_ok();
        if !ok {
            self.pending.fetch_sub(1, Ordering::AcqRel);
        }
        ok
    }
}

/// The source address the kernel would use toward `to` (no packet is sent).
pub(crate) fn route_source(to: SocketAddr) -> Option<IpAddr> {
    let any: SocketAddr = if to.is_ipv4() {
        "0.0.0.0:0".parse().ok()?
    } else {
        "[::]:0".parse().ok()?
    };
    let s = std::net::UdpSocket::bind(any).ok()?;
    s.connect(to).ok()?;
    Some(s.local_addr().ok()?.ip())
}

/// What the no-session branch makes of a packet.
pub(super) enum Unclaimed {
    /// A dial that passed the gate.
    Dial(Dial),
    /// A STUN response for the raw seam.
    StunResponse,
    /// Dropped (reason counted in the gate when it is a dial attempt).
    Drop,
}

/// Classify a packet nobody claimed. Never produces a reply.
pub(super) fn classify(
    gate: Option<&mut Gate>,
    data: &[u8],
    source: SocketAddr,
    now: Instant,
) -> Unclaimed {
    match stun_class(data) {
        Some(2) | Some(3) => return Unclaimed::StunResponse,
        Some(0) => {}
        _ => return Unclaimed::Drop,
    }
    let Some(gate) = gate else {
        return Unclaimed::Drop;
    };
    let Ok(m) = str0m::ice::StunMessage::parse(data) else {
        return Unclaimed::Drop;
    };
    let Some(user) = m.username().filter(|_| m.is_binding_request()) else {
        return Unclaimed::Drop;
    };
    match gate.check(user, source.ip(), now) {
        Ok(d) => Unclaimed::Dial(d),
        Err(_) => Unclaimed::Drop,
    }
}

/// One log line a minute with the dial-ins dropped at the gate.
pub(super) fn log_drops(gate: &mut Gate) {
    let d = gate.take_drops();
    if d.is_empty() {
        return;
    }
    let mut parts: Vec<String> = d
        .iter()
        .map(|(k, v)| format!("{} {v}", k.as_str()))
        .collect();
    parts.sort();
    tracing::info!("remote: dial-ins dropped at the gate: {}", parts.join(", "));
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stun(typ: u16) -> Vec<u8> {
        let mut v = vec![0u8; 20];
        v[..2].copy_from_slice(&typ.to_be_bytes());
        v[4..8].copy_from_slice(&[0x21, 0x12, 0xa4, 0x42]);
        v
    }

    #[test]
    fn stun_classes() {
        assert_eq!(stun_class(&stun(0x0001)), Some(0), "binding request");
        assert_eq!(stun_class(&stun(0x0101)), Some(2), "binding success");
        assert_eq!(stun_class(&stun(0x0111)), Some(3), "binding error");
        assert_eq!(stun_class(&stun(0x0011)), Some(1), "indication");
        let mut bad = stun(0x0101);
        bad[4] = 0;
        assert_eq!(stun_class(&bad), None, "no magic cookie");
        assert_eq!(stun_class(&[0x16, 0xfe, 0xfd]), None, "DTLS");
        let mut rtp = stun(0x0101);
        rtp[0] = 0x80;
        assert_eq!(stun_class(&rtp), None);
    }

    #[test]
    fn responses_go_to_the_seam_requests_to_the_gate() {
        let src: SocketAddr = "198.51.100.7:3478".parse().unwrap();
        let now = Instant::now();
        assert!(matches!(
            classify(None, &stun(0x0101), src, now),
            Unclaimed::StunResponse
        ));
        assert!(matches!(
            classify(None, &stun(0x0001), src, now),
            Unclaimed::Drop
        ));
        let mut g = Gate::new(&[1; 32], Box::new(crate::remote::dial::SystemClock));
        // A binding request without a USERNAME: dropped, not an error reply.
        assert!(matches!(
            classify(Some(&mut g), &stun(0x0001), src, now),
            Unclaimed::Drop
        ));
    }

    #[test]
    fn raw_seam_is_bounded() {
        let poll = mio::Poll::new().unwrap();
        let waker = Arc::new(mio::Waker::new(poll.registry(), mio::Token(0)).unwrap());
        let (tx, side_rx) = mpsc::channel();
        let (_rtx, rx) = tokio::sync::mpsc::channel(RAW_QUEUE);
        let raw = RawUdp {
            tx,
            waker,
            pending: Arc::new(AtomicUsize::new(0)),
            rx,
            udp_port: 1,
        };
        let to: SocketAddr = "192.0.2.1:3478".parse().unwrap();
        for _ in 0..RAW_QUEUE {
            assert!(raw.send(None, to, vec![0; 20]));
        }
        assert!(!raw.send(None, to, vec![0; 20]), "queue full: dropped");
        assert!(!raw.send(None, to, vec![0; RAW_MAX + 1]), "too large");
        assert_eq!(side_rx.try_iter().count(), RAW_QUEUE);
    }

    #[test]
    fn route_source_finds_loopback() {
        assert_eq!(
            route_source("127.0.0.1:9".parse().unwrap()),
            Some("127.0.0.1".parse().unwrap())
        );
    }
}
