// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Ahmet OZER

//! The MCP transport, scopes, tokens, pairing, and the separation from the web login.

use super::config::{McpConfig, Scope, Scopes, TokenEntry};
use super::hub::{self, DecideError, Hub, LoginState};
use super::pointer::{self, Screen};
use super::*;
use crate::hid::{HidBackend, HidEvent, Key, MockHid, MouseButton};
use axum::extract::connect_info::MockConnectInfo;
use axum::http::Request;
use http_body_util::BodyExt;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;
use tower::ServiceExt;

const PW: &str = "correct horse battery";
const TOKEN: &str = "umcp_0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
const VIEW_TOKEN: &str = "umcp_viewviewviewviewviewviewviewviewviewviewviewviewviewviewview0000";

fn cheap() -> argon2::Params {
    argon2::Params::new(256, 1, 1, None).unwrap()
}

fn entry(name: &str, token: &str, scopes: &[Scope]) -> TokenEntry {
    TokenEntry {
        name: name.into(),
        hash: crate::auth::password::hash(token, &cheap()).unwrap(),
        file: String::new(),
        scopes: scopes.to_vec(),
    }
}

/// A clock the test moves by hand.
fn clock() -> (hub::Clock, Arc<AtomicU64>) {
    let base = Instant::now();
    let off = Arc::new(AtomicU64::new(0));
    let o = off.clone();
    (
        Arc::new(move || base + Duration::from_millis(o.load(Ordering::SeqCst))),
        off,
    )
}

fn advance(off: &AtomicU64, d: Duration) {
    off.fetch_add(d.as_millis() as u64, Ordering::SeqCst);
}

struct T {
    mcp: Mcp,
    app: Router,
    hid: Arc<MockHid>,
    ctrl: crate::control::Control,
    time: Arc<AtomicU64>,
}

fn setup(tokens: Vec<TokenEntry>) -> T {
    let hid = Arc::new(MockHid::new());
    let ctrl =
        crate::control::Control::new(hid.clone(), crate::config::Control { paste_delay_ms: 0 });
    let deps = tools::Deps {
        ctrl: ctrl.clone(),
        pipeline: None,
        media: crate::media::routes(None),
        video: None,
    };
    let (c, time) = clock();
    let hub = Hub::with_clock(
        hub::Settings {
            pairing: true,
            code_ttl: Duration::from_secs(300),
            log_size: 5,
        },
        c,
    );
    let cfg = McpConfig {
        enabled: true,
        tokens,
        ..Default::default()
    };
    let mcp = Mcp::with_hub(&cfg, Path::new("."), deps, "https", 8443, hub);
    let app = routes(mcp.clone()).layer(MockConnectInfo(SocketAddr::from(([192, 0, 2, 9], 4000))));
    T {
        mcp,
        app,
        hid,
        ctrl,
        time,
    }
}

struct Res {
    status: StatusCode,
    headers: HeaderMap,
    body: Value,
}

async fn send(app: &Router, r: Request<Body>) -> Res {
    let r = app.clone().oneshot(r).await.unwrap();
    let status = r.status();
    let headers = r.headers().clone();
    let b = r.into_body().collect().await.unwrap().to_bytes();
    Res {
        status,
        headers,
        body: serde_json::from_slice(&b).unwrap_or(Value::Null),
    }
}

fn post_req(sid: Option<&str>, bearer: Option<&str>, body: &Value) -> Request<Body> {
    let mut b = Request::post("/mcp")
        .header("host", "kvm.test:8443")
        .header("content-type", "application/json")
        .header("accept", "application/json, text/event-stream");
    if let Some(s) = sid {
        b = b.header("mcp-session-id", s);
    }
    if let Some(t) = bearer {
        b = b.header("authorization", format!("Bearer {t}"));
    }
    b.body(Body::from(body.to_string())).unwrap()
}

async fn post(app: &Router, sid: Option<&str>, bearer: Option<&str>, body: Value) -> Res {
    send(app, post_req(sid, bearer, &body)).await
}

async fn init(app: &Router, bearer: Option<&str>) -> String {
    let r = post(
        app,
        None,
        bearer,
        json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {
            "protocolVersion": "2025-06-18", "capabilities": {},
            "clientInfo": {"name": "claude-code", "version": "2.0.0"}}}),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK, "{:?}", r.body);
    assert_eq!(r.body["result"]["protocolVersion"], "2025-06-18");
    assert_eq!(
        r.body["result"]["capabilities"]["tools"]["listChanged"],
        true
    );
    r.headers["mcp-session-id"].to_str().unwrap().to_owned()
}

async fn rpc(app: &Router, sid: &str, bearer: Option<&str>, method: &str, params: Value) -> Res {
    post(
        app,
        Some(sid),
        bearer,
        json!({"jsonrpc": "2.0", "id": 7, "method": method, "params": params}),
    )
    .await
}

fn names(r: &Res) -> Vec<String> {
    r.body["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap().to_owned())
        .collect()
}

async fn call_tool(app: &Router, sid: &str, bearer: Option<&str>, name: &str, args: Value) -> Res {
    rpc(
        app,
        sid,
        bearer,
        "tools/call",
        json!({"name": name, "arguments": args}),
    )
    .await
}

fn text(r: &Res) -> String {
    r.body["result"]["content"][0]["text"]
        .as_str()
        .unwrap_or("")
        .to_owned()
}

#[test]
fn protocol_negotiation() {
    assert_eq!(negotiate(Some("2025-03-26")), "2025-03-26");
    assert_eq!(negotiate(Some("2099-01-01")), PROTOCOLS[0]);
    assert_eq!(negotiate(None), PROTOCOLS[0]);
}

#[tokio::test]
async fn json_rpc_framing() {
    let t = setup(vec![]);
    // Not JSON, a batch, not 2.0.
    let r = send(
        &t.app,
        Request::post("/mcp")
            .header("content-type", "application/json")
            .body(Body::from("{nope"))
            .unwrap(),
    )
    .await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST);
    assert_eq!(r.body["error"]["code"], -32700);
    let r = post(
        &t.app,
        None,
        None,
        json!([{"jsonrpc": "2.0", "id": 1, "method": "ping"}]),
    )
    .await;
    assert_eq!(r.body["error"]["code"], -32600);
    let r = post(
        &t.app,
        None,
        None,
        json!({"jsonrpc": "1.0", "id": 1, "method": "ping"}),
    )
    .await;
    assert_eq!(r.body["error"]["code"], -32600);
    // Anything but initialize needs a session; an unknown one is 404 (start again).
    let r = post(
        &t.app,
        None,
        None,
        json!({"jsonrpc": "2.0", "id": 1, "method": "ping"}),
    )
    .await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST);
    let r = rpc(&t.app, "feedface", None, "ping", json!({})).await;
    assert_eq!(r.status, StatusCode::NOT_FOUND);

    let sid = init(&t.app, None).await;
    let r = rpc(&t.app, &sid, None, "ping", json!({})).await;
    assert_eq!(r.status, StatusCode::OK);
    assert_eq!(r.body["id"], 7);
    assert_eq!(r.body["result"], json!({}));
    // Notifications are accepted without an answer.
    let r = post(
        &t.app,
        Some(&sid),
        None,
        json!({"jsonrpc": "2.0", "method": "notifications/initialized"}),
    )
    .await;
    assert_eq!(r.status, StatusCode::ACCEPTED);
    let r = rpc(&t.app, &sid, None, "resources/list", json!({})).await;
    assert_eq!(r.body["error"]["code"], -32601);
    // An unknown protocol version header is refused.
    let mut req = post_req(
        Some(&sid),
        None,
        &json!({"jsonrpc": "2.0", "id": 1, "method": "ping"}),
    );
    req.headers_mut().insert(
        "mcp-protocol-version",
        HeaderValue::from_static("1999-01-01"),
    );
    assert_eq!(send(&t.app, req).await.status, StatusCode::BAD_REQUEST);
    // DELETE ends the session.
    let del = Request::delete("/mcp")
        .header("mcp-session-id", &sid)
        .body(Body::empty())
        .unwrap();
    assert_eq!(send(&t.app, del).await.status, StatusCode::NO_CONTENT);
    let r = rpc(&t.app, &sid, None, "ping", json!({})).await;
    assert_eq!(r.status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn foreign_origin_is_refused() {
    let t = setup(vec![]);
    let mut req = post_req(
        None,
        None,
        &json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {}}),
    );
    req.headers_mut()
        .insert("origin", HeaderValue::from_static("https://evil.example"));
    assert_eq!(send(&t.app, req).await.status, StatusCode::FORBIDDEN);
    // The same origin as the Host is fine.
    let mut req = post_req(
        None,
        None,
        &json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {}}),
    );
    req.headers_mut()
        .insert("origin", HeaderValue::from_static("https://kvm.test:8443"));
    assert_eq!(send(&t.app, req).await.status, StatusCode::OK);
}

#[tokio::test]
async fn scopes_decide_the_tools() {
    let t = setup(vec![
        entry("all", TOKEN, &Scope::ALL),
        entry("viewer", VIEW_TOKEN, &[Scope::View]),
    ]);
    // Without a token: only the login tool, and nothing else can be called.
    let anon = init(&t.app, None).await;
    let r = rpc(&t.app, &anon, None, "tools/list", json!({})).await;
    assert_eq!(names(&r), vec!["unkvm_login"]);
    let r = call_tool(&t.app, &anon, None, "screenshot", json!({})).await;
    assert_eq!(r.body["error"]["code"], -32602);

    let v = init(&t.app, Some(VIEW_TOKEN)).await;
    let r = rpc(&t.app, &v, Some(VIEW_TOKEN), "tools/list", json!({})).await;
    assert_eq!(names(&r), vec!["screenshot", "status"]);
    let r = call_tool(
        &t.app,
        &v,
        Some(VIEW_TOKEN),
        "press_keys",
        json!({"keys": "enter"}),
    )
    .await;
    assert_eq!(r.body["error"]["code"], -32602);
    assert!(t.hid.events().is_empty(), "nothing was pressed");
    let r = call_tool(&t.app, &v, Some(VIEW_TOKEN), "status", json!({})).await;
    assert_eq!(r.body["result"]["isError"], false, "{:?}", r.body);
    let st: Value = serde_json::from_str(&text(&r)).unwrap();
    assert_eq!(st["keyboard_mouse"]["online"], true);
    assert_eq!(st["media"]["available"], false);
    // No pipeline: a screenshot is a tool error, not a protocol one.
    let r = call_tool(&t.app, &v, Some(VIEW_TOKEN), "screenshot", json!({})).await;
    assert_eq!(r.body["result"]["isError"], true);

    let a = init(&t.app, Some(TOKEN)).await;
    let r = rpc(&t.app, &a, Some(TOKEN), "tools/list", json!({})).await;
    let n = names(&r);
    assert!(n.contains(&"type_text".into()) && n.contains(&"media_insert".into()));
    assert!(!n.contains(&"unkvm_login".into()));
    for tool in r.body["result"]["tools"].as_array().unwrap() {
        assert_eq!(tool["inputSchema"]["type"], "object", "{tool}");
    }
}

#[tokio::test]
async fn a_session_keeps_its_credentials() {
    let t = setup(vec![entry("all", TOKEN, &Scope::ALL)]);
    let a = init(&t.app, Some(TOKEN)).await;
    // Without the token, or with another one, the session is not usable.
    let r = rpc(&t.app, &a, None, "tools/list", json!({})).await;
    assert_eq!(r.status, StatusCode::FORBIDDEN);
    let r = rpc(&t.app, &a, Some(VIEW_TOKEN), "tools/list", json!({})).await;
    assert_eq!(r.status, StatusCode::UNAUTHORIZED);
    assert!(r.headers.contains_key("www-authenticate"));
    // A session without a token cannot be upgraded by sending one.
    let anon = init(&t.app, None).await;
    let r = rpc(&t.app, &anon, Some(TOKEN), "tools/list", json!({})).await;
    assert_eq!(r.status, StatusCode::FORBIDDEN);
    // A wrong token does not even start a session.
    let r = post(
        &t.app,
        None,
        Some("umcp_wrong"),
        json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {}}),
    )
    .await;
    assert_eq!(r.status, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn tokens_verify_by_hash_or_file_and_unusable_entries_are_skipped() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("secret"), format!("{VIEW_TOKEN}\n")).unwrap();
    let v = token::Verifier::new(
        &[
            entry("hashed", TOKEN, &[Scope::Control]),
            TokenEntry {
                name: "filed".into(),
                file: "secret".into(),
                scopes: vec![Scope::View],
                ..Default::default()
            },
            TokenEntry {
                name: "broken".into(),
                hash: "not a phc string".into(),
                scopes: vec![Scope::View],
                ..Default::default()
            },
            TokenEntry {
                name: "noscopes".into(),
                hash: entry("x", TOKEN, &[]).hash,
                ..Default::default()
            },
        ],
        dir.path(),
    );
    assert_eq!(v.names(), vec!["hashed", "filed"]);
    let id = v.verify(TOKEN).await.unwrap();
    assert_eq!(id.name, "hashed");
    assert_eq!(id.scopes, Scopes::new([Scope::Control]));
    assert_eq!(id.digest, token::digest(TOKEN));
    // Again, from the cache.
    assert_eq!(v.verify(TOKEN).await.unwrap().name, "hashed");
    assert_eq!(v.verify(VIEW_TOKEN).await.unwrap().name, "filed");
    assert!(v.verify("umcp_nope").await.is_none());
    assert!(v.verify("umcp_nope").await.is_none());
    assert!(v.verify("").await.is_none());
    assert!(v.verify(&"x".repeat(10_000)).await.is_none());
}

#[tokio::test]
async fn mcp_token_add_list_and_remove() {
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path().join("config.toml");
    std::fs::write(&p, "# mine\n[mcp]\nenabled = true\n").unwrap();
    let t1 = token::add_with(&p, "laptop", &[Scope::Control, Scope::View], &cheap()).unwrap();
    let t2 = token::add_with(&p, "ci", &[Scope::Media], &cheap()).unwrap();
    assert!(t1.starts_with(token::PREFIX) && t1.len() == token::PREFIX.len() + 64);
    assert_ne!(t1, t2);
    let s = std::fs::read_to_string(&p).unwrap();
    assert!(s.starts_with("# mine"), "the rest of the file is kept: {s}");
    assert!(
        !s.contains(&t1) && !s.contains(&t2),
        "only hashes are stored"
    );
    let cfg = crate::config::Config::load(Some(&p)).unwrap();
    assert!(cfg.mcp.enabled);
    assert_eq!(cfg.mcp.tokens.len(), 2);
    assert_eq!(cfg.mcp.tokens[0].scopes, vec![Scope::View, Scope::Control]);
    assert!(token::add_with(&p, "laptop", &[Scope::View], &cheap()).is_err());
    assert!(token::add_with(&p, "bad name", &[Scope::View], &cheap()).is_err());
    assert!(token::add_with(&p, "none", &[], &cheap()).is_err());
    let lines = token::list_lines(&cfg.mcp.tokens);
    assert_eq!(lines[0], "laptop: view, control (hash)");
    assert!(!lines.join("\n").contains("argon2"));
    let v = token::Verifier::new(&cfg.mcp.tokens, dir.path());
    assert_eq!(v.verify(&t1).await.unwrap().name, "laptop");

    // Removing the entry revokes the token (at the next start).
    assert!(token::remove(&p, "laptop").unwrap());
    assert!(!token::remove(&p, "laptop").unwrap());
    let cfg = crate::config::Config::load(Some(&p)).unwrap();
    assert_eq!(cfg.mcp.tokens.len(), 1);
    let v = token::Verifier::new(&cfg.mcp.tokens, dir.path());
    assert!(v.verify(&t1).await.is_none());
    assert_eq!(v.verify(&t2).await.unwrap().name, "ci");

    // A file without [mcp] gets an implicit table.
    let p2 = dir.path().join("other.toml");
    token::add_with(&p2, "x", &[Scope::View], &cheap()).unwrap();
    let s = std::fs::read_to_string(&p2).unwrap();
    assert!(s.contains("[[mcp.token]]") && !s.contains("[mcp]\n"), "{s}");
}

#[test]
fn token_entries_hide_their_hash_in_debug_output() {
    let e = entry("n", TOKEN, &[Scope::View]);
    assert!(!format!("{e:?}").contains("argon2"));
}

#[tokio::test]
async fn pairing_approve_is_single_use_and_opens_the_tools() {
    let t = setup(vec![]);
    let sid = init(&t.app, None).await;
    let (mut tools_rx, _) = t.mcp.hub().watch(&sid).unwrap();
    tools_rx.borrow_and_update();

    let r = call_tool(&t.app, &sid, None, "unkvm_login", json!({})).await;
    let msg = text(&r);
    let code = msg
        .strip_prefix("Pairing code: ")
        .unwrap()
        .split_whitespace()
        .next()
        .unwrap()
        .to_owned();
    assert_eq!(code.len(), 7);
    assert_eq!(&code[3..4], "-");
    assert!(msg.contains("https://kvm.test:8443/"), "{msg}");

    // The UI sees the request with the client's name and address.
    let snap = t.mcp.hub().snapshot();
    assert_eq!(snap.pending.len(), 1);
    assert_eq!(snap.pending[0].code, code);
    assert_eq!(snap.pending[0].client.name, "claude-code");
    assert_eq!(snap.pending[0].peer.as_deref(), Some("192.0.2.9"));
    // Asking again gives the same code.
    assert_eq!(
        t.mcp.hub().login(&sid),
        Some(LoginState::Pending {
            code: code.clone(),
            left_s: 300
        })
    );

    t.mcp
        .hub()
        .approve(
            &code.to_lowercase().replace('-', ""),
            Scopes::new([Scope::Control]),
            Some(Duration::from_secs(3600)),
        )
        .unwrap();
    assert!(tools_rx.has_changed().unwrap(), "list_changed is due");
    let r = rpc(&t.app, &sid, None, "tools/list", json!({})).await;
    assert_eq!(
        names(&r),
        vec![
            "type_text",
            "press_keys",
            "mouse_move",
            "mouse_click",
            "mouse_scroll",
            "mouse_drag",
            "wake_target",
            "settings_get",
            "settings_set"
        ]
    );
    // The code is used up.
    assert_eq!(
        t.mcp.hub().approve(&code, Scopes::new([Scope::View]), None),
        Err(DecideError::NoSuchCode)
    );
    assert!(t.mcp.hub().snapshot().pending.is_empty());
    let r = call_tool(&t.app, &sid, None, "unkvm_login", json!({})).await;
    assert_eq!(
        r.body["error"]["code"], -32602,
        "login is gone once authorised"
    );

    // The approval ends after its time: back to the login tool only.
    advance(&t.time, Duration::from_secs(3601));
    let r = rpc(&t.app, &sid, None, "tools/list", json!({})).await;
    assert_eq!(names(&r), vec!["unkvm_login"]);
    assert!(tools_rx.has_changed().unwrap());
}

#[tokio::test]
async fn pairing_deny_and_expiry() {
    let t = setup(vec![]);
    let sid = init(&t.app, None).await;
    let h = t.mcp.hub();
    let Some(LoginState::Pending { code, .. }) = h.login(&sid) else {
        panic!()
    };
    h.deny(&code).unwrap();
    assert_eq!(h.deny(&code), Err(DecideError::NoSuchCode));
    let r = call_tool(&t.app, &sid, None, "unkvm_login", json!({})).await;
    assert_eq!(r.body["result"]["isError"], true);
    assert!(text(&r).contains("denied"));
    // Asking again gives a new code, which expires unused.
    let Some(LoginState::Pending { code: c2, .. }) = h.login(&sid) else {
        panic!()
    };
    assert_ne!(c2, code);
    advance(&t.time, Duration::from_secs(301));
    assert_eq!(
        h.approve(&c2, Scopes::new([Scope::View]), None),
        Err(DecideError::NoSuchCode)
    );
    assert_eq!(h.login(&sid), Some(LoginState::Expired));
    assert!(matches!(h.login(&sid), Some(LoginState::Pending { .. })));
    // The session went away: approving its request says so.
    let Some(LoginState::Pending { code: c3, .. }) = h.login_state(&sid) else {
        panic!()
    };
    assert!(h.remove(&sid));
    assert!(h.snapshot().pending.is_empty(), "its request went with it");
    assert_eq!(
        h.approve(&c3, Scopes::new([Scope::View]), None),
        Err(DecideError::NoSuchCode)
    );
}

#[tokio::test]
async fn a_restart_forgets_sessions_and_approvals() {
    let t = setup(vec![]);
    let sid = init(&t.app, None).await;
    let Some(LoginState::Pending { code, .. }) = t.mcp.hub().login(&sid) else {
        panic!()
    };
    t.mcp
        .hub()
        .approve(&code, Scopes::new(Scope::ALL), None)
        .unwrap();
    // A new process: same config, fresh memory.
    let t2 = setup(vec![]);
    let r = rpc(&t2.app, &sid, None, "tools/list", json!({})).await;
    assert_eq!(r.status, StatusCode::NOT_FOUND);
    assert!(t2.mcp.hub().snapshot().sessions.is_empty());
}

#[tokio::test]
async fn login_waits_for_the_decision_on_the_second_call() {
    let t = setup(vec![]);
    let sid = init(&t.app, None).await;
    let _ = call_tool(&t.app, &sid, None, "unkvm_login", json!({})).await;
    let code = t.mcp.hub().snapshot().pending[0].code.clone();
    let (app, s2) = (t.app.clone(), sid.clone());
    let waiting =
        tokio::spawn(async move { call_tool(&app, &s2, None, "unkvm_login", json!({})).await });
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(!waiting.is_finished());
    t.mcp
        .hub()
        .approve(&code, Scopes::new([Scope::View]), None)
        .unwrap();
    let r = tokio::time::timeout(Duration::from_secs(5), waiting)
        .await
        .unwrap()
        .unwrap();
    assert!(text(&r).starts_with("Access granted: view"), "{}", text(&r));
}

#[tokio::test]
async fn event_stream_announces_tool_changes() {
    let t = setup(vec![]);
    let sid = init(&t.app, None).await;
    let r = t
        .app
        .clone()
        .oneshot(
            Request::get("/mcp")
                .header("accept", "text/event-stream")
                .header("mcp-session-id", &sid)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::OK);
    assert_eq!(r.headers()["content-type"], "text/event-stream");
    let mut body = r.into_body();
    let Some(LoginState::Pending { code, .. }) = t.mcp.hub().login(&sid) else {
        panic!()
    };
    t.mcp
        .hub()
        .approve(&code, Scopes::new([Scope::View]), None)
        .unwrap();
    let f = tokio::time::timeout(Duration::from_secs(5), body.frame())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    let s = String::from_utf8(f.into_data().unwrap().to_vec()).unwrap();
    assert!(s.contains("notifications/tools/list_changed"), "{s}");
    // Without Accept: text/event-stream, GET is not allowed.
    let r = send(
        &t.app,
        Request::get("/mcp")
            .header("mcp-session-id", &sid)
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(r.status, StatusCode::METHOD_NOT_ALLOWED);
    // Disconnected from the UI: the stream ends.
    let ui = t.mcp.hub().snapshot().sessions[0].id.clone();
    t.mcp.hub().disconnect(&ui).unwrap();
    let end = tokio::time::timeout(Duration::from_secs(5), body.frame())
        .await
        .unwrap();
    assert!(end.is_none());
}

#[tokio::test]
async fn keyboard_and_mouse_tools_reach_the_hid() {
    let t = setup(vec![entry("all", TOKEN, &Scope::ALL)]);
    let sid = init(&t.app, Some(TOKEN)).await;
    let r = call_tool(
        &t.app,
        &sid,
        Some(TOKEN),
        "press_keys",
        json!({"keys": "ctrl+alt+delete"}),
    )
    .await;
    assert_eq!(r.body["result"]["isError"], false, "{:?}", r.body);
    let k = |n: &str, down| HidEvent::Key {
        key: Key::from_web_name(n).unwrap(),
        down,
    };
    assert_eq!(
        t.hid.events(),
        vec![
            k("ControlLeft", true),
            k("AltLeft", true),
            k("Delete", true),
            k("Delete", false),
            k("AltLeft", false),
            k("ControlLeft", false),
        ]
    );
    let r = call_tool(
        &t.app,
        &sid,
        Some(TOKEN),
        "press_keys",
        json!({"keys": "ctrl+nosuchkey"}),
    )
    .await;
    assert_eq!(r.body["result"]["isError"], true);

    let r = call_tool(
        &t.app,
        &sid,
        Some(TOKEN),
        "type_text",
        json!({"text": "Hi\u{e9}"}),
    )
    .await;
    assert!(
        text(&r).contains("Typed 2") && text(&r).contains("Skipped 1"),
        "{}",
        text(&r)
    );

    // The mouse needs the screen's size first.
    let r = call_tool(
        &t.app,
        &sid,
        Some(TOKEN),
        "mouse_move",
        json!({"x": 1, "y": 1}),
    )
    .await;
    assert!(text(&r).contains("screenshot first"), "{}", text(&r));
    let screen = Screen::full(100, 50);
    t.mcp.hub().set_screen(&sid, screen);
    let before = t.hid.events().len();
    let r = call_tool(
        &t.app,
        &sid,
        Some(TOKEN),
        "mouse_click",
        json!({"x": 99, "y": 0, "count": 2}),
    )
    .await;
    assert_eq!(r.body["result"]["isError"], false, "{:?}", r.body);
    let ev = t.hid.events()[before..].to_vec();
    let first_press = ev
        .iter()
        .position(|e| matches!(e, HidEvent::MouseButton { down: true, .. }))
        .unwrap();
    assert!(first_press >= 2, "the pointer glides there: {ev:?}");
    let (x, y) = screen.wire(99.0, 0.0);
    assert_eq!(ev[first_press - 1], HidEvent::MouseAbs { x, y });
    // Press, release, the point again (as the page sends it with a press), press, release.
    let press = |down| HidEvent::MouseButton {
        button: MouseButton::Left,
        down,
    };
    assert_eq!(
        ev[first_press..],
        [
            press(true),
            press(false),
            HidEvent::MouseAbs { x, y },
            press(true),
            press(false)
        ]
    );
    let r = call_tool(
        &t.app,
        &sid,
        Some(TOKEN),
        "mouse_move",
        json!({"x": 100, "y": 0}),
    )
    .await;
    assert!(text(&r).contains("outside"), "{}", text(&r));

    // A pillarboxed picture (an iPad mirrored): the pointer's range is the picture's.
    let ipad = Screen {
        width: 1920,
        height: 1080,
        area: pointer::Area {
            x: 177,
            y: 0,
            w: 1568,
            h: 1080,
        },
    };
    t.mcp.hub().set_screen(&sid, ipad);
    let r = call_tool(
        &t.app,
        &sid,
        Some(TOKEN),
        "mouse_move",
        json!({"x": 100, "y": 5}),
    )
    .await;
    assert!(text(&r).contains("black bars"), "{}", text(&r));
    let before = t.hid.events().len();
    call_tool(
        &t.app,
        &sid,
        Some(TOKEN),
        "mouse_move",
        json!({"x": 1305, "y": 540}),
    )
    .await;
    let Some(&HidEvent::MouseAbs { x, .. }) = t.hid.events().last() else {
        panic!("a move");
    };
    assert!(t.hid.events().len() > before + 1);
    let landed = 177.0 + (f64::from(x) + 32768.0) / 65535.0 * 1568.0;
    assert!((landed - 1305.5).abs() < 0.1, "{landed}");

    // A drag: press at the first point, moves with the button held, release at the last.
    let before = t.hid.events().len();
    let r = call_tool(
        &t.app,
        &sid,
        Some(TOKEN),
        "mouse_drag",
        json!({"path": [[400, 300], [460, 300], [460, 340]], "spacing": 10, "step_ms": 0}),
    )
    .await;
    assert_eq!(r.body["result"]["isError"], false, "{:?}", r.body);
    let ev = t.hid.events()[before..].to_vec();
    let down = ev
        .iter()
        .position(|e| matches!(e, HidEvent::MouseButton { down: true, .. }))
        .unwrap();
    assert_eq!(
        ev.last(),
        Some(&HidEvent::MouseButton {
            button: MouseButton::Left,
            down: false
        })
    );
    let held = &ev[down + 1..ev.len() - 1];
    assert_eq!(held.len(), 10, "{held:?}");
    assert!(held.iter().all(|e| matches!(e, HidEvent::MouseAbs { .. })));
    let (x, y) = ipad.wire(460.0, 340.0);
    assert_eq!(held[9], HidEvent::MouseAbs { x, y });
    let r = call_tool(
        &t.app,
        &sid,
        Some(TOKEN),
        "mouse_drag",
        json!({"path": [[400, 300], [50, 300]]}),
    )
    .await;
    assert!(
        text(&r).contains("point 1") && text(&r).contains("black bars"),
        "{}",
        text(&r)
    );

    t.mcp.hub().set_screen(&sid, screen);
    let before = t.hid.events().len();
    call_tool(
        &t.app,
        &sid,
        Some(TOKEN),
        "mouse_scroll",
        json!({"direction": "down", "steps": 2}),
    )
    .await;
    assert_eq!(
        t.hid.events()[before..],
        [HidEvent::Wheel { dy: -1 }, HidEvent::Wheel { dy: -1 }]
    );
    // The log has the calls, never the typed text.
    let log = t.mcp.hub().snapshot().log;
    assert_eq!(log.len(), 5, "log_size");
    assert_eq!(log[0].tool, "mouse_scroll");
    assert_eq!(log[1].tool, "mouse_drag");
    assert!(log.iter().all(|e| !e.detail.contains("Hi")));
    let _ = &t.ctrl;
}

/// A screen that is black until something reaches the HID.
struct Sleeper {
    hid: Arc<MockHid>,
    wakes: bool,
}

impl crate::video::VideoSource for Sleeper {
    fn next_frame(&mut self) -> anyhow::Result<crate::video::SourceEvent> {
        std::thread::sleep(Duration::from_millis(20));
        let y = if self.wakes && !self.hid.events().is_empty() {
            180
        } else {
            16
        };
        let mut data = vec![128u8; 64 * 64 * 3 / 2];
        data[..64 * 64].fill(y);
        Ok(crate::video::SourceEvent::Frame(crate::video::RawFrame {
            format: crate::video::PixelFormat::I420,
            width: 64,
            height: 64,
            captured_us: crate::video::now_us(),
            data: data.into(),
        }))
    }
}

struct NoEncoder;

impl crate::video::Encoder for NoEncoder {
    fn encode(
        &mut self,
        _: &crate::video::RawFrame,
    ) -> anyhow::Result<Option<crate::video::EncodedFrame>> {
        Ok(None)
    }
    fn set_bitrate_kbps(&mut self, _: u32) {}
    fn set_gop(&mut self, _: u32) {}
    fn force_keyframe(&mut self) {}
}

async fn wake(wakes: bool, lit_before: bool, scopes: &[Scope]) -> (T, Res) {
    let mut t = setup(vec![entry("wake", TOKEN, scopes)]);
    if lit_before {
        t.hid.key(Key::from_web_name("ShiftLeft").unwrap(), true);
    }
    let mut deps = t.mcp.0.deps.clone();
    deps.pipeline = Some(crate::video::Pipeline::new(
        Box::new(Sleeper {
            hid: t.hid.clone(),
            wakes,
        }),
        Box::new(NoEncoder),
        Default::default(),
    ));
    let cfg = McpConfig {
        enabled: true,
        tokens: vec![entry("wake", TOKEN, scopes)],
        ..Default::default()
    };
    t.mcp = Mcp::new(&cfg, Path::new("."), deps, "https", 8443);
    t.app = routes(t.mcp.clone()).layer(MockConnectInfo(SocketAddr::from(([192, 0, 2, 9], 4000))));
    let sid = init(&t.app, Some(TOKEN)).await;
    let r = call_tool(
        &t.app,
        &sid,
        Some(TOKEN),
        "wake_target",
        json!({"wait_secs": 1}),
    )
    .await;
    (t, r)
}

#[tokio::test]
async fn wake_target_waits_for_a_picture_without_clicking_or_typing() {
    let (t, r) = wake(true, false, &Scope::ALL).await;
    assert!(text(&r).starts_with("woke: yes"), "{:?}", r.body);
    assert_eq!(r.body["result"]["content"][1]["type"], "image");
    let ev = t.hid.events();
    let shift = Key::from_web_name("ShiftLeft").unwrap();
    assert_eq!(ev.len(), 4, "{ev:?}");
    assert!(ev.iter().all(
        |e| matches!(e, HidEvent::MouseAbs { .. } | HidEvent::MouseRel { .. })
            || matches!(e, HidEvent::Key { key, .. } if *key == shift)
    ));

    let (_, r) = wake(false, false, &[Scope::Control]).await;
    assert!(text(&r).starts_with("woke: no"), "{:?}", r.body);
    assert_eq!(r.body["result"]["isError"], false);
    assert_eq!(
        r.body["result"]["content"].as_array().unwrap().len(),
        1,
        "no picture without the view scope"
    );

    let (_, r) = wake(true, true, &Scope::ALL).await;
    assert!(text(&r).starts_with("woke: already_on"), "{:?}", r.body);
}

#[tokio::test]
async fn settings_tools_change_the_pages_settings() {
    let t = setup(vec![entry("all", TOKEN, &Scope::ALL)]);
    let sid = init(&t.app, Some(TOKEN)).await;
    t.mcp.hub().set_screen(&sid, Screen::full(100, 50));
    let call = |name, args| call_tool(&t.app, &sid, Some(TOKEN), name, args);
    let v = |r: &Res| serde_json::from_str::<Value>(&text(r)).unwrap();
    assert_eq!(
        v(&call("settings_get", json!({})).await)["keep_awake"]["mode"],
        "off"
    );
    let r = call(
        "settings_set",
        json!({"pointer": {"mode": "relative"}, "keep_awake": {"mode": "always"}}),
    )
    .await;
    assert_eq!(v(&r)["pointer"]["absolute"], false, "{}", text(&r));
    assert_eq!(v(&r)["keep_awake"]["mode"], "always");
    assert!(!t.ctrl.pointer_absolute(), "the page's setting");
    let r = call("mouse_move", json!({"x": 1, "y": 1})).await;
    assert!(text(&r).contains("settings_set"), "{}", text(&r));
    for bad in [
        json!({}),
        json!({"auth": {}}),
        json!({"pointer": {"mode": "touch"}}),
        json!({"keep_awake": {"idle_secs": 0}}),
        json!({"video": {"fps_limit": 30}}),
    ] {
        let r = call("settings_set", bad.clone()).await;
        assert_eq!(r.body["result"]["isError"], true, "{bad}");
    }
}

#[test]
fn key_names_and_coordinates() {
    let k = |n| Key::from_web_name(n).unwrap();
    let c = tools::parse_combos("Ctrl+Shift+Esc  win+r f12 a 1 / enter").unwrap();
    assert_eq!(c[0], vec![k("ControlLeft"), k("ShiftLeft"), k("Escape")]);
    assert_eq!(c[1], vec![k("MetaLeft"), k("KeyR")]);
    assert_eq!(c[2], vec![k("F12")]);
    assert_eq!(c[3], vec![k("KeyA")]);
    assert_eq!(c[4], vec![k("Digit1")]);
    assert_eq!(c[5], vec![k("Slash")]);
    assert_eq!(c[6], vec![k("Enter")]);
    assert_eq!(
        tools::parse_combos("NumpadEnter").unwrap()[0],
        vec![k("NumpadEnter")]
    );
    assert!(tools::parse_combos("ctrl++").is_err());
    assert!(tools::parse_combos("").is_err());
    assert!(tools::parse_combos("f25").is_err());
    let wire = |x: u32, size: u32| Screen::full(size, 1).wire(f64::from(x), 0.0).0;
    assert!(wire(0, 1).abs() <= 1, "the middle");
    assert!(wire(0, 1000) < -32700);
    assert!(wire(999, 1000) > 32700);
}

#[test]
fn codes_are_short_and_unambiguous() {
    let h = Hub::new(hub::Settings {
        pairing: true,
        code_ttl: Duration::from_secs(60),
        log_size: 1,
    });
    let mut seen = std::collections::HashSet::new();
    for _ in 0..16 {
        let sid = h.create(Default::default(), None, None).unwrap();
        let Some(LoginState::Pending { code, .. }) = h.login(&sid) else {
            panic!()
        };
        assert!(code
            .chars()
            .all(|c| c == '-' || "ABCDEFGHJKMNPQRSTUVWXYZ23456789".contains(c)));
        assert!(seen.insert(code));
    }
    let sid = h.create(Default::default(), None, None).unwrap();
    assert_eq!(h.login(&sid), Some(LoginState::Full), "MAX_PENDING");
    assert_eq!(hub::normalise_code("k7m4q2"), "K7M-4Q2");
}

#[test]
fn pairing_off_offers_no_code() {
    let h = Hub::new(hub::Settings {
        pairing: false,
        code_ttl: Duration::from_secs(60),
        log_size: 1,
    });
    let sid = h.create(Default::default(), None, None).unwrap();
    assert_eq!(h.login(&sid), Some(LoginState::Off));
}

// ---- the web UI side: the login cookie and MCP tokens never stand in for each other ----

async fn login_cookie(app: &Router) -> String {
    let r = app
        .clone()
        .oneshot(
            Request::post("/api/login")
                .header("host", "kvm.test:8443")
                .header("content-type", "application/json")
                .body(Body::from(json!({ "password": PW }).to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::OK);
    r.headers()["set-cookie"]
        .to_str()
        .unwrap()
        .split(';')
        .next()
        .unwrap()
        .to_owned()
}

fn full_app(t: &T) -> Router {
    let auth = crate::auth::Auth::with_params(
        &crate::config::Auth {
            password_hash: crate::auth::password::hash(PW, &cheap()).unwrap(),
            ..Default::default()
        },
        None,
        cheap(),
    );
    let state = crate::web::AppState {
        mcp: Some(t.mcp.clone()),
        ..Default::default()
    };
    crate::web::app_with(auth, t.ctrl.clone(), &state)
        .merge(routes(t.mcp.clone()))
        .layer(MockConnectInfo(SocketAddr::from(([192, 0, 2, 9], 4000))))
}

fn ui_req(
    method: &str,
    uri: &str,
    cookie: Option<&str>,
    bearer: Option<&str>,
    body: Option<Value>,
) -> Request<Body> {
    let mut b = Request::builder()
        .method(method)
        .uri(uri)
        .header("host", "kvm.test:8443")
        .header("content-type", "application/json");
    if let Some(c) = cookie {
        b = b.header("cookie", c);
    }
    if let Some(t) = bearer {
        b = b.header("authorization", format!("Bearer {t}"));
    }
    b.body(Body::from(body.map(|v| v.to_string()).unwrap_or_default()))
        .unwrap()
}

#[tokio::test]
async fn cookie_and_token_are_separate() {
    let t = setup(vec![entry("all", TOKEN, &Scope::ALL)]);
    let app = full_app(&t);
    let cookie = login_cookie(&app).await;

    // A token opens no UI or API route.
    for (m, u) in [
        ("GET", "/api/mcp"),
        ("GET", "/api/media"),
        ("POST", "/api/hid/paste"),
    ] {
        let r = send(&app, ui_req(m, u, None, Some(TOKEN), None)).await;
        assert_eq!(r.status, StatusCode::UNAUTHORIZED, "{m} {u}");
    }
    // The browser's cookie gives an MCP session nothing: only the login tool.
    let mut req = post_req(
        None,
        None,
        &json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {}}),
    );
    req.headers_mut()
        .insert("cookie", HeaderValue::from_str(&cookie).unwrap());
    let r = send(&app, req).await;
    let sid = r.headers["mcp-session-id"].to_str().unwrap().to_owned();
    let mut req = post_req(
        Some(&sid),
        None,
        &json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list"}),
    );
    req.headers_mut()
        .insert("cookie", HeaderValue::from_str(&cookie).unwrap());
    assert_eq!(names(&send(&app, req).await), vec!["unkvm_login"]);
    // The token works on /mcp in the same app.
    let a = init(&app, Some(TOKEN)).await;
    let r = rpc(&app, &a, Some(TOKEN), "tools/list", json!({})).await;
    assert!(names(&r).contains(&"screenshot".into()));
}

#[tokio::test]
async fn the_ui_approves_lists_and_disconnects() {
    let t = setup(vec![entry("all", TOKEN, &Scope::ALL)]);
    let app = full_app(&t);
    let cookie = login_cookie(&app).await;
    let sid = init(&app, None).await;
    let tok = init(&app, Some(TOKEN)).await;
    let _ = call_tool(&app, &sid, None, "unkvm_login", json!({})).await;

    let r = send(&app, ui_req("GET", "/api/mcp", Some(&cookie), None, None)).await;
    assert_eq!(r.status, StatusCode::OK);
    assert_eq!(r.body["enabled"], true);
    let code = r.body["pending"][0]["code"].as_str().unwrap().to_owned();
    assert_eq!(r.body["pending"][0]["client"]["name"], "claude-code");
    assert_eq!(r.body["tokens"], json!(["all"]));
    // Bad requests.
    let r = send(
        &app,
        ui_req(
            "POST",
            "/api/mcp/pairing/approve",
            Some(&cookie),
            None,
            Some(json!({"code": code, "scopes": []})),
        ),
    )
    .await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST);
    let r = send(
        &app,
        ui_req(
            "POST",
            "/api/mcp/pairing/approve",
            Some(&cookie),
            None,
            Some(json!({"code": code, "scopes": ["root"]})),
        ),
    )
    .await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST);
    // Approve without a login: refused by the guard.
    let r = send(
        &app,
        ui_req(
            "POST",
            "/api/mcp/pairing/approve",
            None,
            None,
            Some(json!({"code": code, "scopes": ["view"]})),
        ),
    )
    .await;
    assert_eq!(r.status, StatusCode::UNAUTHORIZED);
    let r = send(
        &app,
        ui_req(
            "POST",
            "/api/mcp/pairing/approve",
            Some(&cookie),
            None,
            Some(json!({"code": code, "scopes": ["view", "media"], "duration_s": 3600})),
        ),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK, "{:?}", r.body);
    let r = send(
        &app,
        ui_req(
            "POST",
            "/api/mcp/pairing/approve",
            Some(&cookie),
            None,
            Some(json!({"code": code, "scopes": ["view"]})),
        ),
    )
    .await;
    assert_eq!(r.status, StatusCode::NOT_FOUND, "single use");

    let r = send(&app, ui_req("GET", "/api/mcp", Some(&cookie), None, None)).await;
    let sessions = r.body["sessions"].as_array().unwrap().clone();
    assert_eq!(sessions.len(), 2);
    let paired = sessions.iter().find(|s| s["auth"] == "pairing").unwrap();
    assert_eq!(paired["scopes"], json!(["view", "media"]));
    assert!(paired["expires_in_s"].as_u64().unwrap() > 3500);
    let token_s = sessions.iter().find(|s| s["auth"] == "token").unwrap();
    assert_eq!(token_s["token"], "all");
    assert!(r.body["log"]
        .as_array()
        .unwrap()
        .iter()
        .any(|e| e["tool"] == "unkvm_login"));

    // Disconnect the token session: it ends, and the token is held off until resumed.
    let uri = format!(
        "/api/mcp/sessions/{}/disconnect",
        token_s["id"].as_str().unwrap()
    );
    let r = send(&app, ui_req("POST", &uri, Some(&cookie), None, None)).await;
    assert_eq!(r.body["suspended_token"], "all");
    let r = rpc(&app, &tok, Some(TOKEN), "ping", json!({})).await;
    assert_eq!(r.status, StatusCode::FORBIDDEN);
    let r = post(
        &app,
        None,
        Some(TOKEN),
        json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {}}),
    )
    .await;
    assert_eq!(r.status, StatusCode::FORBIDDEN);
    let r = send(
        &app,
        ui_req(
            "POST",
            "/api/mcp/tokens/all/resume",
            Some(&cookie),
            None,
            None,
        ),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK);
    init(&app, Some(TOKEN)).await;
    // Disconnect the paired one: its client must start over (and pair again).
    let uri = format!(
        "/api/mcp/sessions/{}/disconnect",
        paired["id"].as_str().unwrap()
    );
    let r = send(&app, ui_req("POST", &uri, Some(&cookie), None, None)).await;
    assert_eq!(r.status, StatusCode::OK);
    assert_eq!(
        rpc(&app, &sid, None, "ping", json!({})).await.status,
        StatusCode::NOT_FOUND
    );
}

#[tokio::test]
async fn the_ui_routes_say_off_without_mcp() {
    let r = send(
        &crate::web::router_with(&Default::default()),
        ui_req("GET", "/api/mcp", None, None, None),
    )
    .await;
    assert_eq!(r.body, json!({"enabled": false}));
    let r = send(
        &crate::web::router_with(&Default::default()),
        ui_req(
            "POST",
            "/api/mcp/pairing/deny",
            None,
            None,
            Some(json!({"code": "x"})),
        ),
    )
    .await;
    assert_eq!(r.status, StatusCode::NOT_FOUND);
}

#[test]
fn config_defaults_and_roundtrip() {
    let c = McpConfig::default();
    assert!(!c.enabled && c.pairing && c.http_listen.is_empty());
    let t: crate::config::Config = toml::from_str(
        "[mcp]\nenabled = true\n[[mcp.token]]\nname = \"a\"\nhash = \"h\"\nscopes = [\"view\", \"media\"]\n",
    )
    .unwrap();
    assert_eq!(t.mcp.tokens[0].scopes, vec![Scope::View, Scope::Media]);
    assert!(
        toml::from_str::<crate::config::Config>("[[mcp.token]]\nscopes = [\"root\"]\n").is_err()
    );
    assert!(!crate::config::Config::default()
        .to_toml()
        .contains("[[mcp.token]]"));
}
