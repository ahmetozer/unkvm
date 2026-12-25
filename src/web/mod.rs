// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Ahmet OZER

//! HTTP server: API routes and embedded static assets.
//!
//! Add routes to [`router_with`]; [`app`] puts all of it behind `auth::protect`, so
//! every `/api/*` route and WebSocket upgrade requires a login.

pub mod localca;
pub mod mjpeg;
mod save;
pub mod tls;
pub mod video;

use crate::{auth, config::Config};
use axum::{
    body::Body,
    extract::{ConnectInfo, FromRequestParts, Path, Request, State},
    http::{header, request::Parts, HeaderValue, StatusCode},
    response::{IntoResponse, Redirect, Response},
    routing::get,
    Json, Router,
};
use rust_embed::RustEmbed;
use serde_json::{json, Value};
use std::net::SocketAddr;

/// The client's address when the connection carries one (`ConnectInfo`, set by the TCP and
/// TLS listeners and the remote tunnel), else `None`. axum 0.8 no longer extracts
/// `Option<ConnectInfo<_>>`.
pub struct Peer(pub Option<SocketAddr>);

impl<S: Send + Sync> FromRequestParts<S> for Peer {
    type Rejection = std::convert::Infallible;

    async fn from_request_parts(parts: &mut Parts, state: &S) -> Result<Self, Self::Rejection> {
        let info = ConnectInfo::<SocketAddr>::from_request_parts(parts, state).await;
        Ok(Peer(info.ok().map(|ConnectInfo(a)| a)))
    }
}

const CSP: &str = "default-src 'self'; style-src 'self' 'unsafe-inline'; img-src 'self' data:; \
media-src 'self' blob:; connect-src 'self'; object-src 'none'; base-uri 'none'; \
form-action 'self'; frame-ancestors 'none'";

#[derive(RustEmbed)]
#[folder = "web/dist/"]
struct Assets;

/// Handles shared by route handlers. Cheap to clone; a field is `None` when
/// that part is not running (e.g. built without an encoder).
#[derive(Clone, Default)]
pub struct AppState {
    /// The video pipeline: signal state and counters via `stats()`, the
    /// current resolution via `latest_keyframe()`, settings via `set_*`.
    pub video: Option<crate::video::PipelineHandle>,
    /// WebRTC sessions (signalling routes, snapshot of sessions).
    pub webrtc: Option<crate::webrtc::WebRtc>,
    /// The user's video settings (`/api/video/settings`), applied to `video`.
    pub settings: video::SharedSettings,
    /// Where settings are saved; `None` keeps them in memory (tests).
    pub config_path: Option<std::path::PathBuf>,
    /// A USB helper: its keep-awake settings are the primary's, never its own file's.
    pub helper: bool,
    /// Set after the "cannot save" warning was logged; cleared by a successful save.
    pub save_warned: std::sync::Arc<std::sync::atomic::AtomicBool>,
    /// Read-only-filesystem check; `None` is the real `statvfs` one (tests inject one).
    pub read_only: Option<crate::state::ReadOnlyCheck>,
    /// `[[video.presets]]` from the config file.
    pub presets: std::sync::Arc<Vec<crate::config::Preset>>,
    /// The pipeline itself, for MJPEG passthrough subscriptions.
    pub pipeline: Option<crate::video::Pipeline>,
    /// MJPEG passthrough viewers (`/api/video/mjpeg`).
    pub mjpeg: std::sync::Arc<mjpeg::Hub>,
    /// The live `video.jpeg_decoder` (`PUT /api/video/settings`), shared with the capture source.
    pub jpeg_switch: std::sync::Arc<crate::video::hw_jpeg::DecoderSwitch>,
    /// The live `video.encoder` (`PUT /api/video/settings`), shared with the pipeline's encoder.
    pub encoder_switch: std::sync::Arc<crate::video::EncoderSwitch>,
    /// Public addresses of the WebRTC UDP socket (the seam for `src/nat/`):
    /// offered to remote viewers and in the remote endpoint record.
    pub public_addrs: crate::remote::public::PublicAddrs,
    /// Remote dial-in (`GET /api/remote/endpoint`), set by [`run`].
    pub remote: Option<std::sync::Arc<crate::remote::Remote>>,
    /// NAT traversal status (`/api/nat/status`); `None` until the module is started.
    pub nat: Option<crate::nat::NatHandle>,
    /// The NAT module's switch (remote access turns it on and off).
    pub nat_control: Option<std::sync::Arc<crate::nat::NatControl>>,
    /// Target sound (`GET /api/audio`); `None` when `audio.enabled = false`.
    pub audio: Option<crate::audio::Audio>,
    /// The link service when `link.accept` is on (`GET /api/link`).
    pub link: Option<std::sync::Arc<crate::link::primary::LinkPrimary>>,
    /// The viewer's microphone (`GET /api/mic`).
    pub mic: Option<crate::mic::Mic>,
    /// The viewer's camera towards the target (`/api/camera`).
    pub camera: Option<crate::camera::Camera>,
    /// Virtual media (`/api/media`); `None` answers "not configured".
    pub media: Option<crate::media::Media>,
    /// Set when the drive is the helper's: `/api/media` goes over the link instead.
    pub media_forward: Option<std::sync::Arc<crate::link::media::Forward>>,
    /// The MCP server (`[mcp] enabled`); its UI routes answer "off" without it.
    pub mcp: Option<crate::mcp::Mcp>,
}

impl AppState {
    pub fn read_only_check(&self) -> crate::state::ReadOnlyCheck {
        self.read_only
            .clone()
            .unwrap_or_else(|| std::sync::Arc::new(crate::state::fs_readonly))
    }

    /// Build the video pipeline from the config, start WebRTC on it and
    /// publish the video state to control sockets through `ctrl`.
    pub fn start(
        cfg: &Config,
        ctrl: &crate::control::Control,
        mic: Option<crate::mic::Mic>,
    ) -> anyhow::Result<Self> {
        let Some(pipeline) = crate::video::from_config(&cfg.video)? else {
            tracing::warn!("no video pipeline; WebRTC is off");
            return Ok(Self {
                settings: std::sync::Arc::new(std::sync::Mutex::new(
                    video::VideoSettings::from_config(&cfg.video),
                )),
                presets: std::sync::Arc::new(cfg.video.presets.clone()),
                mjpeg: mjpeg::Hub::new(false, 1),
                mic,
                ..Self::default()
            });
        };
        let mjpeg_hub = mjpeg::Hub::new(
            cfg.video.mjpeg_passthrough,
            cfg.webrtc.max_sessions.max(1) as usize,
        );
        if cfg.video.mjpeg_passthrough {
            if let crate::video::Availability::No(r) = pipeline.handle().jpeg_availability() {
                tracing::info!("video: MJPEG passthrough unavailable: {r}");
            }
        }
        let video = pipeline.handle();
        let settings = video::VideoSettings::from_config(&cfg.video);
        settings.apply(&video);
        tokio::spawn(feed_video_state(
            video.clone(),
            ctrl.clone(),
            cfg.video.source.clone(),
        ));
        tokio::spawn(crate::video::bars::watch(pipeline.clone(), ctrl.clone()));
        let public_addrs = crate::remote::public::PublicAddrs::default();
        let audio = crate::audio::Audio::from_config(&cfg.audio, &cfg.video.device);
        match audio.as_ref().map(|a| a.status()) {
            None => tracing::info!("audio: off (audio.enabled = false)"),
            Some(st) => match (st.device, st.error) {
                (Some(d), _) => tracing::info!(
                    "audio: source {d}{}, opened while a viewer listens",
                    st.card.map_or(String::new(), |c| format!(" ({c})"))
                ),
                (None, e) => tracing::info!(
                    "audio: no source now ({}); looked up again when a viewer turns sound on",
                    e.unwrap_or_default()
                ),
            },
        }
        let webrtc = crate::webrtc::WebRtc::start(
            &cfg.webrtc,
            &cfg.video,
            settings.limits(),
            pipeline.clone(),
            audio.clone(),
            mic.clone(),
        )?
        .with_public(public_addrs.clone());
        match webrtc.tcp_port() {
            Some(t) => tracing::info!(
                "webrtc: media on udp port {}, ICE-TCP on tcp port {t}",
                webrtc.udp_port()
            ),
            None => tracing::info!("webrtc: media on udp port {}", webrtc.udp_port()),
        }
        Ok(Self {
            video: Some(video),
            webrtc: Some(webrtc),
            settings: std::sync::Arc::new(std::sync::Mutex::new(settings)),
            config_path: None,
            helper: false,
            save_warned: Default::default(),
            read_only: None,
            presets: std::sync::Arc::new(cfg.video.presets.clone()),
            pipeline: Some(pipeline),
            mjpeg: mjpeg_hub,
            // The same switch the capture source was given in `video::from_config`.
            jpeg_switch: crate::video::hw_jpeg::process_switch(
                crate::video::hw_jpeg::DecoderChoice::parse(&cfg.video.jpeg_decoder)
                    .unwrap_or(crate::video::hw_jpeg::DecoderChoice::Auto),
            ),
            // The same switch the pipeline's encoder was given in `video::from_config`.
            encoder_switch: crate::video::encoder_process_switch(&cfg.video),
            public_addrs,
            remote: None,
            nat: None,
            nat_control: None,
            audio,
            link: None,
            mic,
            camera: None,
            media: None,
            media_forward: None,
            mcp: None,
        })
    }
}

/// How long the picture has not changed, ms, as far as the running capture
/// knows: the encoder side (H.264 viewers) and the JPEG tap (MJPEG viewers)
/// each count from the last differing frame they saw (or from capture start);
/// the longer one is the better estimate. Independent of when a page connected.
fn picture_unchanged_ms(
    video: &crate::video::PipelineHandle,
    stats: &crate::video::Stats,
) -> Option<u64> {
    let tap = video
        .jpeg_tap()
        .filter(|_| stats.mjpeg_viewers > 0)
        .and_then(|t| t.unchanged_ms(crate::video::now_us()));
    stats.picture_unchanged_ms.max(tap)
}

/// Publish the pipeline's signal and frame size to control sockets when they
/// change. Polled: the pipeline has no change notification. While no viewer
/// is connected the pipeline is stopped: the signal is `idle` (nothing is
/// known about the device then), the last size stays.
async fn feed_video_state(
    video: crate::video::PipelineHandle,
    ctrl: crate::control::Control,
    source: String,
) {
    use crate::control::{VideoSignal, VideoState};
    // Until a viewer starts capture nothing is known about the target's signal.
    let idle = VideoState {
        source: source.clone(),
        signal: VideoSignal::Idle,
        width: 0,
        height: 0,
        still_s: 0,
        encoder_error: None,
    };
    ctrl.set_video(idle.clone());
    let mut last: Option<VideoState> = Some(idle);
    let mut tick = tokio::time::interval(std::time::Duration::from_millis(500));
    loop {
        tick.tick().await;
        let stats = video.stats();
        // Keep-awake's `on_stream`: someone watches (WebRTC and remote viewers take H.264,
        // MJPEG viewers the JPEG tap).
        ctrl.set_streaming(stats.h264_viewers + stats.mjpeg_viewers > 0);
        // The source's last signal is from when capture last ran: stale once
        // it stopped (a device unplugged since would still read "ok").
        let Some(signal) = stats
            .running
            .then(|| stats.signal.unwrap_or(crate::video::Signal::Ok))
        else {
            // Capture stopped or not started: report idle, once.
            let idle = VideoState {
                signal: VideoSignal::Idle,
                width: 0,
                height: 0,
                still_s: 0,
                encoder_error: stats.encoder_error.clone(),
                ..last.clone().unwrap_or_else(VideoState::placeholder)
            };
            if last.as_ref() != Some(&idle) {
                ctrl.set_video(idle.clone());
                last = Some(idle);
            }
            continue;
        };
        let (width, height) = video
            .latest_keyframe()
            .filter(|_| stats.h264_viewers > 0)
            .map(|f| (f.width, f.height))
            .or_else(|| {
                let f = video.jpeg_tap()?.latest()?;
                Some((f.width, f.height))
            })
            .or_else(|| video.latest_keyframe().map(|f| (f.width, f.height)))
            .or(last.as_ref().map(|l| (l.width, l.height)))
            .unwrap_or((0, 0));
        let state = VideoState {
            source: source.clone(),
            signal: VideoSignal::from(signal),
            width,
            height,
            still_s: crate::control::still_secs(picture_unchanged_ms(&video, &stats)),
            encoder_error: stats.encoder_error.clone(),
        };
        if last.as_ref() != Some(&state) {
            ctrl.set_video(state.clone());
            last = Some(state);
        }
    }
}

/// Routes that need no running services.
#[allow(dead_code)] // used by tests
pub fn router() -> Router {
    router_with(&AppState::default())
}

pub fn router_with(state: &AppState) -> Router {
    let mut r = Router::new()
        .route("/api/health", get(health))
        .route("/", get(index))
        // The app shell shows the login and first-run forms itself, by path.
        .route("/login", get(index))
        .route("/{*path}", get(asset));
    if let Some(w) = &state.webrtc {
        r = r.merge(crate::webrtc::routes(w.clone()));
    }
    if let Some(rm) = &state.remote {
        r = r.merge(crate::remote::routes(rm.clone()));
    }
    if let Some(n) = &state.nat {
        r = r.merge(crate::nat::routes(n.clone()));
    }
    if let Some(l) = &state.link {
        r = r.merge(crate::link::primary::routes(l.clone()));
    }
    r.merge(media_routes(state))
        .merge(crate::mcp::ui_routes(state.mcp.clone()))
        .merge(ca_routes(state))
        .merge(crate::audio::routes(state.audio.clone()))
        .merge(crate::mic::routes(state.mic.clone()))
        .merge(crate::camera::routes(state.camera.clone()))
        .merge(video::routes(state.clone()))
}

/// The `/api/media` routes: this device's drive, or the USB helper's over the link.
pub fn media_routes(state: &AppState) -> Router {
    match &state.media_forward {
        Some(f) => crate::link::media::routes(f.clone()),
        None => crate::media::routes(state.media.clone()),
    }
}

type ConfigDir = Option<std::path::PathBuf>;

fn config_dir(config_path: &std::path::Path) -> std::path::PathBuf {
    config_path
        .parent()
        .filter(|d| !d.as_os_str().is_empty())
        .unwrap_or(std::path::Path::new("."))
        .to_owned()
}

/// `GET /ca.crt` (DER) and `GET /ca.mobileconfig` (Apple profile): the PUBLIC certificate of the
/// local CA (`unkvm tls init-ca`), without login, since a device needs it before it can trust
/// the site. 404 without a CA. The CA key is never read here. `GET /api/tls`: state of the CA
/// and the HTTPS certificate (login required, as every /api route).
fn ca_routes(state: &AppState) -> Router {
    Router::new()
        .route("/ca.crt", get(ca_crt))
        .route("/ca.mobileconfig", get(ca_profile))
        .route("/api/tls", get(tls_status))
        .with_state(state.config_path.as_deref().map(config_dir))
}

fn download(body: Vec<u8>, ctype: &'static str, filename: &'static str) -> Response {
    let mut r = Response::new(Body::from(body));
    let h = r.headers_mut();
    h.insert(header::CONTENT_TYPE, HeaderValue::from_static(ctype));
    h.insert(
        header::CONTENT_DISPOSITION,
        HeaderValue::from_str(&format!("attachment; filename=\"{filename}\"")).unwrap(),
    );
    h.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-cache"));
    r
}

async fn ca_crt(State(dir): State<ConfigDir>) -> Response {
    match dir.and_then(|d| localca::ca_der(&d)) {
        Some(der) => download(der, "application/x-x509-ca-cert", "unkvm-ca.crt"),
        None => StatusCode::NOT_FOUND.into_response(),
    }
}

async fn ca_profile(State(dir): State<ConfigDir>) -> Response {
    match dir.and_then(|d| localca::ca_der(&d)) {
        Some(der) => download(
            localca::mobileconfig(&der).into_bytes(),
            "application/x-apple-aspen-config",
            "unkvm-ca.mobileconfig",
        ),
        None => StatusCode::NOT_FOUND.into_response(),
    }
}

async fn tls_status(State(dir): State<ConfigDir>) -> Json<localca::Status> {
    Json(localca::status(
        &dir.unwrap_or_else(|| ".".into()),
        localca::now_unix(),
    ))
}

/// The full app without running services (tests).
#[allow(dead_code)]
pub fn app(auth: auth::Auth, ctrl: crate::control::Control) -> Router {
    app_with(auth, ctrl, &AppState::default())
}

/// The full app: [`router_with`] plus the control and login routes, behind
/// the auth guard.
pub fn app_with(auth: auth::Auth, ctrl: crate::control::Control, state: &AppState) -> Router {
    let routes = router_with(state)
        .merge(save::routes(state.clone(), ctrl.clone()))
        .merge(crate::control::routes(ctrl));
    auth::protect(routes, auth)
}

/// Run the server until `shutdown` resolves. `config_path` locates the config file, which
/// the first-run password is written to and the generated certificate sits beside.
pub async fn run(
    cfg: &Config,
    config_path: &std::path::Path,
    ctrl: crate::control::Control,
    state: AppState,
    shutdown: impl std::future::Future<Output = ()>,
) -> anyhow::Result<()> {
    let auth = auth::Auth::new(&cfg.auth, Some(config_path.to_owned()));
    if crate::state::fs_readonly(config_path) {
        tracing::info!("config filesystem is read-only: runtime settings are kept in memory only");
    }
    if auth.password_set() {
        auth::password::warn_if_readable(config_path, "config file");
    } else {
        tracing::warn!(
            "no password set: the first browser to connect chooses it (or run `unkvm passwd`)"
        );
    }
    auth.spawn_reaper();
    let dir = config_path
        .parent()
        .filter(|d| !d.as_os_str().is_empty())
        .unwrap_or(std::path::Path::new("."));
    // Before the remote identity: this generates the key pair it derives from.
    let tls_cfg = if cfg.tls.enabled {
        let c = tls::load_config(&cfg.tls, dir)?;
        if cfg.tls.cert.is_empty() {
            localca::log_status(dir);
        }
        Some(c)
    } else {
        None
    };
    let store = crate::remote::settings::Store::new(
        Some(config_path.to_owned()),
        state.read_only_check(),
        cfg,
    );
    let remote = crate::remote::Remote::setup(
        cfg,
        dir,
        state.webrtc.clone(),
        state.public_addrs.clone(),
        state.nat_control.clone(),
        store,
    );
    if let Some(l) = &state.link {
        remote.set_link(l.accept());
    }
    let mut state = AppState {
        config_path: Some(config_path.to_owned()),
        remote: Some(remote.clone()),
        ..state
    };
    let mcp = cfg.mcp.enabled.then(|| {
        let deps = crate::mcp::tools::Deps {
            ctrl: ctrl.clone(),
            pipeline: state.pipeline.clone(),
            media: media_routes(&state),
            video: Some(state.clone()),
        };
        let port = cfg
            .server
            .listen
            .rsplit(':')
            .next()
            .and_then(|p| p.parse().ok())
            .unwrap_or(443);
        let scheme = if cfg.tls.enabled { "https" } else { "http" };
        let m = crate::mcp::Mcp::new(&cfg.mcp, dir, deps, scheme, port);
        m.spawn_reaper();
        m
    });
    state.mcp = mcp.clone();
    let app = app_with(auth.clone(), ctrl.clone(), &state);
    // `/mcp` is served beside the UI but outside its login guard, and not through the remote
    // tunnel (MCP clients connect directly).
    let served = match &mcp {
        Some(m) => app.clone().merge(crate::mcp::routes(m.clone())),
        None => app.clone(),
    };
    remote
        .start(
            app.clone(),
            auth.clone(),
            ctrl,
            mjpeg::Source::of(&state),
            state.camera.clone(),
        )
        .await;

    let listener = tokio::net::TcpListener::bind(&cfg.server.listen).await?;
    let local = listener.local_addr()?;
    if let Some(m) = &mcp {
        let scheme = if cfg.tls.enabled { "https" } else { "http" };
        tracing::info!(
            "mcp: MCP server on {scheme}://{local}/mcp ({} token(s), pairing {})",
            m.token_names().len(),
            if cfg.mcp.pairing { "on" } else { "off" }
        );
    }
    let main = if let Some(tls_cfg) = tls_cfg {
        tracing::info!("listening on https://{local}");
        tokio::spawn(tls::serve(listener, tls_cfg, served))
    } else {
        tracing::warn!(
            "TLS disabled: serving plain HTTP on {local}; only use this behind a TLS-terminating proxy"
        );
        tokio::spawn(async move {
            let svc = served.into_make_service_with_connect_info::<SocketAddr>();
            if let Err(e) = axum::serve(listener, svc).await {
                tracing::error!("server: {e}");
            }
        })
    };

    if let (Some(m), false) = (&mcp, cfg.mcp.http_listen.is_empty()) {
        let l = tokio::net::TcpListener::bind(&cfg.mcp.http_listen).await?;
        tracing::info!(
            "mcp: MCP server also on plain http://{}/mcp (mcp.http_listen)",
            l.local_addr()?
        );
        let svc = crate::mcp::routes(m.clone()).into_make_service_with_connect_info::<SocketAddr>();
        tokio::spawn(async move {
            if let Err(e) = axum::serve(l, svc).await {
                tracing::error!("mcp http server: {e}");
            }
        });
    }

    if !cfg.server.redirect_listen.is_empty() {
        let l = tokio::net::TcpListener::bind(&cfg.server.redirect_listen).await?;
        tracing::info!("redirecting http://{} to HTTPS", l.local_addr()?);
        let port = local.port();
        let r = Router::new().fallback(move |req: Request| redirect(req, port));
        tokio::spawn(async move {
            if let Err(e) = axum::serve(l, r).await {
                tracing::error!("redirect server: {e}");
            }
        });
    }

    tokio::select! {
        _ = shutdown => {}
        r = main => r?,
    }
    Ok(())
}

async fn redirect(req: Request, https_port: u16) -> Response {
    let host = req
        .headers()
        .get(header::HOST)
        .and_then(|h| h.to_str().ok())
        .unwrap_or("");
    // Drop any port; keep IPv6 brackets.
    let name = match host.rfind(':') {
        Some(i) if !host[i..].contains(']') => &host[..i],
        _ => host,
    };
    let valid = !name.is_empty()
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "-.[]:".contains(c));
    if !valid {
        return StatusCode::BAD_REQUEST.into_response();
    }
    let port = if https_port == 443 {
        String::new()
    } else {
        format!(":{https_port}")
    };
    let pq = req
        .uri()
        .path_and_query()
        .map(|p| p.as_str())
        .unwrap_or("/");
    Redirect::permanent(&format!("https://{name}{port}{pq}")).into_response()
}

async fn health() -> Json<Value> {
    Json(json!({ "status": "ok", "version": env!("CARGO_PKG_VERSION") }))
}

async fn index() -> Response {
    serve("index.html")
}

async fn asset(Path(path): Path<String>) -> Response {
    serve(&path)
}

fn serve(path: &str) -> Response {
    match Assets::get(path) {
        Some(f) => {
            let mime = if path.ends_with(".webmanifest") {
                "application/manifest+json".to_owned()
            } else {
                mime_guess::from_path(path)
                    .first_or_octet_stream()
                    .to_string()
            };
            // Built files under assets/ carry a content hash in their name.
            let cache = if path.starts_with("assets/") {
                "public, max-age=31536000, immutable"
            } else {
                "no-cache"
            };
            let mut res = (
                [
                    (header::CONTENT_TYPE, mime),
                    (header::CACHE_CONTROL, cache.to_owned()),
                ],
                f.data,
            )
                .into_response();
            if path == "sw.js" {
                // The worker controls the whole site, and the browser must see a new one at once.
                res.headers_mut()
                    .insert("service-worker-allowed", HeaderValue::from_static("/"));
            }
            if path.ends_with(".html") {
                // Nothing is loaded from outside; inline styles only (Svelte sets some).
                res.headers_mut().insert(
                    header::CONTENT_SECURITY_POLICY,
                    HeaderValue::from_static(CSP),
                );
            }
            res
        }
        None => StatusCode::NOT_FOUND.into_response(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{body::Body, http::Request};
    use http_body_util::BodyExt;
    use tower::ServiceExt;

    async fn get_body(uri: &str) -> (StatusCode, String) {
        let r = router()
            .oneshot(Request::get(uri).body(Body::empty()).unwrap())
            .await
            .unwrap();
        let s = r.status();
        let b = r.into_body().collect().await.unwrap().to_bytes();
        (s, String::from_utf8_lossy(&b).into_owned())
    }

    #[tokio::test]
    async fn health_has_version() {
        let (s, b) = get_body("/api/health").await;
        assert_eq!(s, StatusCode::OK);
        assert!(b.contains(env!("CARGO_PKG_VERSION")));
    }

    #[tokio::test]
    async fn index_served() {
        let (s, b) = get_body("/").await;
        assert_eq!(s, StatusCode::OK);
        assert!(b.contains("unkvm"));
    }

    #[tokio::test]
    async fn login_serves_the_app_shell() {
        let (s, b) = get_body("/login").await;
        assert_eq!(s, StatusCode::OK);
        assert!(b.contains(r#"id="app""#));
    }

    #[tokio::test]
    async fn built_assets_are_served_and_cached() {
        let (_, html) = get_body("/").await;
        let js = html
            .split('"')
            .find(|p| p.starts_with("/assets/") && p.ends_with(".js"))
            .expect("index.html references a script");
        let r = router()
            .oneshot(Request::get(js).body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::OK);
        assert!(r.headers()[header::CACHE_CONTROL]
            .to_str()
            .unwrap()
            .contains("immutable"));
    }

    #[tokio::test]
    async fn html_has_a_closed_csp_and_no_external_urls() {
        let r = router()
            .oneshot(Request::get("/").body(Body::empty()).unwrap())
            .await
            .unwrap();
        let csp = r.headers()[header::CONTENT_SECURITY_POLICY]
            .to_str()
            .unwrap();
        assert!(csp.contains("default-src 'self'"));
        let (_, html) = get_body("/").await;
        assert!(!html.contains("http://") && !html.contains("https://"));
    }

    async fn head(uri: &str) -> Response {
        router()
            .oneshot(Request::get(uri).body(Body::empty()).unwrap())
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn service_worker_is_served_for_the_whole_site_and_never_cached() {
        let r = head("/sw.js").await;
        assert_eq!(r.status(), StatusCode::OK);
        assert_eq!(r.headers()[header::CACHE_CONTROL], "no-cache");
        assert_eq!(r.headers()["service-worker-allowed"], "/");
        let ct = r.headers()[header::CONTENT_TYPE].to_str().unwrap();
        assert!(ct.contains("javascript"), "content type {ct}");
        let b = r.into_body().collect().await.unwrap().to_bytes();
        let js = String::from_utf8_lossy(&b);
        assert!(
            !js.contains("version:\"dev\""),
            "worker without a build list"
        );
        assert!(js.contains("/index.html"));
    }

    #[tokio::test]
    async fn manifest_and_icons_are_served() {
        let r = head("/manifest.webmanifest").await;
        assert_eq!(r.status(), StatusCode::OK);
        assert_eq!(
            r.headers()[header::CONTENT_TYPE],
            "application/manifest+json"
        );
        assert_eq!(r.headers()[header::CACHE_CONTROL], "no-cache");
        let b = r.into_body().collect().await.unwrap().to_bytes();
        let m: Value = serde_json::from_slice(&b).unwrap();
        assert_eq!(m["scope"], "/");
        assert_eq!(m["display"], "standalone");
        for icon in [
            "/icon-192.png",
            "/icon-512.png",
            "/icon-maskable-512.png",
            "/apple-touch-icon.png",
        ] {
            let r = head(icon).await;
            assert_eq!(r.status(), StatusCode::OK, "{icon}");
            assert_eq!(r.headers()[header::CONTENT_TYPE], "image/png");
        }
    }

    #[tokio::test]
    async fn missing_is_404() {
        assert_eq!(get_body("/nope").await.0, StatusCode::NOT_FOUND);
    }
}
