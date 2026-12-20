// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Ahmet OZER

//! Acceptance tests for the guard, login, logout hook, first run and HTTPS.

use super::*;
use axum::{
    body::Body,
    extract::{connect_info::MockConnectInfo, ws::WebSocketUpgrade},
    http::Request as HttpRequest,
};
use http_body_util::BodyExt;
use rustls::pki_types::pem::PemObject;
use std::sync::Arc;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tower::ServiceExt;

const PW: &str = "correct horse battery";
const HOST: &str = "kvm.test";

fn cheap() -> argon2::Params {
    argon2::Params::new(256, 1, 1, None).unwrap()
}

fn auth_with_password() -> Auth {
    let cfg = config::Auth {
        password_hash: password::hash(PW, &cheap()).unwrap(),
        ..Default::default()
    };
    Auth::with_params(&cfg, None, cheap())
}

type Grabbed = Arc<Mutex<Option<Session>>>;

/// A stand-in for later tasks' routes: a protected API route that hands its
/// session to the test, and a WebSocket endpoint.
fn test_app(auth: Auth, grabbed: Grabbed) -> Router {
    let inner = crate::web::router()
        .route(
            "/api/grab",
            get(move |s: Session| async move {
                *grabbed.lock().unwrap() = Some(s);
                "ok"
            }),
        )
        .route(
            "/api/ws",
            get(|_s: Session, ws: WebSocketUpgrade| async move { ws.on_upgrade(|_sock| async {}) }),
        );
    protect(inner, auth)
}

fn mock(app: Router) -> Router {
    app.layer(MockConnectInfo(SocketAddr::from(([192, 0, 2, 7], 5555))))
}

struct Resp {
    status: StatusCode,
    headers: HeaderMap,
    body: String,
}

async fn send(app: &Router, req: HttpRequest<Body>) -> Resp {
    let r = app.clone().oneshot(req).await.unwrap();
    let status = r.status();
    let headers = r.headers().clone();
    let b = r.into_body().collect().await.unwrap().to_bytes();
    Resp {
        status,
        headers,
        body: String::from_utf8_lossy(&b).into_owned(),
    }
}

fn req(method: &str, uri: &str) -> axum::http::request::Builder {
    HttpRequest::builder()
        .method(method)
        .uri(uri)
        .header(header::HOST, HOST)
}

fn json_body(pw: &str) -> Body {
    Body::from(json!({ "password": pw }).to_string())
}

async fn login_req(app: &Router, pw: &str) -> Resp {
    send(
        app,
        req("POST", "/api/login")
            .header(header::CONTENT_TYPE, "application/json")
            .body(json_body(pw))
            .unwrap(),
    )
    .await
}

fn cookie_of(r: &Resp) -> String {
    let c = r.headers[header::SET_COOKIE].to_str().unwrap();
    c.split(';').next().unwrap().to_owned()
}

fn ws_req(uri: &str, origin: &str) -> axum::http::request::Builder {
    req("GET", uri)
        .header(header::CONNECTION, "upgrade")
        .header(header::UPGRADE, "websocket")
        .header(header::SEC_WEBSOCKET_VERSION, "13")
        .header(header::SEC_WEBSOCKET_KEY, "dGhlIHNhbXBsZSBub25jZQ==")
        .header(header::ORIGIN, origin)
}

#[tokio::test]
async fn unauthenticated_requests_get_401() {
    let app = mock(test_app(auth_with_password(), Grabbed::default()));
    let r = send(&app, req("GET", "/api/grab").body(Body::empty()).unwrap()).await;
    assert_eq!(r.status, StatusCode::UNAUTHORIZED);
    // Not registered yet (a later task adds it): still 401, never reachable.
    let r = send(
        &app,
        req("POST", "/api/webrtc/offer")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from("{}"))
            .unwrap(),
    )
    .await;
    assert_eq!(r.status, StatusCode::UNAUTHORIZED);
    let r = send(
        &app,
        ws_req("/api/ws", &format!("https://{HOST}"))
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(r.status, StatusCode::UNAUTHORIZED);
    // A WebSocket outside /api is protected too.
    let r = send(
        &app,
        ws_req("/elsewhere", &format!("https://{HOST}"))
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(r.status, StatusCode::UNAUTHORIZED);
    // A bogus cookie does not help.
    let r = send(
        &app,
        req("GET", "/api/grab")
            .header(header::COOKIE, format!("{COOKIE}={}", "a".repeat(64)))
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(r.status, StatusCode::UNAUTHORIZED);
    // Public: health, static files, login page; the app shell redirects.
    let r = send(&app, req("GET", "/api/health").body(Body::empty()).unwrap()).await;
    assert_eq!(r.status, StatusCode::OK);
    let r = send(&app, req("GET", "/login").body(Body::empty()).unwrap()).await;
    assert_eq!(r.status, StatusCode::OK);
    assert_eq!(r.headers[header::X_FRAME_OPTIONS], "DENY");
    let r = send(&app, req("GET", "/").body(Body::empty()).unwrap()).await;
    assert_eq!(r.status, StatusCode::SEE_OTHER);
    assert_eq!(r.headers[header::LOCATION], "/login");
    // Non-GET outside /api needs a session as well.
    let r = send(&app, req("POST", "/whatever").body(Body::empty()).unwrap()).await;
    assert_eq!(r.status, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn login_grants_access_with_strict_cookie() {
    let app = mock(test_app(auth_with_password(), Grabbed::default()));
    let r = login_req(&app, PW).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    let set = r.headers[header::SET_COOKIE].to_str().unwrap();
    for flag in ["HttpOnly", "Secure", "SameSite=Strict", "Path=/"] {
        assert!(set.contains(flag), "{set}");
    }
    let cookie = cookie_of(&r);
    assert_eq!(cookie.len(), COOKIE.len() + 1 + session::TOKEN_HEX_LEN);
    let r = send(
        &app,
        req("GET", "/api/grab")
            .header(header::COOKIE, format!("other=1; {cookie}"))
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK);
    let r = send(
        &app,
        req("GET", "/")
            .header(header::COOKIE, &cookie)
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK);
}

#[tokio::test]
async fn pwa_files_load_without_a_session() {
    let app = mock(test_app(auth_with_password(), Grabbed::default()));
    for u in [
        "/sw.js",
        "/manifest.webmanifest",
        "/icon-192.png",
        "/apple-touch-icon.png",
    ] {
        let r = send(&app, req("GET", u).body(Body::empty()).unwrap()).await;
        assert_eq!(r.status, StatusCode::OK, "{u}");
    }
    // The page itself is fetched from /login by the worker, so it needs no session either.
    let r = send(&app, req("GET", "/login").body(Body::empty()).unwrap()).await;
    assert_eq!(r.status, StatusCode::OK);
    // The API stays closed: the worker never caches it, and the guard still refuses it.
    let r = send(
        &app,
        req("GET", "/api/session").body(Body::empty()).unwrap(),
    )
    .await;
    assert_eq!(r.status, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn wrong_password_rejected_then_throttled() {
    let app = mock(test_app(auth_with_password(), Grabbed::default()));
    for _ in 0..5 {
        let r = login_req(&app, "wrong password").await;
        assert_eq!(r.status, StatusCode::UNAUTHORIZED);
        assert!(r.headers.get(header::SET_COOKIE).is_none());
    }
    let r = login_req(&app, "wrong password").await;
    assert_eq!(r.status, StatusCode::TOO_MANY_REQUESTS);
    assert!(r.headers.contains_key(header::RETRY_AFTER));
    // Locked out: even the right password is refused, unchecked.
    let r = login_req(&app, PW).await;
    assert_eq!(r.status, StatusCode::TOO_MANY_REQUESTS);
    // Spoofed forwarding headers do not reset the limit.
    let r = send(
        &app,
        req("POST", "/api/login")
            .header(header::CONTENT_TYPE, "application/json")
            .header("x-forwarded-for", "203.0.113.9")
            .header("x-real-ip", "203.0.113.9")
            .body(json_body(PW))
            .unwrap(),
    )
    .await;
    assert_eq!(r.status, StatusCode::TOO_MANY_REQUESTS);
}

#[tokio::test]
async fn cross_origin_refused() {
    let app = mock(test_app(auth_with_password(), Grabbed::default()));
    let cookie = cookie_of(&login_req(&app, PW).await);
    for origin in [
        "https://evil.example",
        "https://kvm.test.evil.example",
        "null",
        "garbage",
    ] {
        let r = send(
            &app,
            ws_req("/api/ws", origin)
                .header(header::COOKIE, &cookie)
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(r.status, StatusCode::FORBIDDEN, "{origin}");
    }
    // An upgrade without Origin is refused as well.
    let r = send(
        &app,
        req("GET", "/api/ws")
            .header(header::UPGRADE, "websocket")
            .header(header::COOKIE, &cookie)
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(r.status, StatusCode::FORBIDDEN);
    // Cross-origin state change (CSRF) is refused even with a cookie.
    let r = send(
        &app,
        req("POST", "/api/logout")
            .header(header::ORIGIN, "https://evil.example")
            .header(header::COOKIE, &cookie)
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(r.status, StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn logout_invokes_session_closed_hook() {
    let grabbed = Grabbed::default();
    let app = mock(test_app(auth_with_password(), grabbed.clone()));
    let cookie = cookie_of(&login_req(&app, PW).await);
    let r = send(
        &app,
        req("GET", "/api/grab")
            .header(header::COOKIE, &cookie)
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK);
    let session = grabbed.lock().unwrap().take().unwrap();
    let hook = tokio::spawn(async move { session.closed().await });
    assert!(!hook.is_finished());

    let r = send(
        &app,
        req("POST", "/api/logout")
            .header(header::ORIGIN, format!("https://{HOST}"))
            .header(header::COOKIE, &cookie)
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(r.status, StatusCode::NO_CONTENT);
    assert!(r.headers[header::SET_COOKIE]
        .to_str()
        .unwrap()
        .contains("Max-Age=0"));
    tokio::time::timeout(Duration::from_secs(2), hook)
        .await
        .expect("closed() resolved after logout")
        .unwrap();
    let r = send(
        &app,
        req("GET", "/api/grab")
            .header(header::COOKIE, &cookie)
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(r.status, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn idle_timeout_ends_session() {
    let cfg = config::Auth {
        password_hash: password::hash(PW, &cheap()).unwrap(),
        session_idle_timeout_secs: 1,
    };
    let auth = Auth::with_params(&cfg, None, cheap());
    let grabbed = Grabbed::default();
    let app = mock(test_app(auth, grabbed.clone()));
    let cookie = cookie_of(&login_req(&app, PW).await);
    send(
        &app,
        req("GET", "/api/grab")
            .header(header::COOKIE, &cookie)
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    let session = grabbed.lock().unwrap().take().unwrap();
    tokio::time::sleep(Duration::from_millis(1100)).await;
    let r = send(
        &app,
        req("GET", "/api/grab")
            .header(header::COOKIE, &cookie)
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(r.status, StatusCode::UNAUTHORIZED);
    assert!(session.is_closed());
}

#[tokio::test]
async fn first_run_allows_only_setup() {
    let d = tempfile::tempdir().unwrap();
    let path = d.path().join("config.toml");
    let auth = Auth::with_params(&config::Auth::default(), Some(path.clone()), cheap());
    let app = mock(test_app(auth, Grabbed::default()));

    for (m, u) in [
        ("GET", "/api/grab"),
        ("GET", "/api/session"),
        ("POST", "/api/login"),
        ("POST", "/api/webrtc/offer"),
    ] {
        let r = send(&app, req(m, u).body(Body::empty()).unwrap()).await;
        assert_eq!(r.status, StatusCode::FORBIDDEN, "{m} {u}");
        assert!(r.body.contains("setup_required"));
    }
    let r = send(
        &app,
        ws_req("/api/ws", &format!("https://{HOST}"))
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(r.status, StatusCode::FORBIDDEN);
    for u in ["/", "/login", "/index.html"] {
        let r = send(&app, req("GET", u).body(Body::empty()).unwrap()).await;
        assert_eq!(r.status, StatusCode::OK);
        assert!(r.body.contains(r#"id="app""#), "{u}");
    }
    let r = send(&app, req("GET", "/api/health").body(Body::empty()).unwrap()).await;
    assert_eq!(r.status, StatusCode::OK);

    let setup = |pw: &str| {
        req("POST", "/api/setup")
            .header(header::CONTENT_TYPE, "application/json")
            .body(json_body(pw))
            .unwrap()
    };
    assert_eq!(
        send(&app, setup("short")).await.status,
        StatusCode::BAD_REQUEST
    );
    let r = send(&app, setup(PW)).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    let cookie = cookie_of(&r);
    let saved: config::Config = toml::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    assert!(password::verify(PW, &saved.auth.password_hash));

    // Setup is closed now: anonymous gets 401, logged in gets 409.
    assert_eq!(
        send(&app, setup("another password")).await.status,
        StatusCode::UNAUTHORIZED
    );
    let mut again = setup("another password");
    again
        .headers_mut()
        .insert(header::COOKIE, HeaderValue::from_str(&cookie).unwrap());
    assert_eq!(send(&app, again).await.status, StatusCode::CONFLICT);
    assert_eq!(login_req(&app, PW).await.status, StatusCode::OK);
}

// ---- real HTTPS server ----

async fn https(
    connector: &tokio_rustls::TlsConnector,
    addr: SocketAddr,
    request: &str,
    read_all: bool,
) -> String {
    let tcp = tokio::net::TcpStream::connect(addr).await.unwrap();
    let name = rustls::pki_types::ServerName::try_from("localhost").unwrap();
    let mut s = connector.connect(name, tcp).await.unwrap();
    s.write_all(request.as_bytes()).await.unwrap();
    let mut out = Vec::new();
    let mut buf = [0u8; 4096];
    loop {
        let n = tokio::time::timeout(Duration::from_secs(5), s.read(&mut buf))
            .await
            .unwrap()
            .unwrap_or(0);
        if n == 0 {
            break;
        }
        out.extend_from_slice(&buf[..n]);
        if !read_all && out.windows(4).any(|w| w == b"\r\n\r\n") {
            break;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

#[tokio::test]
async fn first_start_generates_cert_and_serves_https() {
    use std::os::unix::fs::PermissionsExt;
    let d = tempfile::tempdir().unwrap();
    let dir = d.path().join("etc-unkvm");
    std::fs::create_dir(&dir).unwrap();
    let cfg = config::Config::load(Some(&dir.join("config.toml"))).unwrap();
    let (cert, key) = crate::web::tls::cert_paths(&cfg.tls, &dir).unwrap();
    assert!(cert.starts_with(&dir) && key.starts_with(&dir));
    let mode = std::fs::metadata(&key).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o600);
    // A second start reuses the pair.
    let before = std::fs::read(&cert).unwrap();
    crate::web::tls::cert_paths(&cfg.tls, &dir).unwrap();
    assert_eq!(before, std::fs::read(&cert).unwrap());

    let server_cfg = crate::web::tls::server_config(&cert, &key).unwrap();
    let auth = auth_with_password();
    let app = test_app(auth, Grabbed::default());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(crate::web::tls::serve(listener, server_cfg, app));

    // The client verifies the generated certificate properly (name localhost).
    let mut roots = rustls::RootCertStore::empty();
    for c in rustls::pki_types::CertificateDer::pem_file_iter(&cert).unwrap() {
        roots.add(c.unwrap()).unwrap();
    }
    let client = rustls::ClientConfig::builder_with_provider(crate::web::tls::provider())
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_root_certificates(roots)
        .with_no_client_auth();
    let conn = tokio_rustls::TlsConnector::from(Arc::new(client));

    let host = format!("localhost:{}", addr.port());
    let r = https(
        &conn,
        addr,
        &format!("GET /api/health HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n\r\n"),
        true,
    )
    .await;
    assert!(r.starts_with("HTTP/1.1 200"), "{r}");

    let body = json!({ "password": PW }).to_string();
    let r = https(
        &conn,
        addr,
        &format!(
            "POST /api/login HTTP/1.1\r\nHost: {host}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        ),
        true,
    )
    .await;
    assert!(r.starts_with("HTTP/1.1 200"), "{r}");
    let cookie = r
        .lines()
        .find_map(|l| l.strip_prefix("set-cookie: "))
        .unwrap()
        .split(';')
        .next()
        .unwrap()
        .to_owned();

    let ws = |origin: String, cookie: String| {
        format!(
            "GET /api/ws HTTP/1.1\r\nHost: {host}\r\nConnection: Upgrade\r\nUpgrade: websocket\r\nSec-WebSocket-Version: 13\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nOrigin: {origin}\r\nCookie: {cookie}\r\n\r\n"
        )
    };
    let r = https(
        &conn,
        addr,
        &ws(format!("https://{host}"), cookie.clone()),
        false,
    )
    .await;
    assert!(r.starts_with("HTTP/1.1 101"), "{r}");
    let r = https(
        &conn,
        addr,
        &ws("https://evil.example".into(), cookie),
        false,
    )
    .await;
    assert!(r.starts_with("HTTP/1.1 403"), "{r}");
    let r = https(
        &conn,
        addr,
        &ws(format!("https://{host}"), String::new()),
        false,
    )
    .await;
    assert!(r.starts_with("HTTP/1.1 401"), "{r}");
    server.abort();
}

#[tokio::test]
async fn setup_that_cannot_be_saved_fails_and_sets_nothing() {
    let d = tempfile::tempdir().unwrap();
    let f = d.path().join("file");
    std::fs::write(&f, "x").unwrap();
    let auth = Auth::with_params(
        &config::Auth::default(),
        Some(f.join("config.toml")),
        cheap(),
    );
    let app = mock(test_app(auth.clone(), Grabbed::default()));
    let r = send(
        &app,
        req("POST", "/api/setup")
            .header(header::CONTENT_TYPE, "application/json")
            .body(json_body(PW))
            .unwrap(),
    )
    .await;
    assert_eq!(r.status, StatusCode::INTERNAL_SERVER_ERROR);
    assert!(
        r.body.contains("read-only") && r.body.contains("remount"),
        "{}",
        r.body
    );
    assert!(!auth.password_set());
}

#[test]
fn tls_without_a_writable_disk_still_serves_from_memory() {
    let d = tempfile::tempdir().unwrap();
    let tls = config::Tls::default();
    let dir = d.path().join("etc");
    std::fs::create_dir(&dir).unwrap();
    // Read-only: no write attempt, nothing created.
    crate::web::tls::load_config_with(&tls, &dir, &|_| true).unwrap();
    assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 0);
    // A write that fails (directory below a file) is survived too.
    let f = d.path().join("file");
    std::fs::write(&f, "x").unwrap();
    crate::web::tls::load_config_with(&tls, &f.join("etc"), &|_| false).unwrap();
    // Writable: generated and reused.
    crate::web::tls::load_config_with(&tls, &dir, &|_| false).unwrap();
    assert!(dir.join(crate::web::tls::GENERATED_KEY).exists());
}

// ---- Sealed tokens: logins across restarts, nothing written but session-secret ----

/// A server instance on `dir` (as after a restart: a new process, the same files).
fn instance(dir: &std::path::Path, hash: &str) -> (Auth, Router) {
    instance_idle(dir, hash, config::Auth::default().session_idle_timeout_secs)
}

fn instance_idle(dir: &std::path::Path, hash: &str, idle: u64) -> (Auth, Router) {
    let cfg = config::Auth {
        password_hash: hash.to_owned(),
        session_idle_timeout_secs: idle,
    };
    let auth = Auth::with_params(&cfg, Some(dir.join("config.toml")), cheap());
    let app = mock(test_app(auth.clone(), Grabbed::default()));
    (auth, app)
}

async fn grab_resp(app: &Router, cookie: &str) -> Resp {
    send(
        app,
        req("GET", "/api/grab")
            .header(header::COOKIE, cookie)
            .body(Body::empty())
            .unwrap(),
    )
    .await
}

async fn grab(app: &Router, cookie: &str) -> StatusCode {
    grab_resp(app, cookie).await.status
}

async fn logged_in_cookie(app: &Router) -> String {
    let r = login_req(app, PW).await;
    assert_eq!(r.status, StatusCode::OK);
    cookie_of(&r)
}

fn token_of(cookie: &str) -> &str {
    cookie.split_once('=').unwrap().1
}

/// Every file in `dir` with its size and modification time.
fn listing(dir: &std::path::Path) -> Vec<(String, u64, std::time::SystemTime)> {
    let mut v: Vec<_> = std::fs::read_dir(dir)
        .unwrap()
        .map(|e| {
            let e = e.unwrap();
            let m = e.metadata().unwrap();
            (
                e.file_name().to_string_lossy().into_owned(),
                m.len(),
                m.modified().unwrap(),
            )
        })
        .collect();
    v.sort();
    v
}

#[tokio::test]
async fn login_survives_a_restart() {
    let d = tempfile::tempdir().unwrap();
    let hash = password::hash(PW, &cheap()).unwrap();
    let (_, app) = instance(d.path(), &hash);
    let cookie = logged_in_cookie(&app).await;
    drop(app);
    let (_, app) = instance(d.path(), &hash);
    assert_eq!(grab(&app, &cookie).await, StatusCode::OK);
    let (_, app) = instance(d.path(), &hash);
    assert_eq!(grab(&app, &cookie).await, StatusCode::OK);
    // Only the secret is on disk; nothing was written into the config file.
    let names: Vec<_> = listing(d.path()).into_iter().map(|e| e.0).collect();
    assert_eq!(names, [persist::SECRET_FILE]);
}

#[tokio::test]
async fn login_and_requests_write_nothing() {
    let d = tempfile::tempdir().unwrap();
    let hash = password::hash(PW, &cheap()).unwrap();
    // Idle 6 s: a refresh step of 3 s, so the requests below get resealed tokens.
    let (auth, app) = instance_idle(d.path(), &hash, 6);
    let before = listing(d.path());
    let mut cookie = logged_in_cookie(&app).await;
    let mut refreshed = 0;
    for i in 0..40 {
        if i % 10 == 0 {
            auth.0.sessions.advance_clock(4);
        }
        let r = grab_resp(&app, &cookie).await;
        assert_eq!(r.status, StatusCode::OK);
        if r.headers.contains_key(header::SET_COOKIE) {
            cookie = cookie_of(&r);
            refreshed += 1;
        }
        auth.0.sessions.reap();
    }
    assert!(refreshed >= 4, "{refreshed}");
    let r = send(
        &app,
        req("POST", "/api/logout")
            .header(header::COOKIE, &cookie)
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(r.status, StatusCode::NO_CONTENT);
    assert_eq!(listing(d.path()), before);
}

#[tokio::test]
async fn logout_clears_the_cookie_and_ends_the_login() {
    let d = tempfile::tempdir().unwrap();
    let hash = password::hash(PW, &cheap()).unwrap();
    let (_, app) = instance(d.path(), &hash);
    let cookie = logged_in_cookie(&app).await;
    let other = logged_in_cookie(&app).await;
    let r = send(
        &app,
        req("POST", "/api/logout")
            .header(header::COOKIE, &cookie)
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(r.status, StatusCode::NO_CONTENT);
    let set = r
        .headers
        .get_all(header::SET_COOKIE)
        .iter()
        .collect::<Vec<_>>();
    assert_eq!(set.len(), 1, "{set:?}");
    let set = set[0].to_str().unwrap();
    assert!(set.starts_with(&format!("{COOKIE}=;")), "{set}");
    assert!(set.contains("Max-Age=0"), "{set}");
    // This process remembers the logout; the other login is untouched.
    assert_eq!(grab(&app, &cookie).await, StatusCode::UNAUTHORIZED);
    assert_eq!(grab(&app, &other).await, StatusCode::OK);
}

#[tokio::test]
async fn a_new_password_ends_every_login() {
    let d = tempfile::tempdir().unwrap();
    let hash = password::hash(PW, &cheap()).unwrap();
    let (auth, app) = instance(d.path(), &hash);
    let cookie = logged_in_cookie(&app).await;
    // `unkvm passwd` then a restart: the new instance reads the new record.
    let new_hash = password::hash("a whole new password", &cheap()).unwrap();
    let (_, app2) = instance(d.path(), &new_hash);
    assert_eq!(grab(&app2, &cookie).await, StatusCode::UNAUTHORIZED);

    // Changed while running: live sessions end at once (their transports close).
    let s = auth.session_for(token_of(&cookie)).unwrap();
    auth.set_password_hash(new_hash.clone());
    assert!(s.is_closed());
    assert_eq!(grab(&app, &cookie).await, StatusCode::UNAUTHORIZED);
    let (_, app4) = instance(d.path(), &new_hash);
    assert_eq!(grab(&app4, &cookie).await, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn idle_timeout_counts_across_a_restart() {
    let d = tempfile::tempdir().unwrap();
    let hash = password::hash(PW, &cheap()).unwrap();
    let idle = 30 * 60;
    let (_, app) = instance_idle(d.path(), &hash, idle);
    let cookie = logged_in_cookie(&app).await;
    // Down for a little less than the idle timeout: still logged in, and the answer
    // carries a resealed token.
    let (a, app) = instance_idle(d.path(), &hash, idle);
    a.0.sessions.advance_clock(idle as i64 - 60);
    let r = grab_resp(&app, &cookie).await;
    assert_eq!(r.status, StatusCode::OK);
    let fresh = cookie_of(&r);
    assert_ne!(fresh, cookie);
    // Down for longer than the idle timeout: the old token is refused, the resealed one
    // counts from its own last activity.
    let (a, app) = instance_idle(d.path(), &hash, idle);
    a.0.sessions.advance_clock(idle as i64 + 1);
    assert_eq!(grab(&app, &cookie).await, StatusCode::UNAUTHORIZED);
    assert_eq!(grab(&app, &fresh).await, StatusCode::OK);
    let (a, app) = instance_idle(d.path(), &hash, idle);
    a.0.sessions.advance_clock(2 * idle as i64);
    assert_eq!(grab(&app, &fresh).await, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn absolute_expiry_ends_even_an_active_login() {
    let d = tempfile::tempdir().unwrap();
    let hash = password::hash(PW, &cheap()).unwrap();
    let (auth, app) = instance(d.path(), &hash);
    let st = &auth.0.sessions;
    let max = session::MAX_AGE.as_secs();
    let now = st.clock();
    // Issued almost MAX_AGE ago, used just now: still good.
    let t = st.mint(now - max + 60, now, now - max + 60 + max);
    assert_eq!(grab(&app, &format!("{COOKIE}={t}")).await, StatusCode::OK);
    // Its expiry has passed, however recent the activity.
    let t = st.mint(now - max - 1, now, now - 1);
    assert_eq!(
        grab(&app, &format!("{COOKIE}={t}")).await,
        StatusCode::UNAUTHORIZED
    );
    // A live login also ends at its expiry, in memory too.
    let cookie = logged_in_cookie(&app).await;
    let s = auth.session_for(token_of(&cookie)).unwrap();
    st.advance_clock(max as i64);
    st.reap();
    assert!(s.is_closed());
    assert_eq!(grab(&app, &cookie).await, StatusCode::UNAUTHORIZED);
    // A refresh never extends the expiry.
    let (auth, app) = instance(d.path(), &hash);
    let st = &auth.0.sessions;
    let cookie = logged_in_cookie(&app).await;
    st.advance_clock(max as i64 - 100);
    let mut c = cookie.clone();
    for _ in 0..3 {
        let r = grab_resp(&app, &c).await;
        assert_eq!(r.status, StatusCode::OK);
        if r.headers.contains_key(header::SET_COOKIE) {
            c = cookie_of(&r);
        }
        st.advance_clock(30);
    }
    st.advance_clock(30);
    assert_eq!(grab(&app, &c).await, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn tampered_or_foreign_tokens_are_refused() {
    let d = tempfile::tempdir().unwrap();
    let e = tempfile::tempdir().unwrap();
    let hash = password::hash(PW, &cheap()).unwrap();
    let (_, app) = instance(d.path(), &hash);
    let cookie = logged_in_cookie(&app).await;
    let token = token_of(&cookie).to_owned();
    // Every single flipped hex digit (version, nonce, sealed body, tag) is caught.
    for i in 0..token.len() {
        let mut b = token.clone().into_bytes();
        b[i] = if b[i] == b'0' { b'1' } else { b'0' };
        let t = String::from_utf8(b).unwrap();
        assert_eq!(
            grab(&app, &format!("{COOKIE}={t}")).await,
            StatusCode::UNAUTHORIZED,
            "digit {i}"
        );
    }
    // Truncated, extended, not hex, the old 64-digit form.
    for t in [
        &token[..token.len() - 2],
        &format!("{token}00"),
        &"z".repeat(token.len()),
        &"a".repeat(64),
    ] {
        assert_eq!(
            grab(&app, &format!("{COOKIE}={t}")).await,
            StatusCode::UNAUTHORIZED
        );
    }
    // Same password, another secret: another device, or the secret was replaced.
    let (_, other) = instance(e.path(), &hash);
    assert_eq!(grab(&other, &cookie).await, StatusCode::UNAUTHORIZED);
    assert_eq!(grab(&app, &cookie).await, StatusCode::OK);
}

#[tokio::test]
async fn future_dated_tokens_are_refused() {
    let d = tempfile::tempdir().unwrap();
    let hash = password::hash(PW, &cheap()).unwrap();
    let (auth, app) = instance(d.path(), &hash);
    let st = &auth.0.sessions;
    let now = st.clock();
    let max = session::MAX_AGE.as_secs();
    let ok = st.mint(now + 30, now + 30, now + 30 + max);
    assert_eq!(grab(&app, &format!("{COOKIE}={ok}")).await, StatusCode::OK);
    let issued = st.mint(now + 120, now, now + max);
    assert_eq!(
        grab(&app, &format!("{COOKIE}={issued}")).await,
        StatusCode::UNAUTHORIZED
    );
    let last = st.mint(now, now + 120, now + max);
    assert_eq!(
        grab(&app, &format!("{COOKIE}={last}")).await,
        StatusCode::UNAUTHORIZED
    );
    // A token minted with an expiry further than MAX_AGE from its issue is not ours.
    let long = st.mint(now, now, now + max + 10);
    assert_eq!(
        grab(&app, &format!("{COOKIE}={long}")).await,
        StatusCode::UNAUTHORIZED
    );
    // The clock stepped back after login: refused, not trusted.
    let cookie = logged_in_cookie(&app).await;
    let (a2, app2) = instance(d.path(), &hash);
    a2.0.sessions.advance_clock(-3600);
    assert_eq!(grab(&app2, &cookie).await, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn refresh_comes_after_the_step_and_not_before() {
    let d = tempfile::tempdir().unwrap();
    let hash = password::hash(PW, &cheap()).unwrap();
    let (auth, app) = instance(d.path(), &hash);
    let st = &auth.0.sessions;
    let step = st.refresh_step().as_secs();
    assert_eq!(step, 300); // 30 min idle / 6
    let now = st.clock();
    let max = session::MAX_AGE.as_secs();
    let young = st.mint(now - 10, now - (step - 5), now - 10 + max);
    let r = grab_resp(&app, &format!("{COOKIE}={young}")).await;
    assert_eq!(r.status, StatusCode::OK);
    assert!(r.headers.get(header::SET_COOKIE).is_none());
    let old = st.mint(now - 10 - step, now - step, now - 10 - step + max);
    let r = grab_resp(&app, &format!("{COOKIE}={old}")).await;
    assert_eq!(r.status, StatusCode::OK);
    let set = r.headers[header::SET_COOKIE].to_str().unwrap();
    for flag in ["HttpOnly", "Secure", "SameSite=Strict", "Path=/"] {
        assert!(set.contains(flag), "{set}");
    }
    let fresh = cookie_of(&r);
    // The same login: same in-memory session, and the tunnel does not end one for the other.
    assert!(auth.same_login(&old, token_of(&fresh)));
    assert!(!auth.same_login(&old, &young));
    let r = grab_resp(&app, &fresh).await;
    assert_eq!(r.status, StatusCode::OK);
    assert!(r.headers.get(header::SET_COOKIE).is_none());
    // The open page's keep-alive learns the step.
    let r = send(
        &app,
        req("GET", "/api/session")
            .header(header::COOKIE, &fresh)
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    let v: serde_json::Value = serde_json::from_str(&r.body).unwrap();
    assert_eq!(v["refresh_s"], step);
}

#[tokio::test]
async fn an_active_socket_keeps_an_old_token_usable() {
    // A page only on its control socket makes no HTTP request: its cookie ages, its session
    // in memory does not. The next request is accepted and gets a fresh token.
    let d = tempfile::tempdir().unwrap();
    let hash = password::hash(PW, &cheap()).unwrap();
    let idle = 30 * 60;
    let (auth, app) = instance_idle(d.path(), &hash, idle);
    let cookie = logged_in_cookie(&app).await;
    let s = auth.session_for(token_of(&cookie)).unwrap();
    auth.0.sessions.advance_clock(idle as i64 + 60);
    s.touch();
    auth.0.sessions.reap();
    assert!(!s.is_closed());
    let r = grab_resp(&app, &cookie).await;
    assert_eq!(r.status, StatusCode::OK);
    assert!(r.headers.contains_key(header::SET_COOKIE));
    // After a restart only the token counts: the old one has timed out.
    let (a2, app2) = instance_idle(d.path(), &hash, idle);
    a2.0.sessions.advance_clock(idle as i64 + 60);
    assert_eq!(grab(&app2, &cookie).await, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn secret_file_is_private_and_its_loss_ends_logins() {
    use std::os::unix::fs::PermissionsExt;
    let d = tempfile::tempdir().unwrap();
    let hash = password::hash(PW, &cheap()).unwrap();
    let secret = d.path().join(persist::SECRET_FILE);
    let (_, app) = instance(d.path(), &hash);
    let mode = |p: &std::path::Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode(&secret), 0o600);
    let cookie = logged_in_cookie(&app).await;
    let first = std::fs::read_to_string(&secret).unwrap();
    assert_eq!(first.trim().len(), 64);

    // Missing: a new secret, every login ends ("log out everywhere").
    std::fs::remove_file(&secret).unwrap();
    let (_, app) = instance(d.path(), &hash);
    assert_eq!(grab(&app, &cookie).await, StatusCode::UNAUTHORIZED);
    assert_ne!(std::fs::read_to_string(&secret).unwrap(), first);
    assert_eq!(mode(&secret), 0o600);

    // Corrupt: replaced, the logins end, new logins work and are kept.
    let cookie = logged_in_cookie(&app).await;
    std::fs::write(&secret, "not a secret\n").unwrap();
    let (_, app) = instance(d.path(), &hash);
    assert_eq!(grab(&app, &cookie).await, StatusCode::UNAUTHORIZED);
    assert_eq!(std::fs::read_to_string(&secret).unwrap().trim().len(), 64);
    let cookie = logged_in_cookie(&app).await;
    let (_, app) = instance(d.path(), &hash);
    assert_eq!(grab(&app, &cookie).await, StatusCode::OK);

    // Made readable by others: set back to 0600, still the same secret.
    std::fs::set_permissions(&secret, std::fs::Permissions::from_mode(0o644)).unwrap();
    let (_, app) = instance(d.path(), &hash);
    assert_eq!(mode(&secret), 0o600);
    assert_eq!(grab(&app, &cookie).await, StatusCode::OK);
}

#[tokio::test]
async fn a_leftover_sessions_file_is_removed() {
    let d = tempfile::tempdir().unwrap();
    let hash = password::hash(PW, &cheap()).unwrap();
    std::fs::write(
        d.path().join(persist::OLD_SESSIONS_FILE),
        "unkvm sessions 1\n",
    )
    .unwrap();
    let (_, app) = instance(d.path(), &hash);
    assert!(!d.path().join(persist::OLD_SESSIONS_FILE).exists());
    let cookie = logged_in_cookie(&app).await;
    assert_eq!(grab(&app, &cookie).await, StatusCode::OK);
    let names: Vec<_> = listing(d.path()).into_iter().map(|e| e.0).collect();
    assert_eq!(names, [persist::SECRET_FILE]);
}

#[tokio::test]
async fn unwritable_config_directory_keeps_logins_in_memory() {
    let d = tempfile::tempdir().unwrap();
    let f = d.path().join("file");
    std::fs::write(&f, "x").unwrap();
    // The "directory" is below a file: nothing can be created there.
    let hash = password::hash(PW, &cheap()).unwrap();
    let (_, app) = instance(&f.join("etc"), &hash);
    let cookie = logged_in_cookie(&app).await;
    assert_eq!(grab(&app, &cookie).await, StatusCode::OK);
    let (_, app) = instance(&f.join("etc"), &hash);
    assert_eq!(grab(&app, &cookie).await, StatusCode::UNAUTHORIZED);
}
