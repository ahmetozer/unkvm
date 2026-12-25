// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Ahmet OZER

//! `GET`/`PUT /api/hid/pointer`: the pointer settings ([`crate::hid::pointer`]) shared by every
//! viewer. Applied in memory at once and published to every control socket (`pointer` message,
//! and `hid` with the resulting `mouse_absolute`), then saved into the config file (`[hid]
//! pointer`, `pointer_area`) unless its filesystem is read-only, like the video settings.

use super::{Control, Inner};
use crate::hid::pointer::{Area, PointerMode, PointerSettings};
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

/// One request at a time changes the settings (`src/web/save.rs` writes them to the config file).
#[derive(Default)]
pub(super) struct Store {
    pub put: tokio::sync::Mutex<()>,
}

/// The `pointer` message and the GET answer.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct PointerInfo {
    pub mode: PointerMode,
    /// `[x, y, width, height]` in percent.
    pub area: [f64; 4],
    /// The backend takes both pointers, so `mode` applies.
    pub switchable: bool,
    /// The page drives the absolute pointer.
    pub absolute: bool,
}

impl PointerInfo {
    pub fn new(s: &PointerSettings, hid: &crate::hid::HidState) -> Self {
        Self {
            mode: s.mode,
            area: s.area.percent(),
            switchable: hid.mouse_switchable,
            absolute: s.absolute(hid.mouse_absolute, hid.mouse_switchable),
        }
    }
}

pub(super) fn describe(inner: &Inner) -> Value {
    let s = *inner.pointer.borrow();
    let hid = inner.hid.state().borrow().clone();
    serde_json::to_value(PointerInfo::new(&s, &hid)).expect("pointer info serializes")
}

pub(super) async fn get_pointer(State(ctrl): State<Control>) -> Json<Value> {
    Json(describe(&ctrl.0))
}

/// The settings to change; the others stay.
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Patch {
    pub mode: Option<PointerMode>,
    /// `[x, y, width, height]` in percent of the target's absolute range.
    pub area: Option<[f64; 4]>,
}

fn bad(msg: &str) -> Response {
    (StatusCode::BAD_REQUEST, Json(json!({ "error": msg }))).into_response()
}

pub(super) async fn put_pointer(
    State(ctrl): State<Control>,
    body: Result<Json<Patch>, axum::extract::rejection::JsonRejection>,
) -> Response {
    let Ok(Json(patch)) = body else {
        return bad("expected {\"mode\": \"default\" | \"absolute\" | \"relative\", \"area\": [x, y, w, h]}");
    };
    match ctrl.set_pointer(patch).await {
        Ok(v) => Json(v).into_response(),
        Err(e) => bad(&e),
    }
}

impl Control {
    /// The pointer settings in force.
    pub fn pointer_settings(&self) -> PointerSettings {
        *self.0.pointer.borrow()
    }

    /// The pointer settings and what they give now, as `GET /api/hid/pointer` answers.
    pub fn pointer_info(&self) -> Value {
        describe(&self.0)
    }

    /// `PUT /api/hid/pointer` (and the MCP tool): apply in memory and tell every viewer.
    pub async fn set_pointer(&self, patch: Patch) -> Result<Value, String> {
        apply(&self.0, patch).await
    }
}

async fn apply(inner: &Inner, patch: Patch) -> Result<Value, String> {
    let area = match patch.area.map(Area::from_percent) {
        None => None,
        Some(Some(a)) => Some(a),
        Some(None) => {
            return Err("area must be [x, y, width, height] in percent: 0 to 100, at least 1 a side, x + width and y + height at most 100".into())
        }
    };
    let store = &inner.pointer_store;
    let _one = store.put.lock().await;
    let mut new: PointerSettings = *inner.pointer.borrow();
    if let Some(m) = patch.mode {
        new.mode = m;
    }
    if let Some(a) = area {
        new.area = a;
    }
    inner.pointer.send_if_modified(|s| {
        let changed = *s != new;
        *s = new;
        changed
    });
    tracing::info!(
        "hid: pointer {}, area {:?} %",
        new.mode.name(),
        new.area.percent()
    );
    Ok(describe(inner))
}
