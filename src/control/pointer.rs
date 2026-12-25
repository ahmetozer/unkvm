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
use std::path::PathBuf;

/// Where the settings are saved.
pub(super) struct Store {
    pub config_path: Option<PathBuf>,
    pub read_only: crate::state::ReadOnlyCheck,
    /// One request at a time: memory and file stay in the same order.
    pub put: tokio::sync::Mutex<()>,
    pub save_warned: std::sync::atomic::AtomicBool,
}

impl Default for Store {
    fn default() -> Self {
        Self {
            config_path: None,
            read_only: std::sync::Arc::new(|_: &std::path::Path| false),
            put: Default::default(),
            save_warned: Default::default(),
        }
    }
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
    /// The pointer settings and what they give now, as `GET /api/hid/pointer` answers.
    pub fn pointer_info(&self) -> Value {
        describe(&self.0)
    }

    /// `PUT /api/hid/pointer` (and the MCP tool): apply, tell every viewer and save. The answer
    /// has `saved`.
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
    let cp = store.config_path.clone();
    let ro = store.read_only.clone();
    let saved = tokio::task::spawn_blocking(move || {
        crate::state::save_keys(cp.as_deref(), &*ro, |doc| {
            use toml_edit::{value, Array};
            crate::config::set_key(doc, "hid", "pointer", value(new.mode.name()));
            let mut a = Array::new();
            for v in new.area.percent() {
                a.push(v);
            }
            crate::config::set_key(doc, "hid", "pointer_area", value(a));
        })
    })
    .await
    .unwrap_or_else(|e| crate::state::Saved::Failed(e.to_string()));
    let failed = matches!(saved, crate::state::Saved::Failed(_));
    if crate::state::first_failure(&store.save_warned, !failed) {
        if let crate::state::Saved::Failed(why) = &saved {
            tracing::warn!("hid: pointer settings are applied but could not be saved ({why})");
        }
    }
    let mut r = describe(inner);
    match &saved {
        crate::state::Saved::Config => r["saved"] = json!(true),
        crate::state::Saved::ReadOnly => {
            r["saved"] = json!(false);
            r["read_only"] = json!(true);
        }
        crate::state::Saved::Failed(why) => {
            r["saved"] = json!(false);
            r["save_error"] = json!(why);
        }
    }
    Ok(r)
}
