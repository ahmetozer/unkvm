// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Ahmet OZER

//! Remote dial-in: reach the device from outside without a VPN and without a
//! signalling server (docs/remote.md).
//!
//! - [`identity`]: DTLS certificate and gate key, derived from the HTTPS key.
//! - [`dial`]: the ICE username layout and the gate (tag, time, replays, rate).
//! - [`sdp`]: the two synthesized SDP texts.
//! - `webrtc::tunnel`: tunnels on the WebRTC engine's sockets.
//! - [`service`]: the `api` and `control` channels.
//! - [`public`]: the seam for NAT discovery (`src/nat/`).
//! - `GET /api/remote/endpoint`: what a logged-in browser stores to dial later.
//! - [`resume`]: resume tokens, `POST /api/remote/resume-token`, `.../resume`,
//!   `.../revoke-resume`.

pub mod chunk;
pub mod dial;
pub mod frame;
pub mod identity;
pub mod public;
pub mod resume;
pub mod sdp;
pub mod service;
pub mod settings;

#[cfg(test)]
mod feasibility;
#[cfg(test)]
mod tests;
#[cfg(test)]
mod vectors;

use crate::webrtc::WebRtc;
use axum::{
    extract::State,
    http::{header, HeaderMap},
    response::IntoResponse,
    routing::{get, post},
    Json, Router,
};
use identity::Identity;
use public::{Proto, PublicAddrs};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::net::{IpAddr, SocketAddr};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

/// `[remote]` section of the config file.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct RemoteConfig {
    /// Admit dial-ins from outside on the WebRTC port. Off unless set: it
    /// makes the device answer (gated) connections from the internet.
    pub enabled: bool,
    /// Public addresses to give browsers besides those NAT discovery finds:
    /// "ip", "ip:port", "name" or "name:port" (port default: the WebRTC UDP
    /// port; names are resolved at start and every 10 minutes).
    pub public_address: Vec<String>,
    /// Lifetime of resume tokens (log in again after a re-dial without the
    /// password). 0: no resume tokens.
    pub resume_days: u32,
}

impl Default for RemoteConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            public_address: Vec::new(),
            resume_days: 30,
        }
    }
}

/// Version of the endpoint record and the dial protocol.
pub const VERSION: u32 = 1;

/// What dial-in needs, derived once (at the first switch-on) and kept for the run: the
/// identity, and the resume tokens with their in-memory revocations (so that turning remote
/// access off and on does not bring revoked tokens back).
struct Ready {
    id: Box<Identity>,
    resume: resume::Resume,
}

/// State of the switch, changed under [`Remote::switch`] only.
#[derive(Default)]
struct SwitchState {
    /// The gate while dial-ins are off: its replay cache outlives a switch-off.
    gate: Option<dial::Gate>,
    /// Re-resolves `public_address` every 10 minutes while on.
    resolver: Option<tokio::task::JoinHandle<()>>,
    /// The engine has our hook (dial-ins on, or helpers admitted).
    hooked: bool,
}

/// Why turning remote access on cannot work.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Unavailable(pub String);

/// Remote dial-in: set up at start, switched on and off at run time
/// (`PUT /api/remote/settings`, [`Remote::set_enabled`]).
pub struct Remote {
    webrtc: Option<WebRtc>,
    public: PublicAddrs,
    addresses: Vec<IpAddr>,
    configured: Vec<String>,
    limits: crate::webrtc::TunnelLimits,
    /// The TLS private key the identity derives from, or why there is none.
    key: Result<std::path::PathBuf, String>,
    ready: std::sync::OnceLock<Ready>,
    /// Dial-ins admitted now.
    on: std::sync::atomic::AtomicBool,
    /// `[remote] enabled` of the config file at start: [`Remote::start`] switches on with it.
    start_on: bool,
    resume_days: std::sync::atomic::AtomicU32,
    /// Set by [`Remote::start`]; the resume routes need it.
    auth: std::sync::OnceLock<crate::auth::Auth>,
    /// Set by [`Remote::start`]: what a switch-on serves the tunnels with.
    deps: std::sync::OnceLock<service::Deps>,
    switch: tokio::sync::Mutex<SwitchState>,
    /// The NAT module, started and stopped with dial-in (unless `[nat] enabled`).
    nat: Option<Arc<crate::nat::NatControl>>,
    /// Saving changes (`PUT /api/remote/settings`).
    pub(crate) store: settings::Store,
    /// `link.accept`: helper tunnels go to this queue; the hook then stays installed while
    /// remote access is off (docs/link.md).
    link: std::sync::OnceLock<LinkAccept>,
}

/// What the gate needs to admit a helper.
#[derive(Clone)]
pub struct LinkAccept {
    pub queue: tokio::sync::mpsc::Sender<crate::webrtc::TunnelConn>,
    /// `link.generation`.
    pub generation: u32,
}

/// Why the identity cannot be derived: no persistent key.
fn key_file(cfg: &crate::config::Config, config_dir: &Path) -> Result<std::path::PathBuf, String> {
    crate::web::tls::key_on_disk(&cfg.tls, config_dir).ok_or_else(|| {
        "no TLS private key on disk (HTTPS runs on a certificate kept in memory): the remote \
         identity must be derived from a persistent key. Start once with a writable config \
         directory (the key pair is generated beside config.toml) or set tls.cert and tls.key"
            .into()
    })
}

/// Why remote dial-in is off at start (config value only), or the key file it derives from.
fn availability(
    cfg: &crate::config::Config,
    config_dir: &Path,
) -> Result<std::path::PathBuf, String> {
    if !cfg.remote.enabled {
        return Err(
            "remote.enabled is false in the config file (the default); it can be \
                    turned on at run time in Settings > Remote access"
                .into(),
        );
    }
    key_file(cfg, config_dir)
}

/// The reason in the endpoint record while dial-in is off and could be turned on.
pub const OFF_REASON: &str = "remote access is off; turn it on in Settings > Remote access \
(at home or over the VPN)";

impl Remote {
    /// Set up; nothing is admitted before [`Remote::start`]. Call after the TLS key pair exists.
    pub fn setup(
        cfg: &crate::config::Config,
        config_dir: &Path,
        webrtc: Option<WebRtc>,
        public: PublicAddrs,
        nat: Option<Arc<crate::nat::NatControl>>,
        store: settings::Store,
    ) -> Arc<Self> {
        Arc::new(Self {
            key: key_file(cfg, config_dir),
            ready: Default::default(),
            on: Default::default(),
            start_on: cfg.remote.enabled,
            resume_days: cfg.remote.resume_days.into(),
            auth: Default::default(),
            deps: Default::default(),
            switch: Default::default(),
            nat,
            store,
            webrtc,
            public,
            addresses: cfg.webrtc.addresses.clone(),
            configured: cfg.remote.public_address.clone(),
            limits: Default::default(),
            link: Default::default(),
        })
    }

    /// Admit a helper (`link.accept`); call before [`Remote::start`].
    pub fn set_link(&self, l: LinkAccept) {
        let _ = self.link.set(l);
    }

    #[cfg(test)]
    pub(crate) fn for_tests(
        id: Identity,
        webrtc: WebRtc,
        public: PublicAddrs,
        limits: crate::webrtc::TunnelLimits,
        resume: Option<resume::Resume>,
    ) -> Arc<Self> {
        Self::for_tests_full(
            id,
            webrtc,
            public,
            limits,
            resume,
            None,
            settings::Store::memory(true),
        )
    }

    #[cfg(test)]
    pub(crate) fn for_tests_full(
        id: Identity,
        webrtc: WebRtc,
        public: PublicAddrs,
        limits: crate::webrtc::TunnelLimits,
        resume: Option<resume::Resume>,
        nat: Option<Arc<crate::nat::NatControl>>,
        store: settings::Store,
    ) -> Arc<Self> {
        let ready = std::sync::OnceLock::new();
        let days = resume
            .as_ref()
            .map_or(0, |r| (r.lifetime() / 86_400_000) as u32);
        let _ = ready.set(Ready {
            resume: resume.unwrap_or_else(|| {
                resume::Resume::new(id.resume_root, 0, Box::new(dial::SystemClock))
            }),
            id: Box::new(id),
        });
        Arc::new(Self {
            key: Err("tests: the identity is given".into()),
            ready,
            on: Default::default(),
            start_on: true,
            resume_days: days.into(),
            auth: Default::default(),
            deps: Default::default(),
            switch: Default::default(),
            nat,
            store,
            webrtc: Some(webrtc),
            public,
            addresses: vec!["127.0.0.1".parse().unwrap()],
            configured: Vec::new(),
            limits,
            link: Default::default(),
        })
    }

    /// Dial-ins admitted now.
    pub fn is_on(&self) -> bool {
        self.on.load(std::sync::atomic::Ordering::Acquire)
    }

    /// Whether a switch-on can work, or why not.
    pub fn available(&self) -> Result<(), Unavailable> {
        if self.webrtc.is_none() {
            return Err(Unavailable(
                "no WebRTC engine (no video pipeline could be set up), so remote access cannot \
                 run"
                .into(),
            ));
        }
        if self.ready.get().is_some() {
            return Ok(());
        }
        self.key
            .as_ref()
            .map(|_| ())
            .map_err(|e| Unavailable(e.clone()))
    }

    /// The identity and resume tokens, derived at the first call.
    fn ready(&self) -> Result<&Ready, Unavailable> {
        if let Some(r) = self.ready.get() {
            return Ok(r);
        }
        self.available()?;
        let key = self.key.as_ref().map_err(|e| Unavailable(e.clone()))?;
        let id = Identity::from_key_file(key)
            .map_err(|e| Unavailable(format!("cannot derive the remote identity: {e:#}")))?;
        tracing::info!(
            "remote: identity derived from {}, DTLS fingerprint {}",
            key.display(),
            identity::fingerprint_text(&id.fingerprint)
        );
        let resume = resume::Resume::new(
            id.resume_root,
            self.resume_days.load(std::sync::atomic::Ordering::Relaxed),
            Box::new(dial::SystemClock),
        );
        let _ = self.ready.set(Ready {
            id: Box::new(id),
            resume,
        });
        Ok(self.ready.get().expect("just set"))
    }

    /// Serve the channels of dial-ins with `app` (the full, protected router), and switch
    /// dial-in on when the config file says so.
    pub async fn start(
        self: &Arc<Self>,
        app: Router,
        auth: crate::auth::Auth,
        ctrl: crate::control::Control,
        mjpeg: crate::web::mjpeg::Source,
        camera: Option<crate::camera::Camera>,
    ) {
        let _ = self.auth.set(auth.clone());
        let _ = self.deps.set(service::Deps {
            app,
            auth,
            ctrl,
            mjpeg,
            camera,
        });
        if self.link.get().is_some() {
            let st = self.switch.lock().await;
            if let Err(Unavailable(why)) = self.install_hook(None, st).await {
                tracing::warn!("link: cannot take a helper: {why}");
            }
        }
        if self.start_on {
            if let Err(Unavailable(why)) = self.set_enabled(true, None).await {
                tracing::warn!("remote: dial-in off: {why}");
            }
        }
    }

    /// Turn dial-in on or off; idempotent, one change at a time. On: the gate, the tunnels'
    /// application side, `public_address`, the NAT module. Off: new dials are dropped like any
    /// invalid packet, tunnels are closed (`keep`, the one the request came through, closes
    /// itself after its answer), `public_address` is withdrawn and the NAT module stopped (its
    /// router mapping released) unless `[nat] enabled` keeps it running.
    pub async fn set_enabled(&self, on: bool, keep: Option<u64>) -> Result<(), Unavailable> {
        use std::sync::atomic::Ordering;
        let mut st = self.switch.lock().await;
        if on == self.is_on() {
            return Ok(());
        }
        if on {
            let ready = self.ready()?;
            let w = self
                .webrtc
                .as_ref()
                .ok_or_else(|| Unavailable("no WebRTC engine".into()))?;
            let deps = self
                .deps
                .get()
                .ok_or_else(|| Unavailable("the server is still starting".into()))?;
            let (tx, rx) = tokio::sync::mpsc::channel(4);
            let kept = st.hooked && w.enable_browsers(tx.clone()).await;
            if !kept {
                st = self.install_hook(Some(tx), st).await?;
            }
            let _ = ready;
            tokio::spawn(service::run(rx, deps.clone()));
            if !self.configured.is_empty() {
                let (configured, public, w) =
                    (self.configured.clone(), self.public.clone(), w.clone());
                st.resolver = Some(tokio::spawn(async move {
                    loop {
                        let a = resolve_configured(&configured, &w).await;
                        public.set("config", a);
                        tokio::time::sleep(Duration::from_secs(600)).await;
                    }
                }));
            }
            self.on.store(true, Ordering::Release);
            tracing::info!(
                "remote: dial-in enabled, DTLS fingerprint {}",
                identity::fingerprint_text(&ready.id.fingerprint)
            );
            if let Some(n) = &self.nat {
                n.set_remote(true).await;
            }
        } else {
            self.on.store(false, Ordering::Release);
            if let Some(r) = st.resolver.take() {
                r.abort();
            }
            self.public.set("config", Vec::new());
            if let Some(w) = &self.webrtc {
                st.gate = w.disable_tunnels(keep).await;
                // Without helpers the hook is gone with its gate; with them it stays.
                st.hooked = st.gate.is_none() && self.link.get().is_some();
            }
            if let Some(n) = &self.nat {
                n.set_remote(false).await;
            }
            tracing::info!("remote: dial-in disabled");
        }
        Ok(())
    }

    /// Install the engine's hook: browsers admitted when `browsers` is a queue, helpers when
    /// `link.accept` gave one.
    async fn install_hook<'a>(
        &self,
        browsers: Option<tokio::sync::mpsc::Sender<crate::webrtc::TunnelConn>>,
        mut st: tokio::sync::MutexGuard<'a, SwitchState>,
    ) -> Result<tokio::sync::MutexGuard<'a, SwitchState>, Unavailable> {
        let ready = self.ready()?;
        let w = self
            .webrtc
            .as_ref()
            .ok_or_else(|| Unavailable("no WebRTC engine".into()))?;
        let mut gate = st
            .gate
            .take()
            .unwrap_or_else(|| dial::Gate::new(&ready.id.gate_key, Box::new(dial::SystemClock)));
        let link = self.link.get();
        if let Some(l) = link {
            gate = gate.with_link(&ready.id.link_secret(l.generation));
        }
        let hook = crate::webrtc::TunnelHook {
            gate,
            dtls: ready.id.dtls.clone(),
            accept: browsers,
            helpers: link.map(|l| l.queue.clone()),
            limits: self.limits.clone(),
        };
        if !w.enable_tunnels(hook) {
            return Err(Unavailable(
                "the WebRTC engine has stopped, so remote access cannot run".into(),
            ));
        }
        st.hooked = true;
        Ok(st)
    }

    /// The endpoint record (`GET /api/remote/endpoint`).
    pub fn record(&self, via_tunnel: bool) -> Value {
        let (id, w) = match (self.ready.get(), &self.webrtc) {
            (Some(r), Some(w)) if self.is_on() => (&r.id, w),
            _ => {
                let why = match self.available() {
                    Err(Unavailable(why)) => why,
                    Ok(()) => OFF_REASON.into(),
                };
                return json!({ "version": VERSION, "enabled": false, "reason": why });
            }
        };
        let public = self.public.get();
        let local_ips = if self.addresses.is_empty() {
            crate::webrtc::system_ips()
        } else {
            self.addresses.clone()
        };
        let local: Vec<SocketAddr> = local_ips
            .iter()
            .map(|ip| SocketAddr::new(*ip, w.udp_port()))
            .collect();
        // Candidates in the order the browser should list them: public UDP,
        // local UDP, then TCP (public, local).
        let mut cands: Vec<Value> = Vec::new();
        let mut push = |proto: &str, a: SocketAddr, kind: &str| {
            let v = json!({ "protocol": proto, "ip": a.ip().to_string(), "port": a.port(), "kind": kind });
            if !cands.contains(&v) {
                cands.push(v);
            }
        };
        for p in public.iter().filter(|p| p.protocol == Proto::Udp) {
            push("udp", p.addr, "public");
        }
        for a in &local {
            push("udp", *a, "local");
        }
        for p in public.iter().filter(|p| p.protocol == Proto::Tcp) {
            push("tcp", p.addr, "public");
        }
        if let Some(t) = w.tcp_port() {
            for ip in &local_ips {
                push("tcp", SocketAddr::new(*ip, t), "local");
            }
        }
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        json!({
            "version": VERSION,
            "enabled": true,
            "reason": null,
            "dtls_fingerprint": identity::fingerprint_text(&id.fingerprint),
            "gate_key": identity::b64(&id.gate_key, true),
            "udp_port": w.udp_port(),
            "tcp_port": w.tcp_port(),
            "public_addresses": public,
            "local_addresses": local.iter().map(|a| a.to_string()).collect::<Vec<_>>(),
            "candidates": cands,
            "server_time": now,
            "clock_synchronized": dial::clock_synchronized(),
            "via_tunnel": via_tunnel,
        })
    }
}

/// The candidates of every configured `public_address`.
async fn resolve_configured(configured: &[String], w: &WebRtc) -> Vec<(SocketAddr, Proto)> {
    let mut out = Vec::new();
    for s in configured {
        let addrs = resolve_one(s, w.udp_port()).await;
        out.extend(configured_candidates(
            &addrs,
            has_port(s),
            w.udp_port(),
            w.tcp_port(),
        ));
    }
    out
}

/// Whether a `public_address` entry names its port ("ip:port", "[v6]:port", "name:port").
fn has_port(s: &str) -> bool {
    if s.parse::<SocketAddr>().is_ok() {
        return true;
    }
    if s.trim_matches(['[', ']']).parse::<IpAddr>().is_ok() {
        return false;
    }
    s.rsplit_once(':')
        .is_some_and(|(_, p)| p.parse::<u16>().is_ok())
}

/// Candidates of one configured public address. Without a port it is a forward of both WebRTC
/// ports as they are (UDP `udp_port`, TCP `tcp_port`). With a port it is the external UDP port;
/// the TCP forward's port is unknown, so TCP is offered on that same port only when the device
/// uses one port number for both (then one rule forwards both protocols), else not at all.
fn configured_candidates(
    addrs: &[SocketAddr],
    explicit_port: bool,
    udp_port: u16,
    tcp_port: Option<u16>,
) -> Vec<(SocketAddr, Proto)> {
    let mut out = Vec::new();
    for a in addrs {
        out.push((*a, Proto::Udp));
        match (explicit_port, tcp_port) {
            (false, Some(t)) => out.push((SocketAddr::new(a.ip(), t), Proto::Tcp)),
            (true, Some(t)) if t == udp_port => out.push((*a, Proto::Tcp)),
            _ => {}
        }
    }
    out
}

/// "ip", "ip:port", "[v6]:port", "name", "name:port" to socket addresses.
async fn resolve_one(s: &str, default_port: u16) -> Vec<SocketAddr> {
    if let Ok(a) = s.parse::<SocketAddr>() {
        return vec![a];
    }
    if let Ok(ip) = s.trim_matches(['[', ']']).parse::<IpAddr>() {
        return vec![SocketAddr::new(ip, default_port)];
    }
    let (host, port) = match s.rsplit_once(':') {
        Some((h, p)) if p.parse::<u16>().is_ok() => (h, p.parse().unwrap_or(default_port)),
        _ => (s, default_port),
    };
    match crate::resolve::lookup(host, port).await {
        Ok(r) => {
            if r.via != "system resolver" {
                tracing::info!("remote: public_address {s}: {:?} via {}", r.addrs, r.via);
            }
            r.addrs
        }
        Err(e) => {
            tracing::warn!("remote: public_address {s}: could not resolve {host}: {e}");
            Vec::new()
        }
    }
}

pub fn routes(remote: Arc<Remote>) -> Router {
    Router::new()
        .route("/api/remote/endpoint", get(endpoint))
        .route("/api/remote/resume-token", post(resume_token))
        .route("/api/remote/resume", post(resume_login))
        .route("/api/remote/revoke-resume", post(revoke_resume))
        .route(
            "/api/remote/settings",
            get(settings::get_settings).put(settings::put_settings),
        )
        .layer(axum::extract::DefaultBodyLimit::max(4096))
        .with_state(remote)
}

/// `GET /api/remote/endpoint`. Under `/api/`, so the guard requires a login;
/// through the tunnel too, so a remote session can refresh its record.
async fn endpoint(
    State(r): State<Arc<Remote>>,
    _: crate::auth::Session,
    headers: HeaderMap,
) -> Json<Value> {
    let via_tunnel = headers
        .get(header::HOST)
        .is_some_and(|h| h == service::TUNNEL_HOST);
    Json(r.record(via_tunnel))
}

fn refusal(r: resume::Refusal) -> axum::response::Response {
    use axum::http::StatusCode;
    use resume::Refusal::*;
    let status = match r {
        Disabled => StatusCode::NOT_FOUND,
        Invalid | Expired | Revoked => StatusCode::UNAUTHORIZED,
        ClockUnsynchronized => StatusCode::SERVICE_UNAVAILABLE,
        NoPassword => StatusCode::FORBIDDEN,
    };
    (status, Json(json!({ "error": r.code(), "code": r.code() }))).into_response()
}

fn token_json(text: String, t: &resume::Token) -> Value {
    json!({ "token": text, "id": t.id_hex(), "expires": t.expires_ms / 1000 })
}

impl Remote {
    fn resume_parts(&self) -> Result<(&resume::Resume, &crate::auth::Auth), resume::Refusal> {
        match (self.ready.get(), self.auth.get()) {
            (Some(r), Some(a)) if self.is_on() && r.resume.enabled() => Ok((&r.resume, a)),
            _ => Err(resume::Refusal::Disabled),
        }
    }
}

/// `POST /api/remote/resume-token` (login required): a new resume token.
async fn resume_token(
    State(r): State<Arc<Remote>>,
    _: crate::auth::Session,
) -> axum::response::Response {
    let res = r.resume_parts().and_then(|(rs, auth)| rs.issue(auth));
    match res {
        Ok((text, t)) => Json(token_json(text, &t)).into_response(),
        Err(e) => refusal(e),
    }
}

#[derive(Deserialize)]
struct ResumeBody {
    token: String,
}

/// `POST /api/remote/resume` (public): log in with a resume token from the
/// JSON body (never a query string). Rate-limited with password logins; a
/// bad, expired or revoked token counts as a failed attempt.
async fn resume_login(
    State(r): State<Arc<Remote>>,
    axum::extract::ConnectInfo(peer): axum::extract::ConnectInfo<SocketAddr>,
    Json(body): Json<ResumeBody>,
) -> axum::response::Response {
    let (rs, auth) = match r.resume_parts() {
        Ok(p) => p,
        Err(e) => return refusal(e),
    };
    let ip = peer.ip();
    if let Err(wait) = auth.limit_check(ip) {
        return crate::auth::too_many(wait);
    }
    match rs.verify(auth, &body.token) {
        Ok(_) => {
            auth.limit_success(ip);
            tracing::info!("remote: login resumed from {ip}");
            // Sliding renewal: a fresh token with the session.
            let fresh = rs
                .issue(auth)
                .map(|(text, t)| token_json(text, &t))
                .unwrap_or(json!({}));
            auth.login_response(fresh)
        }
        Err(e) if e.counts() => {
            tracing::warn!("remote: refused resume from {ip}: {}", e.code());
            match auth.limit_failure(ip) {
                Some(wait) => crate::auth::too_many(wait),
                None => refusal(e),
            }
        }
        Err(e) => refusal(e),
    }
}

#[derive(Deserialize, Default)]
struct RevokeBody {
    id: Option<String>,
    token: Option<String>,
    #[serde(default)]
    all: bool,
}

/// `POST /api/remote/revoke-resume` (login required): `{"id": "<32 hex>"}`
/// blocks one token, no id (or an empty body) every token issued so far. For
/// this run of the server only; the lasting way is a new password.
async fn revoke_resume(
    State(r): State<Arc<Remote>>,
    _: crate::auth::Session,
    body: axum::body::Bytes,
) -> axum::response::Response {
    let (rs, auth) = match r.resume_parts() {
        Ok(p) => p,
        Err(e) => return refusal(e),
    };
    let b: RevokeBody = if body.iter().all(u8::is_ascii_whitespace) {
        RevokeBody::default()
    } else {
        match serde_json::from_slice(&body) {
            Ok(b) => b,
            Err(_) => return crate::auth::err(axum::http::StatusCode::BAD_REQUEST, "bad body"),
        }
    };
    let one = match (&b.id, &b.token) {
        (Some(id), _) => Some(resume::parse_id(id).ok_or("bad id")),
        (None, Some(t)) => Some(rs.id_of(auth, t).ok_or("bad token")),
        (None, None)
            if b.all
                || body
                    .iter()
                    .all(|c| c.is_ascii_whitespace() || *c == b'{' || *c == b'}') =>
        {
            None
        }
        // Something else named, nothing understood: never widen to "all".
        (None, None) => Some(Err("bad body")),
    };
    match one {
        Some(Ok(id)) => {
            rs.revoke_id(id);
            Json(json!({ "ok": true, "revoked": "id" })).into_response()
        }
        Some(Err(m)) => crate::auth::err(axum::http::StatusCode::BAD_REQUEST, m),
        None => {
            rs.revoke_all();
            tracing::info!("remote: all resume tokens revoked (until restart)");
            Json(json!({ "ok": true, "revoked": "all" })).into_response()
        }
    }
}

/// Lines for `unkvm doctor`.
pub fn doctor(cfg: &crate::config::Config, config_path: &Path) -> Vec<String> {
    let dir = config_path
        .parent()
        .filter(|d| !d.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let mut v = vec![format!(
        "[remote] enabled = {} in the config file (the value at start; Settings > Remote access \
         can change it while running, GET /api/remote/settings shows the effective value)",
        cfg.remote.enabled
    )];
    match availability(cfg, dir) {
        Err(why) => {
            v.push(format!("remote dial-in off at start: {why}"));
            if !cfg.remote.enabled {
                v.push(match key_file(cfg, dir) {
                    Ok(k) => format!(
                        "turning it on at run time can work: identity from {}",
                        k.display()
                    ),
                    Err(e) => format!("turning it on at run time would fail: {e}"),
                });
            }
        }
        Ok(key) => match Identity::from_key_file(&key) {
            Ok(id) => {
                v.push(format!(
                    "remote dial-in on (udp port {}{}); identity derived from {}",
                    cfg.webrtc.udp_port,
                    if cfg.webrtc.tcp_port != 0 {
                        format!(", ICE-TCP port {}", cfg.webrtc.tcp_port)
                    } else {
                        String::new()
                    },
                    key.display()
                ));
                v.push(format!(
                    "remote DTLS fingerprint {} (changes only with the TLS key)",
                    identity::fingerprint_text(&id.fingerprint)
                ));
            }
            Err(e) => v.push(format!(
                "remote dial-in off: cannot derive the identity: {e:#}"
            )),
        },
    }
    v.push(match dial::clock_synchronized() {
        Some(true) => "system clock synchronised: dial times are checked (+-5 min)".into(),
        Some(false) => "system clock NOT synchronised (no NTP yet): dial times are not checked, \
                        only replays are refused; resume tokens are refused"
            .into(),
        None => "system clock state unknown (adjtimex failed): dial times are checked".into(),
    });
    v.push(match cfg.remote.resume_days {
        0 => "resume tokens off (resume_days = 0): every re-dial needs the password".into(),
        d => format!("resume tokens valid {d} days (revocation lasts until restart)"),
    });
    if !cfg.remote.public_address.is_empty() {
        v.push(format!(
            "configured public addresses: {}",
            cfg.remote.public_address.join(", ")
        ));
    }
    v
}

#[cfg(test)]
mod configured_tests {
    use super::*;

    fn a(s: &str) -> SocketAddr {
        s.parse().unwrap()
    }

    #[test]
    fn port_detection() {
        for s in ["203.0.113.7:61234", "[2001:db8::1]:9", "example.com:9"] {
            assert!(has_port(s), "{s}");
        }
        for s in ["203.0.113.7", "2001:db8::1", "[2001:db8::1]", "example.com"] {
            assert!(!has_port(s), "{s}");
        }
    }

    #[test]
    fn tcp_follows_the_given_port_only_when_both_ports_are_one() {
        let ip = [a("203.0.113.7:61234")];
        // no port given: both WebRTC ports as they are
        assert_eq!(
            configured_candidates(&[a("203.0.113.7:8090")], false, 8090, Some(8091)),
            vec![
                (a("203.0.113.7:8090"), Proto::Udp),
                (a("203.0.113.7:8091"), Proto::Tcp)
            ]
        );
        // port given, one port number for both: TCP on the given port
        assert_eq!(
            configured_candidates(&ip, true, 8090, Some(8090)),
            vec![(ip[0], Proto::Udp), (ip[0], Proto::Tcp)]
        );
        // port given, different TCP port: its external port is unknown, no TCP candidate
        assert_eq!(
            configured_candidates(&ip, true, 8090, Some(8091)),
            vec![(ip[0], Proto::Udp)]
        );
        // ICE-TCP off
        assert_eq!(
            configured_candidates(&ip, false, 8090, None),
            vec![(ip[0], Proto::Udp)]
        );
    }
}
