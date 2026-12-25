// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Ahmet OZER

//! MCP (Model Context Protocol) server: an AI client such as Claude Code drives the target
//! through tools (screenshot, keyboard, mouse, virtual media). docs/mcp.md.
//!
//! Transport: Streamable HTTP at `/mcp` (JSON-RPC 2.0; one message per POST, answered with
//! `application/json`; GET opens a `text/event-stream` for server notifications; DELETE ends
//! the session; `Mcp-Session-Id` names the session). A small hand-written layer: only tools are
//! offered, and it lets each session's authorisation decide what `tools/list` shows.
//!
//! Authorisation (never the browser's session cookie: `/mcp` sits outside `auth::protect`, and
//! a bearer token is not accepted by any `/api` route):
//! - `Authorization: Bearer <token>` of a `[[mcp.token]]` entry: the entry's scopes.
//! - No token: the session sees only `unkvm_login`, which asks for a pairing code that a user
//!   logged in to the web UI approves (`/api/mcp/*`, [`ui`]), in memory only.
//!
//! A request with an `Origin` header that does not match its `Host` is refused (DNS rebinding).

pub mod config;
pub mod hub;
pub mod pointer;
pub mod token;
pub mod tools;
mod ui;

#[cfg(test)]
mod tests;

pub use config::{McpConfig, Scope, Scopes};
pub use ui::routes as ui_routes;

use axum::{
    body::{Body, Bytes, HttpBody},
    extract::{DefaultBodyLimit, State},
    http::{header, HeaderMap, HeaderValue, StatusCode},
    response::{IntoResponse, Response},
    routing::post,
    Json, Router,
};
use hub::{ClientInfo, Hub, Refusal};
use serde_json::{json, Value};
use std::path::Path;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;
use tokio::sync::mpsc;

/// Protocol revisions understood, newest first. The newest is offered to a client asking for
/// one not listed.
pub const PROTOCOLS: &[&str] = &["2025-11-25", "2025-06-18", "2025-03-26"];
const MAX_BODY: usize = 256 * 1024;
const SESSION_HEADER: &str = "mcp-session-id";
const VERSION_HEADER: &str = "mcp-protocol-version";
/// A comment on an idle event stream this often keeps proxies and NAT from closing it.
const SSE_KEEPALIVE: Duration = Duration::from_secs(25);

const INSTRUCTIONS: &str = "unkvm is a KVM: it shows the screen of another computer (the \
target) and types and clicks on it. Take a screenshot first; the mouse tools take pixel \
coordinates of the latest screenshot. If only unkvm_login is listed you have no access yet: \
call it and tell the user the code it returns.";

#[derive(Clone)]
pub struct Mcp(Arc<Inner>);

struct Inner {
    hub: Hub,
    verifier: token::Verifier,
    deps: tools::Deps,
    /// How the web UI is reached: `https` or `http`, and the port of `server.listen`.
    ui_scheme: &'static str,
    ui_port: u16,
    /// Port of `mcp.http_listen`, when set (for the UI's set-up hints).
    http_port: Option<u16>,
}

impl Mcp {
    /// `dir` is the config file's directory (for `[[mcp.token]] file`).
    pub fn new(
        cfg: &McpConfig,
        dir: &Path,
        deps: tools::Deps,
        ui_scheme: &'static str,
        ui_port: u16,
    ) -> Self {
        let hub = Hub::new(hub::Settings {
            pairing: cfg.pairing,
            code_ttl: Duration::from_secs(cfg.pairing_code_secs.clamp(30, 3600)),
            log_size: cfg.log_size.min(1000),
        });
        Self::with_hub(cfg, dir, deps, ui_scheme, ui_port, hub)
    }

    pub(crate) fn with_hub(
        cfg: &McpConfig,
        dir: &Path,
        deps: tools::Deps,
        ui_scheme: &'static str,
        ui_port: u16,
        hub: Hub,
    ) -> Self {
        let http_port = cfg
            .http_listen
            .parse::<std::net::SocketAddr>()
            .ok()
            .map(|a| a.port());
        Self(Arc::new(Inner {
            hub,
            verifier: token::Verifier::new(&cfg.tokens, dir),
            deps,
            ui_scheme,
            ui_port,
            http_port,
        }))
    }

    pub fn hub(&self) -> &Hub {
        &self.0.hub
    }

    pub fn token_names(&self) -> Vec<String> {
        self.0.verifier.names()
    }

    /// Expire codes and approvals every 5 s (also checked on every use).
    pub fn spawn_reaper(&self) {
        let h = self.0.hub.clone();
        tokio::spawn(async move {
            let mut t = tokio::time::interval(Duration::from_secs(5));
            loop {
                t.tick().await;
                h.reap();
            }
        });
    }

    /// The web UI's address for a client that reached `/mcp` with this `Host`.
    fn ui_url(&self, headers: &HeaderMap) -> String {
        let host = headers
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
        let name = if valid { name } else { "<this device>" };
        let default = matches!(
            (self.0.ui_scheme, self.0.ui_port),
            ("https", 443) | ("http", 80)
        );
        let port = if default {
            String::new()
        } else {
            format!(":{}", self.0.ui_port)
        };
        format!("{}://{name}{port}/", self.0.ui_scheme)
    }
}

/// The `/mcp` route (outside the login guard).
pub fn routes(m: Mcp) -> Router {
    Router::new()
        .route("/mcp", post(post_mcp).get(get_mcp).delete(delete_mcp))
        .layer(DefaultBodyLimit::max(MAX_BODY))
        .with_state(m)
}

fn rpc_error(id: Value, code: i64, msg: &str) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "error": { "code": code, "message": msg } })
}

fn rpc_ok(id: Value, result: Value) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "result": result })
}

fn reply(status: StatusCode, body: Value) -> Response {
    (status, Json(body)).into_response()
}

fn refused(status: StatusCode, msg: &str) -> Response {
    reply(status, rpc_error(Value::Null, -32000, msg))
}

/// The newest revision we share with the client.
pub fn negotiate(asked: Option<&str>) -> &'static str {
    asked
        .and_then(|a| PROTOCOLS.iter().find(|p| **p == a))
        .copied()
        .unwrap_or(PROTOCOLS[0])
}

fn short(v: &Value, max: usize) -> String {
    v.as_str()
        .unwrap_or("")
        .chars()
        .filter(|c| !c.is_control())
        .take(max)
        .collect()
}

/// The checks every request goes through: Origin, then the bearer token, if any.
async fn admit(m: &Mcp, headers: &HeaderMap) -> Result<Option<token::TokenId>, Response> {
    if crate::auth::origin_matches(headers) == Some(false) {
        return Err(refused(
            StatusCode::FORBIDDEN,
            "cross-origin request refused",
        ));
    }
    let Some(v) = headers.get(header::AUTHORIZATION) else {
        return Ok(None);
    };
    let unauthorised = |msg: &str| {
        let mut r = refused(StatusCode::UNAUTHORIZED, msg);
        r.headers_mut().insert(
            header::WWW_AUTHENTICATE,
            HeaderValue::from_static("Bearer error=\"invalid_token\""),
        );
        r
    };
    let Some(t) = v
        .to_str()
        .ok()
        .and_then(|s| s.strip_prefix("Bearer ").or(s.strip_prefix("bearer ")))
    else {
        return Err(unauthorised("Authorization must be a Bearer token"));
    };
    let Some(id) = m.0.verifier.verify(t).await else {
        tracing::warn!("mcp: refused an unknown token");
        return Err(unauthorised("unknown token"));
    };
    if m.0.hub.suspended(&id.name) {
        return Err(refused(
            StatusCode::FORBIDDEN,
            "this token was disconnected in the web UI; it works again after a restart or \
             when it is allowed again there",
        ));
    }
    Ok(Some(id))
}

fn session_of(headers: &HeaderMap) -> Option<&str> {
    headers.get(SESSION_HEADER).and_then(|v| v.to_str().ok())
}

/// The session named by the request, checked against its credentials.
fn session(
    m: &Mcp,
    headers: &HeaderMap,
    token: Option<&token::TokenId>,
) -> Result<(String, hub::SessAuth), Response> {
    let Some(sid) = session_of(headers) else {
        return Err(refused(
            StatusCode::BAD_REQUEST,
            "Mcp-Session-Id missing: send initialize first",
        ));
    };
    if let Some(v) = headers.get(VERSION_HEADER).and_then(|v| v.to_str().ok()) {
        if !PROTOCOLS.contains(&v) {
            return Err(refused(
                StatusCode::BAD_REQUEST,
                "unsupported MCP-Protocol-Version",
            ));
        }
    }
    match m.0.hub.check(sid, token.map(|t| &t.digest)) {
        Ok(a) => Ok((sid.to_owned(), a)),
        Err(Refusal::NotFound) => Err(refused(
            StatusCode::NOT_FOUND,
            "no such session (ended, or unkvm restarted): initialize again",
        )),
        Err(Refusal::Forbidden) => Err(refused(
            StatusCode::FORBIDDEN,
            "this session belongs to other credentials",
        )),
    }
}

async fn post_mcp(
    State(m): State<Mcp>,
    crate::web::Peer(peer): crate::web::Peer,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let token = match admit(&m, &headers).await {
        Ok(t) => t,
        Err(r) => return r,
    };
    let Ok(msg) = serde_json::from_slice::<Value>(&body) else {
        return reply(
            StatusCode::BAD_REQUEST,
            rpc_error(Value::Null, -32700, "parse error"),
        );
    };
    if msg.is_array() {
        return reply(
            StatusCode::BAD_REQUEST,
            rpc_error(Value::Null, -32600, "batches are not supported"),
        );
    }
    if msg["jsonrpc"] != "2.0" {
        return reply(
            StatusCode::BAD_REQUEST,
            rpc_error(Value::Null, -32600, "not a JSON-RPC 2.0 message"),
        );
    }
    let id = msg.get("id").cloned().filter(|i| !i.is_null());
    let method = msg["method"].as_str();
    let params = &msg["params"];

    if let (Some("initialize"), Some(id)) = (method, &id) {
        let version = negotiate(params["protocolVersion"].as_str());
        let client = ClientInfo {
            name: short(&params["clientInfo"]["name"], 64),
            version: short(&params["clientInfo"]["version"], 32),
        };
        let how = token
            .as_ref()
            .map_or("no token".to_string(), |t| format!("token {:?}", t.name));
        let Some(sid) = m.0.hub.create(client.clone(), peer, token) else {
            return refused(
                StatusCode::SERVICE_UNAVAILABLE,
                "too many MCP sessions; end one in the unkvm web UI",
            );
        };
        tracing::info!(
            "mcp: session for {:?} {} from {} ({how}, protocol {version})",
            client.name,
            client.version,
            peer.map_or("?".into(), |p| p.ip().to_string())
        );
        let result = json!({
            "protocolVersion": version,
            "capabilities": { "tools": { "listChanged": true } },
            "serverInfo": {
                "name": "unkvm",
                "title": "unkvm KVM",
                "version": env!("CARGO_PKG_VERSION")
            },
            "instructions": INSTRUCTIONS
        });
        let mut r = reply(StatusCode::OK, rpc_ok(id.clone(), result));
        r.headers_mut().insert(
            SESSION_HEADER,
            HeaderValue::from_str(&sid).expect("hex is a valid header"),
        );
        return r;
    }

    let (sid, auth) = match session(&m, &headers, token.as_ref()) {
        Ok(s) => s,
        Err(r) => return r,
    };
    // Notifications and responses: accepted, nothing to answer.
    let (Some(id), Some(method)) = (id, method) else {
        return StatusCode::ACCEPTED.into_response();
    };
    let out = match method {
        "ping" => rpc_ok(id, json!({})),
        "tools/list" => rpc_ok(id, tools::list(auth.scopes())),
        "tools/call" => {
            let name = params["name"].as_str().unwrap_or("");
            match tools::find(name).filter(|t| tools::allowed(t, auth.scopes())) {
                None => rpc_error(
                    id,
                    -32602,
                    &format!("unknown tool {name:?} (or not allowed for this session)"),
                ),
                Some(tool) => {
                    let args = match &params["arguments"] {
                        Value::Null => json!({}),
                        a => a.clone(),
                    };
                    let ctx = tools::Ctx {
                        hub: &m.0.hub,
                        session: &sid,
                        deps: &m.0.deps,
                        view: auth.scopes().is_some_and(|s| s.has(Scope::View)),
                        ui_url: m.ui_url(&headers),
                    };
                    let o = tools::call(&ctx, tool, &args).await;
                    m.0.hub.log(&sid, tool.name, !o.is_error, o.detail.clone());
                    rpc_ok(id, o.result())
                }
            }
        }
        _ => rpc_error(id, -32601, &format!("method not found: {method}")),
    };
    reply(StatusCode::OK, out)
}

/// An event stream fed by a channel.
struct Events(mpsc::Receiver<Bytes>);

impl HttpBody for Events {
    type Data = Bytes;
    type Error = std::convert::Infallible;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<hyper::body::Frame<Bytes>, Self::Error>>> {
        self.0
            .poll_recv(cx)
            .map(|o| o.map(|b| Ok(hyper::body::Frame::data(b))))
    }
}

async fn get_mcp(State(m): State<Mcp>, headers: HeaderMap) -> Response {
    let accepts = headers
        .get_all(header::ACCEPT)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .any(|v| v.contains("text/event-stream"));
    if !accepts {
        return refused(
            StatusCode::METHOD_NOT_ALLOWED,
            "GET opens an event stream: Accept: text/event-stream",
        );
    }
    let token = match admit(&m, &headers).await {
        Ok(t) => t,
        Err(r) => return r,
    };
    let (sid, _) = match session(&m, &headers, token.as_ref()) {
        Ok(s) => s,
        Err(r) => return r,
    };
    let Some((mut tools_rx, mut closed_rx)) = m.0.hub.watch(&sid) else {
        return refused(StatusCode::NOT_FOUND, "no such session");
    };
    tools_rx.borrow_and_update();
    let (tx, rx) = mpsc::channel::<Bytes>(8);
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(SSE_KEEPALIVE);
        tick.reset();
        let changed = Bytes::from(format!(
            "event: message\ndata: {}\n\n",
            json!({ "jsonrpc": "2.0", "method": "notifications/tools/list_changed" })
        ));
        loop {
            let out = tokio::select! {
                r = tools_rx.changed() => match r {
                    Ok(()) => { tools_rx.borrow_and_update(); changed.clone() }
                    Err(_) => break,
                },
                r = closed_rx.changed() => {
                    if r.is_err() || *closed_rx.borrow() { break; }
                    continue;
                }
                _ = tick.tick() => Bytes::from_static(b": keepalive\n\n"),
                _ = tx.closed() => break,
            };
            if tx.send(out).await.is_err() {
                break;
            }
        }
    });
    let mut r = Response::new(Body::new(Events(rx)));
    let h = r.headers_mut();
    h.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/event-stream"),
    );
    h.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-cache"));
    h.insert("x-accel-buffering", HeaderValue::from_static("no"));
    r
}

async fn delete_mcp(State(m): State<Mcp>, headers: HeaderMap) -> Response {
    let token = match admit(&m, &headers).await {
        Ok(t) => t,
        Err(r) => return r,
    };
    let (sid, _) = match session(&m, &headers, token.as_ref()) {
        Ok(s) => s,
        Err(r) => return r,
    };
    m.0.hub.remove(&sid);
    StatusCode::NO_CONTENT.into_response()
}
