// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Ahmet OZER

//! The web UI's MCP routes, under `/api/` (so a login is needed, as for every API route, also
//! through the remote tunnel; an MCP token is never accepted here):
//!
//! - `GET /api/mcp`: `{enabled}`, and when on: pending pairing requests, sessions, suspended
//!   tokens, the recent tool calls.
//! - `POST /api/mcp/pairing/approve` `{code, scopes, duration_s}` (`duration_s` null: until
//!   restart), `POST /api/mcp/pairing/deny` `{code}`.
//! - `POST /api/mcp/sessions/{id}/disconnect`: end a session (a token's is suspended until
//!   restart), `POST /api/mcp/tokens/{name}/resume`.

use super::config::{Scope, Scopes};
use super::hub::DecideError;
use super::Mcp;
use crate::auth::err;
use axum::{
    extract::{DefaultBodyLimit, Path, State},
    http::StatusCode,
    response::{IntoResponse, Response},
    routing::{get, post},
    Json, Router,
};
use serde::Deserialize;
use serde_json::json;
use std::time::Duration;

pub fn routes(mcp: Option<Mcp>) -> Router {
    Router::new()
        .route("/api/mcp", get(status))
        .route("/api/mcp/pairing/approve", post(approve))
        .route("/api/mcp/pairing/deny", post(deny))
        .route("/api/mcp/sessions/{id}/disconnect", post(disconnect))
        .route("/api/mcp/tokens/{name}/resume", post(resume))
        .layer(DefaultBodyLimit::max(4096))
        .with_state(mcp)
}

fn off() -> Response {
    err(
        StatusCode::NOT_FOUND,
        "MCP is off on this device ([mcp] enabled = false)",
    )
}

async fn status(State(m): State<Option<Mcp>>) -> Response {
    let Some(m) = m else {
        return Json(json!({ "enabled": false })).into_response();
    };
    let s = m.hub().snapshot();
    Json(json!({
        "enabled": true,
        "pairing": s.pairing,
        "pending": s.pending,
        "sessions": s.sessions,
        "suspended": s.suspended,
        "tokens": m.token_names(),
        "log": s.log,
        "ui_scheme": m.0.ui_scheme,
        "http_port": m.0.http_port,
    }))
    .into_response()
}

#[derive(Deserialize)]
struct ApproveBody {
    code: String,
    scopes: Vec<String>,
    /// Seconds; null or absent: until unkvm restarts.
    #[serde(default)]
    duration_s: Option<u64>,
}

async fn approve(State(m): State<Option<Mcp>>, Json(b): Json<ApproveBody>) -> Response {
    let Some(m) = m else { return off() };
    let mut scopes = Vec::new();
    for s in &b.scopes {
        match Scope::parse(s) {
            Some(x) => scopes.push(x),
            None => return err(StatusCode::BAD_REQUEST, &format!("unknown scope {s:?}")),
        }
    }
    let scopes = Scopes::new(scopes);
    if scopes.is_empty() {
        return err(
            StatusCode::BAD_REQUEST,
            "choose at least one of view, control, media",
        );
    }
    let duration = match b.duration_s {
        None => None,
        Some(s) if s >= 60 => Some(Duration::from_secs(s)),
        Some(_) => return err(StatusCode::BAD_REQUEST, "duration_s must be at least 60"),
    };
    match m.hub().approve(&b.code, scopes, duration) {
        Ok(client) => Json(json!({ "ok": true, "client": client })).into_response(),
        Err(e) => decide_error(e),
    }
}

fn decide_error(e: DecideError) -> Response {
    match e {
        DecideError::NoSuchCode => err(
            StatusCode::NOT_FOUND,
            "no pending request with this code (wrong, expired or already used)",
        ),
        DecideError::SessionGone => err(
            StatusCode::GONE,
            "the AI client that asked is no longer connected",
        ),
    }
}

#[derive(Deserialize)]
struct CodeBody {
    code: String,
}

async fn deny(State(m): State<Option<Mcp>>, Json(b): Json<CodeBody>) -> Response {
    let Some(m) = m else { return off() };
    match m.hub().deny(&b.code) {
        Ok(()) => Json(json!({ "ok": true })).into_response(),
        Err(e) => decide_error(e),
    }
}

async fn disconnect(State(m): State<Option<Mcp>>, Path(id): Path<String>) -> Response {
    let Some(m) = m else { return off() };
    match m.hub().disconnect(&id) {
        Some(token) => Json(json!({ "ok": true, "suspended_token": token })).into_response(),
        None => err(StatusCode::NOT_FOUND, "no such session"),
    }
}

async fn resume(State(m): State<Option<Mcp>>, Path(name): Path<String>) -> Response {
    let Some(m) = m else { return off() };
    if m.hub().resume_token(&name) {
        Json(json!({ "ok": true })).into_response()
    } else {
        err(StatusCode::NOT_FOUND, "this token is not suspended")
    }
}
