// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Ahmet OZER

//! `GET`/`PUT /api/hid/keep_awake`: the keep-awake settings ([`crate::hid::keep_awake`]) and what
//! it does now. Applied at once (to this device's engine, or forwarded to the USB helper) and
//! published to every control socket (`keep_awake` message). Kept in memory; Save in the web
//! page writes them into the config file (`[hid.keep_awake]`), like the pointer settings.

use super::{Control, Inner};
use crate::hid::keep_awake::{Geometry, Mode, Settings, Status};
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

/// The `keep_awake` message and the GET answer: the settings and the status.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct KeepAwakeInfo {
    #[serde(flatten)]
    pub settings: Settings,
    pub status: Status,
}

pub(super) fn info(inner: &Inner) -> KeepAwakeInfo {
    KeepAwakeInfo {
        settings: inner.keep_awake.settings(),
        status: inner.keep_awake.status_now(),
    }
}

pub(super) async fn get_keep_awake(State(ctrl): State<Control>) -> Json<Value> {
    Json(serde_json::to_value(info(&ctrl.0)).expect("serializes"))
}

/// The settings to change; the others stay.
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Patch {
    pub mode: Option<Mode>,
    pub idle_secs: Option<u32>,
    pub radius: Option<u16>,
    pub period_ms: Option<u32>,
    pub interval_ms: Option<u32>,
}

fn bad(msg: &str) -> Response {
    (StatusCode::BAD_REQUEST, Json(json!({ "error": msg }))).into_response()
}

pub(super) async fn put_keep_awake(
    State(ctrl): State<Control>,
    body: Result<Json<Patch>, axum::extract::rejection::JsonRejection>,
) -> Response {
    let Ok(Json(p)) = body else {
        return bad("expected {\"mode\": \"off\" | \"on_stream\" | \"always\", \"idle_secs\", \"radius\", \"period_ms\", \"interval_ms\"}");
    };
    match ctrl.set_keep_awake(p).await {
        Ok(v) => Json(v).into_response(),
        Err(e) => bad(&e),
    }
}

impl Control {
    /// Keep-awake's settings and what it does now, as `GET /api/hid/keep_awake` answers.
    pub fn keep_awake_info(&self) -> KeepAwakeInfo {
        info(&self.0)
    }

    /// `PUT /api/hid/keep_awake` (and the MCP tool): apply in memory.
    pub async fn set_keep_awake(&self, p: Patch) -> Result<Value, String> {
        apply(&self.0, p).await
    }
}

async fn apply(inner: &Inner, p: Patch) -> Result<Value, String> {
    let store = &inner.keep_awake_store;
    let _one = store.put.lock().await;
    let mut new = inner.keep_awake.settings();
    new.mode = p.mode.unwrap_or(new.mode);
    new.idle_secs = p.idle_secs.unwrap_or(new.idle_secs);
    new.radius = p.radius.unwrap_or(new.radius);
    new.period_ms = p.period_ms.unwrap_or(new.period_ms);
    new.interval_ms = p.interval_ms.unwrap_or(new.interval_ms);
    new.check()?;
    inner.keep_awake.set_settings(new);
    tracing::info!(
        "hid: keep-awake {}, after {} s idle, radius {} px, {} ms a circle, a move every {} ms",
        new.mode.name(),
        new.idle_secs,
        new.radius,
        new.period_ms,
        new.interval_ms
    );
    Ok(serde_json::to_value(info(inner)).expect("serializes"))
}

/// How the pointer is driven now, for the engine: the pointer mode in use, the absolute units
/// of one screen pixel (the picture's size and the pointer area), and the area's middle.
pub(super) fn geometry(inner: &Inner) -> Geometry {
    let p = *inner.pointer.borrow();
    let h = inner.hid.state().borrow().clone();
    let v = inner.video.borrow().clone();
    let (w, ht) = if v.width > 0 && v.height > 0 {
        (v.width, v.height)
    } else {
        (1920, 1080)
    };
    let frac = |l: u16| f64::from(l) / f64::from(crate::hid::pointer::AREA_FULL);
    // A pixel of the target's display: of the picture inside black bars when there are any.
    let (dw, dh) = p.content_for((w, ht)).map_or((w, ht), |a| (a.w, a.h));
    Geometry {
        absolute: p.absolute(h.mouse_absolute, h.mouse_switchable),
        abs_per_px: [
            65535.0 * frac(p.area.w) / f64::from(dw.max(1)),
            65535.0 * frac(p.area.h) / f64::from(dh.max(1)),
        ],
        centre: p.area.map(0, 0, (w, ht)),
    }
}

/// Keep the engine's geometry up to date (pointer settings, HID state, picture size).
pub(super) async fn follow_geometry(ctrl: Control) {
    let inner = &*ctrl.0;
    let mut p = inner.pointer.subscribe();
    let mut h = inner.hid.state();
    let mut v = inner.video.subscribe();
    loop {
        p.borrow_and_update();
        h.borrow_and_update();
        v.borrow_and_update();
        inner.keep_awake.set_geometry(geometry(inner));
        tokio::select! {
            r = p.changed() => if r.is_err() { break },
            r = h.changed() => if r.is_err() { break },
            r = v.changed() => if r.is_err() { break },
        }
    }
}
