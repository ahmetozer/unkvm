// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Ahmet OZER

//! WebRTC transport: one thread owns the UDP sockets and every viewer
//! session (str0m, sans-IO), H.264 video and Opus audio (target sound,
//! `crate::audio`), ICE-lite with host candidates.
//!
//! Signalling is one HTTP round trip (`POST /api/webrtc/offer`), with external addresses and an ICE-TCP passive
//! candidate for viewers outside the LAN. There is no TURN. Out of scope
//! here: the browser player.
//!
//! Bandwidth: every session runs str0m's TWCC estimator (`rate.rs` decides
//! the encoder's rate from the lowest estimate); `--throttle-kbps` puts a
//! debug bottleneck on the outgoing UDP side (`throttle.rs`).

mod egress;
mod engine;
mod keyframe;
pub mod rate;
mod tcp;
#[cfg(test)]
mod tests;
mod throttle;
pub mod tunnel;
mod usable;

use crate::auth::Session;
use crate::video::Pipeline;
use axum::{
    extract::{Path, State},
    http::{header, HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::{delete, post},
    Json, Router,
};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::net::IpAddr;
use std::sync::{mpsc, Arc};
use std::time::Duration;
use tokio::sync::oneshot;

pub(crate) use engine::{h264_level_idc, system_ips};
pub use engine::{SessionInfo, Snapshot, ViewerEvent, ViewerReply};
pub use rate::Limits;
pub use tunnel::{RawUdp, TunnelConn, TunnelEvent, TunnelHook, TunnelLimits, TunnelOut};

/// `[webrtc]` section of the config file.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct WebRtcConfig {
    /// UDP port for all WebRTC traffic (ICE, DTLS, SRTP, RTCP) of all viewers.
    /// 0 picks a free port at start.
    pub udp_port: u16,
    /// Addresses offered to browsers as host candidates. Empty means every
    /// address of every running, non-loopback interface, read again on each
    /// offer (so a newly appeared interface is used by the next session).
    pub addresses: Vec<IpAddr>,
    /// A session that receives no packet from its viewer for this long is removed.
    pub idle_timeout_secs: u32,
    /// Extra candidates for viewers outside the LAN: public IPs or host
    /// names (resolved on each offer), e.g. a router with port-forwarding.
    pub external_addresses: Vec<String>,
    /// UDP port advertised with `external_addresses`; 0 = `udp_port`.
    pub external_port: u16,
    /// TCP port of the ICE-TCP passive candidate, for networks that block
    /// UDP; 0 turns ICE-TCP off.
    pub tcp_port: u16,
    /// Most WebRTC sessions at once.
    pub max_sessions: u32,
    /// Ask the browser to hold video in its jitter buffer for at most this
    /// long (playout-delay RTP header extension, minimum 0; Chrome and other
    /// libwebrtc browsers honour it). -1 does not offer the extension.
    pub playout_delay_max_ms: i32,
    /// Lower bound handed to the bandwidth estimator, kbit/s (at most the
    /// cap): RTP padding fills up to it while the picture is still, so a
    /// delay spike cannot drop the estimate (and the send pacing) to almost
    /// nothing. Costs that much traffic on an idle screen. 0 = off.
    pub bwe_min_kbps: u32,
    /// After a new session's first keyframe, repeat a keyframe once a second
    /// up to this many times until the page reports that its video plays, so a
    /// lost or undecodable first keyframe is replaced even when the picture is
    /// still. 0 = off.
    pub first_frame_keyframes: u32,
    /// Debug only, from `--throttle-kbps`: a bottleneck on outgoing UDP.
    #[serde(skip)]
    pub throttle_kbps: u32,
}

impl Default for WebRtcConfig {
    fn default() -> Self {
        Self {
            udp_port: 8090,
            addresses: Vec::new(),
            idle_timeout_secs: 10,
            external_addresses: Vec::new(),
            external_port: 0,
            tcp_port: 8090,
            max_sessions: 4,
            playout_delay_max_ms: 100,
            bwe_min_kbps: 0,
            first_frame_keyframes: 5,
            throttle_kbps: 0,
        }
    }
}

/// Who a session belongs to: a new offer from the same owner replaces it.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Owner {
    /// [`Session::id`] of the login.
    pub login: usize,
    /// From the offer, if the page sent one (one per browser tab).
    pub client_id: Option<String>,
}

/// Answer to a successful offer.
#[derive(Debug, Clone)]
pub struct OfferAnswer {
    pub session_id: String,
    pub sdp: String,
}

#[derive(Debug)]
pub enum OfferError {
    /// The offer cannot be served (not one video section, no usable H.264, unparsable).
    BadOffer(String),
    /// Something on our side failed (no sockets, engine gone).
    Unavailable(String),
    /// `max_sessions` reached.
    Limit(String),
}

impl std::fmt::Display for OfferError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            OfferError::BadOffer(m) | OfferError::Unavailable(m) | OfferError::Limit(m) => {
                f.write_str(m)
            }
        }
    }
}

/// Cloneable handle to the WebRTC thread. When the last handle is dropped the
/// thread closes every session and exits.
#[derive(Clone)]
pub struct WebRtc {
    tx: mpsc::Sender<engine::Cmd>,
    waker: Arc<mio::Waker>,
    udp_port: u16,
    tcp_port: Option<u16>,
    external: Arc<Vec<String>>,
    /// Public addresses of the UDP socket (NAT discovery, configured).
    public: Option<crate::remote::public::PublicAddrs>,
    /// For [`WebRtc::raw_udp`].
    side: mpsc::Sender<tunnel::Side>,
}

impl WebRtc {
    /// Start the WebRTC thread. Must be called inside a tokio runtime: frames
    /// are taken from the pipeline by a task on it while any session exists.
    /// From then on the engine sets the encoder's bitrate and fps limit from
    /// `limits` and the viewers' bandwidth estimates.
    pub fn start(
        cfg: &WebRtcConfig,
        video: &crate::config::Video,
        limits: Limits,
        pipeline: Pipeline,
        audio: Option<crate::audio::Audio>,
        mic: Option<crate::mic::Mic>,
    ) -> anyhow::Result<Self> {
        let ecfg = engine::EngineConfig {
            udp_port: cfg.udp_port,
            tcp_port: (cfg.tcp_port != 0).then_some(cfg.tcp_port),
            addresses: cfg.addresses.clone(),
            idle_timeout: Duration::from_secs(u64::from(cfg.idle_timeout_secs.max(1))),
            external_port: cfg.external_port,
            max_sessions: cfg.max_sessions.max(1) as usize,
            interfaces: Arc::new(engine::system_ips),
            rescan: engine::ADDRESS_RESCAN,
            limits: Some(limits),
            floor_kbps: video.min_bitrate_kbps,
            nominal_fps: video.fps,
            throttle_kbps: cfg.throttle_kbps,
            // The extension carries 10 ms units in 12 bits.
            playout_delay_max_ms: u16::try_from(cfg.playout_delay_max_ms)
                .ok()
                .map(|v| v.min(40_950)),
            bwe_min_kbps: cfg.bwe_min_kbps,
            first_frame_keyframes: cfg.first_frame_keyframes,
            audio,
            mic,
        };
        Self::start_with(ecfg, cfg.external_addresses.clone(), pipeline)
    }

    fn start_with(
        cfg: engine::EngineConfig,
        external: Vec<String>,
        pipeline: Pipeline,
    ) -> anyhow::Result<Self> {
        let rt = tokio::runtime::Handle::try_current()
            .map_err(|_| anyhow::anyhow!("WebRtc::start needs a tokio runtime"))?;
        let st = engine::spawn(cfg, pipeline, rt)?;
        Ok(Self {
            tx: st.tx,
            waker: st.waker,
            udp_port: st.udp_port,
            tcp_port: st.tcp_port,
            external: Arc::new(external),
            public: None,
            side: st.side,
        })
    }

    /// A loopback-only engine for other modules' tests.
    #[cfg(test)]
    pub(crate) fn start_for_tests(pipeline: Pipeline) -> Self {
        Self::start_with(
            engine::EngineConfig::test(Duration::from_secs(10)),
            Vec::new(),
            pipeline,
        )
        .unwrap()
    }

    /// A test engine whose interface addresses come from `interfaces` (and may
    /// change while it runs), re-read every 100 ms.
    #[cfg(test)]
    pub(crate) fn start_for_tests_on(
        interfaces: impl Fn() -> Vec<std::net::IpAddr> + Send + Sync + 'static,
        pipeline: Pipeline,
    ) -> Self {
        let cfg = engine::EngineConfig {
            addresses: Vec::new(),
            interfaces: Arc::new(interfaces),
            ..engine::EngineConfig::test(Duration::from_secs(10))
        };
        Self::start_with(cfg, Vec::new(), pipeline).unwrap()
    }

    /// Offer these public addresses (UDP) as extra candidates in every answer.
    pub fn with_public(mut self, public: crate::remote::public::PublicAddrs) -> Self {
        self.public = Some(public);
        self
    }

    /// Admit remote dial-ins on the WebRTC port (docs/remote.md).
    pub fn enable_tunnels(&self, hook: TunnelHook) -> bool {
        self.send(engine::Cmd::Tunnels(Box::new(hook)))
    }

    /// Admit browser dials again through the hook that stayed installed for helpers. False
    /// when no hook is installed (then install one with [`WebRtc::enable_tunnels`]).
    pub async fn enable_browsers(&self, accept: tokio::sync::mpsc::Sender<TunnelConn>) -> bool {
        let (reply, rx) = oneshot::channel();
        if !self.send(engine::Cmd::BrowsersOn { accept, reply }) {
            return false;
        }
        rx.await.unwrap_or(false)
    }

    /// Stop admitting browser dial-ins (they are dropped silently, as any invalid packet) and
    /// close every browser tunnel but `keep`, which ends within [`tunnel::KEEP_GRACE`]. Returns
    /// the gate of the hook, if one was set and nothing else needs it (no helpers admitted),
    /// so that its replay cache outlives the switch.
    pub async fn disable_tunnels(&self, keep: Option<u64>) -> Option<crate::remote::dial::Gate> {
        let (reply, rx) = oneshot::channel();
        if !self.send(engine::Cmd::TunnelsOff { keep, reply }) {
            return None;
        }
        rx.await.ok().flatten()
    }

    /// The raw seam for NAT discovery: send datagrams from the WebRTC UDP
    /// port and receive the STUN responses that match no session. Opening
    /// it again replaces the previous receiver.
    #[allow(dead_code)] // for src/nat/
    pub fn raw_udp(&self) -> Option<RawUdp> {
        let (tx, rx) = tokio::sync::mpsc::channel(tunnel::RAW_QUEUE);
        let pending = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        if !self.send(engine::Cmd::Raw {
            tx,
            pending: pending.clone(),
        }) {
            return None;
        }
        Some(RawUdp {
            tx: self.side.clone(),
            waker: self.waker.clone(),
            pending,
            rx,
            udp_port: self.udp_port,
        })
    }

    /// The UDP port all sessions use.
    pub fn udp_port(&self) -> u16 {
        self.udp_port
    }

    /// The ICE-TCP port, `None` when ICE-TCP is off.
    pub fn tcp_port(&self) -> Option<u16> {
        self.tcp_port
    }

    fn send(&self, cmd: engine::Cmd) -> bool {
        self.tx.send(cmd).is_ok() && self.waker.wake().is_ok()
    }

    /// Create a session from a browser's SDP offer. It replaces the open
    /// session with the same `owner`.
    pub async fn offer(&self, sdp: String, owner: Owner) -> Result<OfferAnswer, OfferError> {
        let external = resolve(&self.external).await;
        let public = self.public.as_ref().map(|p| p.udp()).unwrap_or_default();
        let (reply, rx) = oneshot::channel();
        if !self.send(engine::Cmd::Offer {
            sdp,
            owner,
            external,
            public,
            reply,
        }) {
            return Err(OfferError::Unavailable("webrtc engine stopped".into()));
        }
        rx.await
            .unwrap_or_else(|_| Err(OfferError::Unavailable("webrtc engine stopped".into())))
    }

    /// New user limits (cap, fps limit, Auto); applied at once.
    pub fn set_limits(&self, limits: Limits) -> bool {
        self.send(engine::Cmd::Limits(limits))
    }

    /// Debug bottleneck on outgoing UDP, 0 = off.
    #[allow(dead_code)] // set at start from the CLI; changed at run time by tests
    pub fn set_throttle(&self, kbps: u32) -> bool {
        self.send(engine::Cmd::Throttle(kbps))
    }

    /// End a session. Returns false if there is no such session.
    pub async fn close(&self, id: &str) -> bool {
        let (reply, rx) = oneshot::channel();
        if !self.send(engine::Cmd::Close {
            id: id.to_owned(),
            reply,
        }) {
            return false;
        }
        rx.await.unwrap_or(false)
    }

    /// The session's page reports or asks something. Returns false if there
    /// is no such session (or it was refused, see [`WebRtc::viewer_reply`]).
    pub async fn viewer_event(&self, id: &str, event: ViewerEvent) -> bool {
        self.viewer_reply(id, event).await == ViewerReply::Done
    }

    /// The session's page reports or asks something: done, no such session, or refused (why).
    pub async fn viewer_reply(&self, id: &str, event: ViewerEvent) -> ViewerReply {
        let (reply, rx) = oneshot::channel();
        if !self.send(engine::Cmd::Viewer {
            id: id.to_owned(),
            event,
            reply,
        }) {
            return ViewerReply::NotFound;
        }
        rx.await.unwrap_or(ViewerReply::NotFound)
    }

    /// Current sessions and counters (the seam for a stats endpoint).
    pub async fn snapshot(&self) -> Option<Snapshot> {
        let (reply, rx) = oneshot::channel();
        if !self.send(engine::Cmd::Snapshot { reply }) {
            return None;
        }
        rx.await.ok()
    }

    /// One session's state, `None` if it has ended.
    pub async fn session(&self, id: &str) -> Option<SessionInfo> {
        self.snapshot()
            .await?
            .sessions
            .into_iter()
            .find(|s| s.id == id)
    }
}

/// IPs of `external_addresses`: literal IPs as they are, names looked up (`crate::resolve`;
/// a name that fails is left out and logged).
async fn resolve(names: &[String]) -> Vec<IpAddr> {
    let mut out = Vec::new();
    for n in names {
        if let Ok(ip) = n.parse::<IpAddr>() {
            out.push(ip);
            continue;
        }
        match crate::resolve::lookup(n, 0).await {
            Ok(r) => out.extend(r.addrs.iter().map(|a| a.ip())),
            Err(e) => tracing::warn!("webrtc: external address: could not resolve {n}: {e}"),
        }
    }
    out.dedup();
    out
}

/// Lines about reachability for `unkvm doctor`.
pub fn doctor(cfg: &WebRtcConfig) -> Vec<String> {
    let mut v = Vec::new();
    let ips = if cfg.addresses.is_empty() {
        engine::system_ips()
    } else {
        cfg.addresses.clone()
    };
    let list = |ips: &[IpAddr]| {
        ips.iter()
            .map(|i| i.to_string())
            .collect::<Vec<_>>()
            .join(", ")
    };
    v.push(format!(
        "udp port {}; host candidates now: {}",
        cfg.udp_port,
        if ips.is_empty() {
            "none".into()
        } else {
            list(&ips)
        }
    ));
    if cfg.tcp_port == 0 {
        v.push(
            "ICE-TCP off (tcp_port = 0): viewers on networks that block UDP cannot connect".into(),
        );
    } else {
        v.push(format!(
            "ICE-TCP passive candidate on tcp port {}",
            cfg.tcp_port
        ));
    }
    if cfg.external_addresses.is_empty() {
        v.push("no external_addresses: from the internet only a VPN reaches video".into());
    } else {
        let port = if cfg.external_port == 0 {
            cfg.udp_port
        } else {
            cfg.external_port
        };
        v.push(format!(
            "external candidates: {} on udp {port}{}",
            cfg.external_addresses.join(", "),
            if cfg.tcp_port == 0 {
                String::new()
            } else {
                format!(" and tcp {}", cfg.tcp_port)
            }
        ));
    }
    let private = ips.iter().all(|ip| engine::is_private(*ip));
    if private && cfg.external_addresses.is_empty() {
        v.push("all candidate addresses are private (LAN or VPN)".into());
    }
    v.push(
        "no TURN: there is no relay, so from outside the LAN the browser must reach this \
         machine directly, through a VPN (Tailscale, WireGuard) or a forwarded port with \
         external_addresses set"
            .into(),
    );
    v.push(format!("at most {} sessions at once", cfg.max_sessions));
    v
}

/// How often a connected session marks its login as in use.
const TOUCH_EVERY: Duration = Duration::from_secs(30);

/// Tie a WebRTC session to the login that created it: end the session on
/// logout, login idle timeout or eviction; keep the login alive while the
/// session is connected; stop watching when the session ends on its own.
async fn watch_login(rtc: WebRtc, login: Session, id: String) {
    let mut tick = tokio::time::interval(TOUCH_EVERY);
    tick.tick().await;
    loop {
        tokio::select! {
            _ = login.closed() => {
                if rtc.close(&id).await {
                    tracing::info!("webrtc {id}: login ended, session closed");
                }
                return;
            }
            _ = tick.tick() => match rtc.session(&id).await {
                None => return,
                Some(s) if s.connected => login.touch(),
                Some(_) => {}
            },
        }
    }
}

/// HTTP signalling routes, merged into `web::router_with` and so behind the
/// auth guard; the handlers also require a login session.
pub fn routes(rtc: WebRtc) -> Router {
    Router::new()
        .route("/api/webrtc/offer", post(offer))
        .route("/api/webrtc/session/{id}", delete(close))
        .route("/api/webrtc/session/{id}/playing", post(playing))
        .route("/api/webrtc/session/{id}/keyframe", post(keyframe))
        .route("/api/webrtc/session/{id}/audio", post(audio))
        .route("/api/webrtc/session/{id}/mic", post(mic))
        .with_state(rtc)
}

#[derive(Deserialize)]
struct OfferBody {
    #[serde(rename = "type")]
    kind: Option<String>,
    sdp: String,
    client_id: Option<String>,
}

fn error(status: StatusCode, msg: impl std::fmt::Display) -> Response {
    (status, Json(json!({ "error": msg.to_string() }))).into_response()
}

async fn offer(
    State(rtc): State<WebRtc>,
    login: Session,
    headers: HeaderMap,
    body: String,
) -> Response {
    let is_sdp = headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.starts_with("application/sdp"));
    let (sdp, client_id) = if is_sdp {
        (body, None)
    } else {
        match serde_json::from_str::<OfferBody>(&body) {
            Ok(b) if b.kind.as_deref().unwrap_or("offer") == "offer" => (b.sdp, b.client_id),
            Ok(_) => return error(StatusCode::BAD_REQUEST, "type must be \"offer\""),
            Err(e) => return error(StatusCode::BAD_REQUEST, format!("bad JSON: {e}")),
        }
    };
    if client_id
        .as_ref()
        .is_some_and(|c| c.is_empty() || c.chars().count() > 64)
    {
        return error(
            StatusCode::BAD_REQUEST,
            "client_id must be 1 to 64 characters",
        );
    }
    let owner = Owner {
        login: login.id(),
        client_id,
    };
    match rtc.offer(sdp, owner).await {
        Ok(a) => {
            tokio::spawn(watch_login(rtc.clone(), login, a.session_id.clone()));
            Json(json!({ "type": "answer", "sdp": a.sdp, "session_id": a.session_id }))
                .into_response()
        }
        Err(e @ OfferError::BadOffer(_)) => error(StatusCode::BAD_REQUEST, e),
        Err(e @ OfferError::Unavailable(_)) => error(StatusCode::SERVICE_UNAVAILABLE, e),
        Err(e @ OfferError::Limit(_)) => error(StatusCode::TOO_MANY_REQUESTS, e),
    }
}

/// `POST /api/webrtc/session/{id}/playing`: the page's video element plays
/// (logged with the time to the first picture; ends the keyframe repeats).
async fn playing(State(rtc): State<WebRtc>, _: Session, Path(id): Path<String>) -> StatusCode {
    if rtc.viewer_event(&id, ViewerEvent::Playing).await {
        StatusCode::NO_CONTENT
    } else {
        StatusCode::NOT_FOUND
    }
}

/// `POST /api/webrtc/session/{id}/keyframe`: the page shows no picture; ask
/// the encoder for a keyframe (merged with other requests within 500 ms).
async fn keyframe(State(rtc): State<WebRtc>, _: Session, Path(id): Path<String>) -> StatusCode {
    if rtc.viewer_event(&id, ViewerEvent::Keyframe).await {
        StatusCode::NO_CONTENT
    } else {
        StatusCode::NOT_FOUND
    }
}

#[derive(Deserialize)]
struct AudioBody {
    on: bool,
}

/// `POST /api/webrtc/session/{id}/audio` with `{"on": true|false}`: the
/// page's sound is on or off. Capture runs only while some session has it on.
async fn audio(
    State(rtc): State<WebRtc>,
    _: Session,
    Path(id): Path<String>,
    Json(b): Json<AudioBody>,
) -> StatusCode {
    if rtc.viewer_event(&id, ViewerEvent::Audio(b.on)).await {
        StatusCode::NO_CONTENT
    } else {
        StatusCode::NOT_FOUND
    }
}

/// `POST /api/webrtc/session/{id}/mic` with `{"on": true|false}`: the page sends (or stops
/// sending) its microphone on the session's audio section; the session holds the microphone
/// while on (docs/microphone.md). 409 with `{"error": why}` when this session cannot carry a
/// microphone (no audio section it receives on): the holder keeps it.
async fn mic(
    State(rtc): State<WebRtc>,
    _: Session,
    Path(id): Path<String>,
    Json(b): Json<AudioBody>,
) -> Response {
    match rtc.viewer_reply(&id, ViewerEvent::Mic(b.on)).await {
        ViewerReply::Done => StatusCode::NO_CONTENT.into_response(),
        ViewerReply::NotFound => StatusCode::NOT_FOUND.into_response(),
        ViewerReply::Refused(why) => {
            (StatusCode::CONFLICT, Json(json!({ "error": why }))).into_response()
        }
    }
}

async fn close(State(rtc): State<WebRtc>, _: Session, Path(id): Path<String>) -> StatusCode {
    if rtc.close(&id).await {
        StatusCode::NO_CONTENT
    } else {
        StatusCode::NOT_FOUND
    }
}
