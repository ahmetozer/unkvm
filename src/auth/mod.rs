// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Ahmet OZER

//! Login, sessions and the access guard.
//!
//! # Protecting routes (for the WebRTC, control-socket and UI tasks)
//!
//! [`protect`] wraps the whole app (`web::app` does this for `web::router()`), so
//! protection is the default, not something each route opts into:
//!
//! - Every `/api/*` route needs a login session, except `GET /api/health` and
//!   `POST /api/login` (and `POST /api/setup` before a password exists). Put new
//!   API routes, `POST /api/webrtc/offer` included, under `/api/` in
//!   `web::router()` and they are protected with no further code. Unknown
//!   `/api/*` paths also answer 401 rather than 404.
//! - Every request carrying an `Upgrade` header (WebSocket) needs a session
//!   *and* an `Origin` whose host matches `Host`, wherever its path is.
//! - Any method other than GET/HEAD needs a session outside `/api/` too, and is
//!   refused if it carries a cross-origin `Origin` header (CSRF).
//! - Before a password is set, only `GET /api/health`, `POST /api/setup` and the
//!   first-run page are reachable; everything else gets 403 `setup_required`.
//! - Plain GETs outside `/api/` (static UI files) are public; `/` and
//!   `/index.html` redirect to `/login` without a session.
//!
//! In a handler, take the login session with the [`Session`] extractor:
//!
//! ```ignore
//! async fn control_ws(session: auth::Session, ws: WebSocketUpgrade) -> Response {
//!     ws.on_upgrade(move |mut sock| async move {
//!         loop {
//!             tokio::select! {
//!                 _ = session.closed() => break,          // logout or idle timeout
//!                 msg = sock.recv() => { session.touch(); /* ... */ }
//!             }
//!         }
//!     })
//! }
//! ```
//!
//! `Session::closed()` is the session-ended hook: it resolves on logout, idle
//! timeout or eviction, and every WebRTC peer connection and control socket
//! created under that session must `select!` on it and shut down. Long-lived
//! transports call `Session::touch()` on browser activity so an open session
//! is not timed out while in use.

pub mod password;
mod persist;
mod ratelimit;
mod session;

#[cfg(test)]
mod tests;

pub use session::Session;

use crate::config;
use axum::{
    async_trait,
    extract::{ConnectInfo, DefaultBodyLimit, FromRequestParts, Request, State},
    http::{header, request::Parts, HeaderMap, HeaderValue, Method, StatusCode},
    middleware::{self, Next},
    response::{IntoResponse, Redirect, Response},
    routing::{get, post},
    Json, Router,
};
use serde::Deserialize;
use serde_json::json;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

pub const COOKIE: &str = "unkvm_session";

#[derive(Clone)]
pub struct Auth(Arc<Inner>);

struct Inner {
    /// PHC string; empty until a password is set.
    password_hash: RwLock<String>,
    /// Where `/api/setup` writes the hash. None: memory only (tests).
    config_path: Option<PathBuf>,
    sessions: session::Store,
    limiter: Mutex<ratelimit::Limiter>,
    /// One argon2 computation at a time: bounds memory (19 MiB each) and CPU.
    hash_permit: tokio::sync::Semaphore,
    setup_lock: tokio::sync::Mutex<()>,
    params: argon2::Params,
}

/// The token of the session that authenticated this request (for logout).
#[derive(Clone)]
struct CurrentToken(String);

impl Auth {
    pub fn new(cfg: &config::Auth, config_path: Option<PathBuf>) -> Self {
        Self::with_params(cfg, config_path, password::params())
    }

    pub(crate) fn with_params(
        cfg: &config::Auth,
        config_path: Option<PathBuf>,
        params: argon2::Params,
    ) -> Self {
        let hash = cfg.password_hash.trim().to_owned();
        // The session secret lives beside the config file, never in it.
        let dir = config_path.as_deref().map(|p| match p.parent() {
            Some(d) if !d.as_os_str().is_empty() => d,
            _ => std::path::Path::new("."),
        });
        let sessions = session::Store::open(
            Duration::from_secs(cfg.session_idle_timeout_secs.max(1)),
            dir,
            hash.as_bytes(),
        );
        Self(Arc::new(Inner {
            password_hash: RwLock::new(hash),
            config_path,
            sessions,
            limiter: Mutex::new(ratelimit::Limiter::default()),
            hash_permit: tokio::sync::Semaphore::new(1),
            setup_lock: tokio::sync::Mutex::new(()),
            params,
        }))
    }

    /// Live login sessions (tests).
    #[cfg(test)]
    pub fn session_count(&self) -> usize {
        self.0.sessions.len()
    }

    pub fn password_set(&self) -> bool {
        !self.0.password_hash.read().unwrap().is_empty()
    }

    /// End idle and expired sessions every 30 s (also checked on every request).
    pub fn spawn_reaper(&self) {
        let a = self.clone();
        tokio::spawn(async move {
            let mut t = tokio::time::interval(Duration::from_secs(30));
            loop {
                t.tick().await;
                a.0.sessions.reap();
            }
        });
    }

    fn routes(&self) -> Router {
        Router::new()
            .route("/api/login", post(login))
            .route("/api/logout", post(logout))
            .route("/api/setup", post(setup))
            .route("/api/session", get(session_info))
            .layer(DefaultBodyLimit::max(4096))
            .with_state(self.clone())
    }

    /// The login session of a token (as in the cookie), if it is live. For
    /// transports that carry the token themselves (the remote tunnel).
    pub fn session_for(&self, token: &str) -> Option<Session> {
        self.0.sessions.get(token)
    }

    /// End a login session by its token (as logout does).
    pub fn end_session(&self, token: &str) -> bool {
        self.0.sessions.remove(token)
    }

    /// Whether two tokens belong to the same login (one is a refresh of the other).
    pub fn same_login(&self, a: &str, b: &str) -> bool {
        self.0.sessions.same_login(a, b)
    }

    /// Feed the stored password record (PHC string) to `f`, e.g. as key
    /// derivation input, so that anything derived changes with the password.
    /// None while no password is set.
    pub fn with_password_record<R>(&self, f: impl FnOnce(&[u8]) -> R) -> Option<R> {
        let h = self.0.password_hash.read().unwrap();
        (!h.is_empty()).then(|| f(h.as_bytes()))
    }

    /// Replace the password record (tests: "the password was changed").
    #[cfg(test)]
    pub(crate) fn set_password_hash(&self, hash: String) {
        self.0.sessions.set_password(hash.as_bytes());
        *self.0.password_hash.write().unwrap() = hash;
    }

    /// The login rate limit, for other ways to log in (remote resume tokens):
    /// `Err(retry_after)` while `ip` is locked out.
    pub fn limit_check(&self, ip: std::net::IpAddr) -> Result<(), Duration> {
        self.0.limiter.lock().unwrap().check(ip, Instant::now())
    }

    /// Count a failed attempt; the lockout it started, if any.
    pub fn limit_failure(&self, ip: std::net::IpAddr) -> Option<Duration> {
        self.0.limiter.lock().unwrap().failure(ip, Instant::now())
    }

    pub fn limit_success(&self, ip: std::net::IpAddr) {
        self.0.limiter.lock().unwrap().success(ip);
    }

    /// Start a login session: the response a successful login gives
    /// (Set-Cookie and `{"ok": true}`), with `extra` fields merged in.
    pub fn login_response(&self, extra: serde_json::Value) -> Response {
        let mut r = logged_in(self);
        if r.status() == StatusCode::OK {
            let mut body = json!({ "ok": true });
            if let (Some(b), serde_json::Value::Object(e)) = (body.as_object_mut(), extra) {
                b.extend(e);
            }
            *r.body_mut() = axum::body::Body::from(body.to_string());
        }
        r
    }

    /// The request's login: its token, its session and, when due, a resealed token.
    fn session_from(&self, headers: &HeaderMap) -> Option<(String, Session, Option<String>)> {
        cookie_values(headers).find_map(|t| {
            self.0
                .sessions
                .check(t)
                .map(|(s, refresh)| (t.to_owned(), s, refresh))
        })
    }
}

/// Add the login routes to `app` and put the whole of it behind the guard.
pub fn protect(app: Router, auth: Auth) -> Router {
    app.merge(auth.routes())
        .layer(middleware::from_fn_with_state(auth, guard))
}

#[async_trait]
impl<S: Send + Sync> FromRequestParts<S> for Session {
    type Rejection = Response;

    async fn from_request_parts(parts: &mut Parts, _: &S) -> Result<Self, Self::Rejection> {
        parts
            .extensions
            .get::<Session>()
            .cloned()
            .ok_or_else(|| err(StatusCode::UNAUTHORIZED, "login required"))
    }
}

pub(crate) fn err(status: StatusCode, msg: &str) -> Response {
    (status, Json(json!({ "error": msg }))).into_response()
}

fn cookie_values(headers: &HeaderMap) -> impl Iterator<Item = &str> {
    headers
        .get_all(header::COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(';'))
        .filter_map(|c| {
            let (k, v) = c.trim().split_once('=')?;
            (k == COOKIE).then_some(v)
        })
}

fn is_upgrade(headers: &HeaderMap) -> bool {
    headers.contains_key(header::UPGRADE)
}

fn strip_default_port<'a>(authority: &'a str, scheme: &str) -> &'a str {
    let default = match scheme {
        "https" => ":443",
        "http" => ":80",
        _ => return authority,
    };
    authority.strip_suffix(default).unwrap_or(authority)
}

/// None: no Origin header. Some(true): its host and port equal the Host header.
fn origin_matches(headers: &HeaderMap) -> Option<bool> {
    let origin = headers.get(header::ORIGIN)?;
    let check = || {
        let origin = origin.to_str().ok()?.to_ascii_lowercase();
        let (scheme, authority) = origin.split_once("://")?;
        if authority.is_empty() || authority.contains('/') {
            return None;
        }
        let host = headers
            .get(header::HOST)?
            .to_str()
            .ok()?
            .to_ascii_lowercase();
        Some(strip_default_port(authority, scheme) == strip_default_port(&host, scheme))
    };
    Some(check().unwrap_or(false))
}

/// The middleware behind [`protect`]; see the module docs for the rules.
async fn guard(State(auth): State<Auth>, req: Request, next: Next) -> Response {
    let api = {
        let p = req.uri().path();
        p == "/api" || p.starts_with("/api/")
    };
    // WebSocket refusals are invisible in the browser UI; say why in the log.
    let upgrade = is_upgrade(req.headers()).then(|| {
        let h = |n| {
            req.headers()
                .get(n)
                .and_then(|v| v.to_str().ok())
                .unwrap_or("-")
                .to_owned()
        };
        (
            req.uri().path().to_owned(),
            h(header::ORIGIN),
            h(header::HOST),
        )
    });
    let mut res = decide(auth, req, next).await;
    if let Some((path, origin, host)) = upgrade {
        let st = res.status();
        if st.is_client_error() || st.is_server_error() {
            tracing::info!(
                "auth: refused WebSocket upgrade of {path}: {st} (Origin {origin}, Host {host})"
            );
        }
    }
    let h = res.headers_mut();
    for (k, v) in [
        (header::X_FRAME_OPTIONS, "DENY"),
        (header::CONTENT_SECURITY_POLICY, "frame-ancestors 'none'"),
        (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
        (header::REFERRER_POLICY, "no-referrer"),
    ] {
        h.entry(k).or_insert(HeaderValue::from_static(v));
    }
    if api {
        h.entry(header::CACHE_CONTROL)
            .or_insert(HeaderValue::from_static("no-store"));
    }
    res
}

async fn decide(auth: Auth, mut req: Request, next: Next) -> Response {
    let path = req.uri().path().to_owned();
    let method = req.method().clone();
    let headers = req.headers();
    let api = path == "/api" || path.starts_with("/api/");
    let upgrade = is_upgrade(headers);
    let safe = method == Method::GET || method == Method::HEAD;
    let origin = origin_matches(headers);

    // Cross-origin state changes are refused before anything else (CSRF).
    if !safe && origin == Some(false) {
        return err(StatusCode::FORBIDDEN, "cross-origin request refused");
    }

    if !auth.password_set() {
        return match (method.as_str(), path.as_str()) {
            ("GET" | "HEAD", "/api/health") if !upgrade => next.run(req).await,
            ("POST", "/api/setup") if !upgrade => next.run(req).await,
            // The UI shell is public; it asks /api/session and shows the first-run form.
            _ if safe && !api && !upgrade => next.run(req).await,
            _ => err(StatusCode::FORBIDDEN, "setup_required"),
        };
    }

    let public = !upgrade
        && matches!(
            (method.as_str(), path.as_str()),
            ("GET" | "HEAD", "/api/health")
                | ("POST", "/api/login")
                | ("POST", "/api/remote/resume")
        );
    let current = auth.session_from(headers);

    if public {
        return next.run(req).await;
    }
    if api || upgrade || !safe {
        let Some((token, session, refresh)) = current else {
            return err(StatusCode::UNAUTHORIZED, "login required");
        };
        if upgrade && origin != Some(true) {
            return err(StatusCode::FORBIDDEN, "cross-origin upgrade refused");
        }
        req.extensions_mut().insert(session);
        req.extensions_mut().insert(CurrentToken(token));
        return with_refresh(next.run(req).await, refresh);
    }
    // Static UI files: public, but the app shell sends you to log in first.
    let mut refresh = None;
    match current {
        Some((token, session, r)) => {
            req.extensions_mut().insert(session);
            req.extensions_mut().insert(CurrentToken(token));
            refresh = r;
        }
        None if path == "/" || path == "/index.html" => {
            return Redirect::to("/login").into_response();
        }
        None => {}
    }
    with_refresh(next.run(req).await, refresh)
}

/// The sliding idle timeout: a resealed token goes back as the cookie, unless the handler
/// set the cookie itself (login, logout).
fn with_refresh(mut res: Response, refresh: Option<String>) -> Response {
    let Some(token) = refresh else { return res };
    let sets_ours = res
        .headers()
        .get_all(header::SET_COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .any(|v| v.trim_start().starts_with(&format!("{COOKIE}=")));
    if !sets_ours {
        res.headers_mut()
            .append(header::SET_COOKIE, session_cookie(&token));
    }
    res
}

#[derive(Deserialize)]
struct PasswordBody {
    password: String,
}

fn session_cookie(token: &str) -> HeaderValue {
    HeaderValue::from_str(&format!(
        "{COOKIE}={token}; Path=/; HttpOnly; Secure; SameSite=Strict"
    ))
    .expect("hex token is a valid header value")
}

fn logged_in(auth: &Auth) -> Response {
    match auth.0.sessions.create() {
        Ok((token, _)) => (
            [(header::SET_COOKIE, session_cookie(&token))],
            Json(json!({ "ok": true })),
        )
            .into_response(),
        Err(e) => {
            tracing::error!("creating session: {e}");
            err(StatusCode::INTERNAL_SERVER_ERROR, "internal error")
        }
    }
}

pub(crate) fn too_many(wait: Duration) -> Response {
    let secs = wait.as_secs() + u64::from(wait.subsec_nanos() > 0);
    let mut r = err(
        StatusCode::TOO_MANY_REQUESTS,
        "too many failed attempts; try again later",
    );
    r.headers_mut()
        .insert(header::RETRY_AFTER, HeaderValue::from(secs));
    r
}

async fn login(
    State(auth): State<Auth>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    Json(body): Json<PasswordBody>,
) -> Response {
    // Serialise attempts: the limiter decision and the argon2 work happen one
    // at a time, so parallel requests cannot all slip past the check.
    let _permit = auth.0.hash_permit.acquire().await.expect("never closed");
    let ip = peer.ip();
    if let Err(wait) = auth.0.limiter.lock().unwrap().check(ip, Instant::now()) {
        return too_many(wait);
    }
    let hash = auth.0.password_hash.read().unwrap().clone();
    let pw = body.password;
    let ok = tokio::task::spawn_blocking(move || password::verify(&pw, &hash))
        .await
        .unwrap_or(false);
    if !ok {
        let lock = auth.0.limiter.lock().unwrap().failure(ip, Instant::now());
        tracing::warn!("failed login from {ip}");
        return match lock {
            Some(wait) => too_many(wait),
            None => err(StatusCode::UNAUTHORIZED, "wrong password"),
        };
    }
    auth.0.limiter.lock().unwrap().success(ip);
    tracing::info!("login from {ip}");
    logged_in(&auth)
}

async fn logout(
    State(auth): State<Auth>,
    _session: Session,
    token: Option<axum::Extension<CurrentToken>>,
) -> Response {
    if let Some(axum::Extension(CurrentToken(t))) = token {
        auth.0.sessions.remove(&t);
    }
    (
        StatusCode::NO_CONTENT,
        [(
            header::SET_COOKIE,
            HeaderValue::from_str(&format!(
                "{COOKIE}=; Path=/; HttpOnly; Secure; SameSite=Strict; Max-Age=0"
            ))
            .expect("valid header"),
        )],
    )
        .into_response()
}

/// `refresh_s`: how often a page that is open but makes no other HTTP request should ask
/// again, so its cookie keeps sliding (the control socket alone cannot set a cookie).
async fn session_info(State(auth): State<Auth>, _session: Session) -> Response {
    let step = auth.0.sessions.refresh_step().as_secs().max(1);
    Json(json!({ "authenticated": true, "refresh_s": step })).into_response()
}

async fn setup(State(auth): State<Auth>, Json(body): Json<PasswordBody>) -> Response {
    if let Err(m) = password::check_policy(&body.password) {
        return err(StatusCode::BAD_REQUEST, m);
    }
    let _g = auth.0.setup_lock.lock().await;
    if auth.password_set() {
        return err(StatusCode::CONFLICT, "password already set");
    }
    let _permit = auth.0.hash_permit.acquire().await.expect("never closed");
    let params = auth.0.params.clone();
    let pw = body.password;
    let hash = match tokio::task::spawn_blocking(move || password::hash(&pw, &params)).await {
        Ok(Ok(h)) => h,
        other => {
            tracing::error!("hashing password failed: {other:?}");
            return err(StatusCode::INTERNAL_SERVER_ERROR, "internal error");
        }
    };
    if let Some(path) = auth.0.config_path.clone() {
        let h = hash.clone();
        let stored =
            tokio::task::spawn_blocking(move || crate::state::store_password(&path, &h)).await;
        match stored {
            Ok(Ok(())) => {}
            other => {
                tracing::error!("saving password hash failed: {other:?}");
                return err(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "Cannot save the password: the disk is read-only. Remount it read-write \
                     (mount -o remount,rw /), then try again.",
                );
            }
        }
    }
    auth.0.sessions.set_password(hash.as_bytes());
    *auth.0.password_hash.write().unwrap() = hash;
    tracing::info!("first-run password set");
    logged_in(&auth)
}
