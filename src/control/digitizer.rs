// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Ahmet OZER
// Copyright (C) 2026 Ahmet OZER

//! `PUT /api/hid/digitizer`: switch the USB gadget's pen & touch digitizer at run time
//! (docs/digitizer.md "Changing the mode at run time"). Kept in memory; the web UI's Save writes
//! it into the config file of the instance with the gadget (`src/web/save.rs`).

use super::Control;
use crate::hid::DigitizerMode;
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde_json::{json, Value};
use std::time::{Duration, Instant};

/// The answer is given up after this long (a helper's switch is answered within ~25 s).
const SWITCH_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Req {
    pub mode: DigitizerMode,
}

fn status(code: &str) -> StatusCode {
    match code {
        "helper_not_connected" => StatusCode::SERVICE_UNAVAILABLE,
        "failed" => StatusCode::BAD_GATEWAY,
        "timeout" => StatusCode::GATEWAY_TIMEOUT,
        _ => StatusCode::CONFLICT,
    }
}

impl Control {
    /// Switch the digitizer (the page and the MCP tool): the status and the JSON answer.
    pub async fn set_digitizer(&self, mode: DigitizerMode) -> (StatusCode, Value) {
        let hid = &self.0.hid;
        let by = hid.stats().reset_by.unwrap_or_else(|| "local".into());
        let started = Instant::now();
        let fail = |code: &str, error: String| {
            tracing::warn!("control: pen & touch {}: {error}", mode.name());
            (
                status(code),
                json!({"ok": false, "code": code, "error": error, "by": by, "mode": mode}),
            )
        };
        let rx = match hid.set_digitizer(mode) {
            Ok(rx) => rx,
            Err(e) => {
                let code = match &e {
                    crate::hid::ResetError::Refused(m) if m.contains("running") => "busy",
                    e => e.code(),
                };
                return fail(code, e.to_string());
            }
        };
        tracing::info!(
            "control: pen & touch {} requested, done by {by}",
            mode.name()
        );
        match tokio::time::timeout(SWITCH_TIMEOUT, rx).await {
            Ok(Ok(Ok(message))) => (
                StatusCode::OK,
                json!({"ok": true, "mode": mode, "by": by, "message": message,
                       "took_ms": started.elapsed().as_millis() as u64}),
            ),
            Ok(Ok(Err(e))) => fail(e.code(), e.to_string()),
            Ok(Err(_)) => fail("failed", "The HID backend stopped".into()),
            Err(_) => fail(
                "timeout",
                format!(
                    "Pen & touch did not finish within {} s",
                    SWITCH_TIMEOUT.as_secs()
                ),
            ),
        }
    }
}

pub(super) async fn put_digitizer(
    State(ctrl): State<Control>,
    body: Result<Json<Req>, axum::extract::rejection::JsonRejection>,
) -> Response {
    let Ok(Json(req)) = body else {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"ok": false, "code": "bad_request",
                        "error": "expected {\"mode\": \"off\" | \"pen\" | \"touch\" | \"pen+touch\"}"})),
        )
            .into_response();
    };
    let (st, body) = ctrl.set_digitizer(req.mode).await;
    (st, Json(body)).into_response()
}
