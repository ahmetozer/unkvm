// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Ahmet OZER

//! `GET /api/settings`: the run-time settings that differ from the config file.
//! `POST /api/settings/save`: write them into it. Every other change of a setting (the web page,
//! the MCP tools) stays in memory until this is asked for. Login required (under `/api/`).

use super::AppState;
use crate::config::Config;
use crate::control::Control;
use crate::hid::pointer::Area;
use crate::state::Saved;
use crate::video::hw_jpeg::DecoderChoice;
use crate::video::EncoderKind;
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde_json::{json, Value};

pub(super) fn routes(state: AppState, ctrl: Control) -> Router {
    Router::new()
        .route("/api/settings", get(get_unsaved))
        .route("/api/settings/save", post(save))
        .with_state((state, ctrl))
}

/// `(key, file's value, value in force)`.
type Change = (&'static str, Value, Value);

/// The video values in force, and what of them differs from the file.
struct Video {
    changes: Vec<Change>,
    capture: Option<crate::video::capture::CaptureMode>,
    jpeg: Option<&'static str>,
    quality: Option<u8>,
    encoder: Option<&'static str>,
}

async fn video(st: &AppState, cfg: &Config) -> Video {
    let mut v = Video {
        changes: Vec::new(),
        capture: None,
        jpeg: None,
        quality: None,
        encoder: None,
    };
    let Some(pipeline) = &st.video else {
        return v;
    };
    let file = super::video::VideoSettings::from_config(&cfg.video);
    let now = *st.settings.lock().unwrap_or_else(|e| e.into_inner());
    v.changes = vec![
        (
            "video.bitrate_kbps",
            json!(file.bitrate_kbps),
            json!(now.bitrate_kbps),
        ),
        (
            "video.fps_limit",
            json!(file.fps_limit),
            json!(now.fps_limit),
        ),
        ("video.gop", json!(file.gop), json!(now.gop)),
        ("video.auto_bitrate", json!(file.auto), json!(now.auto)),
    ];
    if let Some(c) = pipeline.capture().cloned() {
        if let Ok(i) = tokio::task::spawn_blocking(move || c.info()).await {
            let m = i.wanted;
            let f = (cfg.video.width, cfg.video.height, cfg.video.fps);
            if f != (m.width, m.height, m.fps) {
                v.capture = Some(m);
                v.changes.push((
                    "video.capture",
                    json!(format!("{}x{}@{}", f.0, f.1, f.2)),
                    json!(format!("{}x{}@{}", m.width, m.height, m.fps)),
                ));
            }
        }
    }
    let file = DecoderChoice::parse(&cfg.video.jpeg_decoder).unwrap_or(DecoderChoice::Auto);
    let now = st.jpeg_switch.choice();
    if file.name() != now.name() {
        v.jpeg = Some(now.name());
        v.changes
            .push(("video.jpeg_decoder", json!(file.name()), json!(now.name())));
    }
    if let Some(q) = pipeline.quality() {
        let now = q.wanted();
        if cfg.video.jpeg_quality != u32::from(now) {
            v.quality = Some(now);
            v.changes.push((
                "video.jpeg_quality",
                json!(cfg.video.jpeg_quality),
                json!(now),
            ));
        }
    }
    let file = EncoderKind::parse(&cfg.video.encoder).unwrap_or(EncoderKind::Auto);
    let now = st.encoder_switch.choice();
    if file.name() != now.name() {
        v.encoder = Some(now.config_name());
        v.changes
            .push(("video.encoder", json!(file.name()), json!(now.name())));
    }
    v.changes.retain(|(_, a, b)| a != b);
    v
}

/// Pointer and keep-awake.
fn input(st: &AppState, ctrl: &Control, cfg: &Config) -> Vec<Change> {
    let now = ctrl.pointer_settings();
    let area = Area::from_percent(cfg.hid.pointer_area).map(|a| a.percent());
    let mut c = vec![
        (
            "hid.pointer",
            json!(cfg.hid.pointer.name()),
            json!(now.mode.name()),
        ),
        ("hid.pointer_area", json!(area), json!(now.area.percent())),
        (
            "hid.pointer_bars",
            json!(cfg.hid.pointer_bars.name()),
            json!(now.bars.name()),
        ),
    ];
    if !st.helper {
        let (f, n) = (cfg.hid.keep_awake, ctrl.keep_awake().settings());
        c.extend([
            (
                "hid.keep_awake.mode",
                json!(f.mode.name()),
                json!(n.mode.name()),
            ),
            (
                "hid.keep_awake.idle_secs",
                json!(f.idle_secs),
                json!(n.idle_secs),
            ),
            ("hid.keep_awake.radius", json!(f.radius), json!(n.radius)),
            (
                "hid.keep_awake.period_ms",
                json!(f.period_ms),
                json!(n.period_ms),
            ),
            (
                "hid.keep_awake.interval_ms",
                json!(f.interval_ms),
                json!(n.interval_ms),
            ),
        ]);
    }
    c.extend(digitizer(ctrl));
    c.retain(|(_, a, b)| a != b);
    c
}

/// The pen & touch mode in force and in the config file of the instance with the gadget (the
/// helper's when the pointer comes from it), when it can be set at run time.
fn digitizer(ctrl: &Control) -> Option<Change> {
    let h = ctrl.hid_state();
    let (now, saved) = (h.digitizer_mode?, h.digitizer_saved?);
    Some((DIGITIZER_KEY, json!(saved.name()), json!(now.name())))
}

const DIGITIZER_KEY: &str = "hid.otg.digitizer";

/// Write the pen & touch mode: into this config file (then tell the backend it is saved), or
/// by the helper into its own.
async fn save_digitizer(st: &AppState, ctrl: &Control, mode: crate::hid::DigitizerMode) -> Saved {
    let hid = ctrl.hid();
    if let Some(rx) = hid.save_digitizer_remote(mode) {
        return match rx.await {
            Ok(Ok(_)) => Saved::Config,
            Ok(Err(crate::hid::ResetError::Refused(_))) => Saved::ReadOnly,
            Ok(Err(e)) => Saved::Failed(e.to_string()),
            Err(_) => Saved::Failed("the helper link closed".into()),
        };
    }
    let (cp, ro) = (st.config_path.clone(), st.read_only_check());
    let r = tokio::task::spawn_blocking(move || {
        crate::state::save_keys(cp.as_deref(), &*ro, |doc| {
            crate::config::set_sub_key(
                doc,
                "hid",
                "otg",
                "digitizer",
                toml_edit::value(mode.name()),
            )
        })
    })
    .await
    .unwrap_or_else(|e| Saved::Failed(e.to_string()));
    if r == Saved::Config {
        hid.digitizer_saved(mode);
    }
    r
}

async fn load(st: &AppState) -> Result<Config, String> {
    let Some(p) = st.config_path.clone() else {
        return Err("no config file".into());
    };
    tokio::task::spawn_blocking(move || Config::load(Some(&p)))
        .await
        .map_err(|e| e.to_string())?
        .map_err(|_| "the config file cannot be read".into())
}

fn all(input: Vec<Change>, video: Vec<Change>, st: &AppState, cfg: &Config) -> Vec<Change> {
    let mut c = video;
    c.extend(input);
    if let Some(r) = &st.remote {
        c.extend(crate::remote::settings::unsaved(r, cfg));
    }
    c
}

fn error(status: StatusCode, msg: impl Into<String>) -> Response {
    (status, Json(json!({ "error": msg.into() }))).into_response()
}

async fn view(st: &AppState, ctrl: &Control) -> Response {
    let cfg = match load(st).await {
        Ok(c) => c,
        Err(e) => return error(StatusCode::INTERNAL_SERVER_ERROR, e),
    };
    let v = video(st, &cfg).await;
    let changes: Vec<Value> = all(input(st, ctrl, &cfg), v.changes, st, &cfg)
        .into_iter()
        .map(|(key, saved, running)| json!({ "key": key, "saved": saved, "running": running }))
        .collect();
    let read_only = st
        .config_path
        .as_deref()
        .is_some_and(|p| (st.read_only_check())(p));
    Json(json!({ "unsaved": changes, "read_only": read_only })).into_response()
}

async fn get_unsaved(
    State((st, ctrl)): State<(AppState, Control)>,
    _: crate::auth::Session,
) -> Response {
    view(&st, &ctrl).await
}

async fn save(State((st, ctrl)): State<(AppState, Control)>, _: crate::auth::Session) -> Response {
    let cfg = match load(&st).await {
        Ok(c) => c,
        Err(e) => return error(StatusCode::INTERNAL_SERVER_ERROR, e),
    };
    let v = video(&st, &cfg).await;
    let mut input = input(&st, &ctrl, &cfg);
    let digi = input
        .iter()
        .position(|c| c.0 == DIGITIZER_KEY)
        .map(|i| input.remove(i));
    let mut results = Vec::new();
    if let Some((_, _, now)) = digi {
        if let Some(mode) = now
            .as_str()
            .and_then(|m| serde_json::from_value(json!(m)).ok())
        {
            results.push(save_digitizer(&st, &ctrl, mode).await);
        }
    }
    if !v.changes.is_empty() {
        let now = *st.settings.lock().unwrap_or_else(|e| e.into_inner());
        let (cp, ro) = (st.config_path.clone(), st.read_only_check());
        let (capture, jpeg, quality, encoder) = (v.capture, v.jpeg, v.quality, v.encoder);
        let r = tokio::task::spawn_blocking(move || {
            crate::state::save_video_full(
                cp.as_deref(),
                &*ro,
                &now,
                capture.as_ref(),
                jpeg,
                quality,
                encoder,
            )
        })
        .await
        .unwrap_or_else(|e| Saved::Failed(e.to_string()));
        results.push(r);
    }
    if !input.is_empty() {
        let (cp, ro) = (st.config_path.clone(), st.read_only_check());
        let r = tokio::task::spawn_blocking(move || {
            crate::state::save_keys(cp.as_deref(), &*ro, |doc| write_input(doc, &input))
        })
        .await
        .unwrap_or_else(|e| Saved::Failed(e.to_string()));
        results.push(r);
    }
    if let Some(r) = &st.remote {
        if !crate::remote::settings::unsaved(r, &cfg).is_empty() {
            results.push(crate::remote::settings::save(r, &cfg).await);
        }
    }
    let failed = results.into_iter().find(|r| *r != Saved::Config);
    // Read-only is expected, not a failure to warn about.
    let ok = !matches!(failed, Some(Saved::Failed(_)));
    if crate::state::first_failure(&st.save_warned, ok) {
        if let Some(Saved::Failed(why)) = &failed {
            tracing::warn!("settings could not be saved ({why}); they last until restart");
        }
    }
    match failed {
        None => {
            tracing::info!("settings saved to the config file");
            view(&st, &ctrl).await
        }
        Some(Saved::Failed(why)) => error(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("could not be saved: {why}"),
        ),
        Some(_) => error(StatusCode::CONFLICT, "not saved: read-only system"),
    }
}

/// The `[hid]` and `[hid.keep_awake]` keys of `changes`, with their values in force.
fn write_input(doc: &mut toml_edit::DocumentMut, changes: &[Change]) {
    for (key, _, now) in changes {
        let item = match now {
            Value::String(s) => toml_edit::value(s.as_str()),
            Value::Array(a) => toml_edit::value(
                a.iter()
                    .filter_map(Value::as_f64)
                    .collect::<toml_edit::Array>(),
            ),
            v => match v.as_i64() {
                Some(n) => toml_edit::value(n),
                None => continue,
            },
        };
        if let Some(k) = key.strip_prefix("hid.keep_awake.") {
            crate::config::set_sub_key(doc, "hid", "keep_awake", k, item);
        } else if let Some(k) = key.strip_prefix("hid.") {
            crate::config::set_key(doc, "hid", k, item);
        }
    }
}
