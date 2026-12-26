// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Ahmet OZER

//! `GET /api/video/stats` and `GET`/`PUT /api/video/settings` (JSON).

use super::AppState;
use crate::video::hw_jpeg::DecoderChoice;
use crate::video::EncoderKind;
use axum::{
    extract::State,
    http::StatusCode,
    response::{IntoResponse, Response},
    routing::get,
    Json, Router,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::sync::{Arc, Mutex};

pub const BITRATE_KBPS: std::ops::RangeInclusive<u32> = 100..=20_000;
pub const FPS_LIMIT_MAX: u32 = 120;
pub const GOP_MAX: u32 = 1000;

/// The user's encoder settings. The bitrate is the user's cap; with `auto`
/// the WebRTC engine may run the encoder lower (bandwidth estimate), never
/// higher.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct VideoSettings {
    pub bitrate_kbps: u32,
    pub fps_limit: u32,
    pub gop: u32,
    pub auto: bool,
}

impl VideoSettings {
    pub fn from_config(v: &crate::config::Video) -> Self {
        Self {
            bitrate_kbps: v.bitrate_kbps,
            fps_limit: v.fps_limit,
            gop: v.gop,
            auto: v.auto_bitrate,
        }
    }

    pub fn limits(&self) -> crate::webrtc::Limits {
        crate::webrtc::Limits {
            cap_kbps: self.bitrate_kbps,
            fps_limit: self.fps_limit,
            auto: self.auto,
        }
    }

    /// Straight to the encoder (used before WebRTC runs, or without it).
    pub fn apply(&self, h: &crate::video::PipelineHandle) {
        h.set_bitrate(self.bitrate_kbps);
        h.set_fps_limit(self.fps_limit);
        h.set_gop(self.gop);
    }
}

/// Apply settings: the gop goes to the encoder; cap, fps limit and Auto go
/// to the WebRTC engine, which owns the encoder's rate, or straight to the
/// encoder when there is no engine.
fn apply(st: &AppState, s: &VideoSettings) {
    let Some(video) = &st.video else {
        return;
    };
    match &st.webrtc {
        Some(w) => {
            video.set_gop(s.gop);
            if !w.set_limits(s.limits()) {
                s.apply(video);
            }
        }
        None => s.apply(video),
    }
}

/// `GET`/`PUT` reply: the settings plus the presets from the config file.
#[derive(Serialize)]
struct SettingsReply<'a> {
    #[serde(flatten)]
    settings: VideoSettings,
    presets: &'a [crate::config::Preset],
    /// MJPEG passthrough: `available`, `reason`, `max_clients`.
    mjpeg: Value,
}

impl Default for VideoSettings {
    fn default() -> Self {
        Self::from_config(&crate::config::Video::default())
    }
}

/// A `PUT` body: every field optional. A preset sets `bitrate_kbps` and
/// `fps_limit`; fields given beside it win.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct SettingsPatch {
    bitrate_kbps: Option<u32>,
    fps_limit: Option<u32>,
    gop: Option<u32>,
    auto: Option<bool>,
    preset: Option<String>,
    /// Capture mode (all three given).
    capture: Option<crate::video::capture::CaptureMode>,
    /// `"auto"`, `"software"` or `"hardware"`: the MJPEG decoder, switched live.
    jpeg_decoder: Option<String>,
    /// JPEG quality of the capture device, 1 to 100; 0: its own. Written to it at once.
    jpeg_quality: Option<u32>,
    /// `"auto"`, `"hardware"` (H.264) or `"software"` (VP8): the video encoder, switched live.
    encoder: Option<String>,
}

/// How long `PUT` waits for the capture to restart in the new mode.
const CAPTURE_WAIT: std::time::Duration = std::time::Duration::from_secs(10);

pub type SharedSettings = Arc<Mutex<VideoSettings>>;

pub fn routes(state: AppState) -> Router {
    Router::new()
        .route("/api/video/stats", get(stats))
        .route("/api/video/settings", get(get_settings).put(put_settings))
        .route("/api/video/mjpeg", get(super::mjpeg::route))
        .with_state(state)
}

fn error(status: StatusCode, msg: impl std::fmt::Display) -> Response {
    (status, Json(json!({ "error": msg.to_string() }))).into_response()
}

fn current(st: &AppState) -> VideoSettings {
    *st.settings.lock().unwrap_or_else(|e| e.into_inner())
}

/// `capture` in the replies: the modes the device offers, the one in use,
/// the one asked for, whether the source is running. `null` for a source
/// without selectable modes. Reads the device when it never has: off the
/// async threads.
async fn capture_json(st: &AppState) -> Value {
    let Some(c) = st.video.as_ref().and_then(|v| v.capture()).cloned() else {
        return Value::Null;
    };
    match tokio::task::spawn_blocking(move || c.info()).await {
        Ok(i) => serde_json::to_value(i).unwrap_or(Value::Null),
        Err(_) => Value::Null,
    }
}

async fn reply_json(st: &AppState, settings: VideoSettings) -> Value {
    let mut v = serde_json::to_value(SettingsReply {
        settings,
        presets: &st.presets,
        mjpeg: super::mjpeg::availability(st),
    })
    .expect("settings serialize");
    v["capture"] = capture_json(st).await;
    v["jpeg_decoder"] = json!(st.jpeg_switch.choice().name());
    v["jpeg_quality"] = quality_json(st).await;
    v["encoder"] = json!(st.encoder_switch.choice().name());
    v["encoder_unavailable"] = encoder_unavailable(st);
    v
}

/// `jpeg_quality` in the replies: whether this capture device has the setting, the value
/// (0: its own), how it is written and the last failure.
async fn quality_json(st: &AppState) -> Value {
    let info = match st.video.as_ref().and_then(|v| v.quality()).cloned() {
        Some(q) => tokio::task::spawn_blocking(move || q.info())
            .await
            .unwrap_or_default(),
        None => Default::default(),
    };
    json!(info)
}

async fn change_quality(st: &AppState, value: u8) -> Result<(), Response> {
    use crate::video::quality::SetError;
    let unsupported = || {
        error(
            StatusCode::CONFLICT,
            "this capture device has no JPEG quality setting",
        )
    };
    let Some(q) = st.video.as_ref().and_then(|v| v.quality()).cloned() else {
        return Err(unsupported());
    };
    match tokio::task::spawn_blocking(move || q.set(value)).await {
        Ok(Ok(())) => Ok(()),
        Ok(Err(SetError::Unsupported)) => Err(unsupported()),
        Ok(Err(SetError::Failed(e))) => Err(error(StatusCode::CONFLICT, e)),
        Err(e) => Err(error(StatusCode::INTERNAL_SERVER_ERROR, e)),
    }
}

/// `{"hardware": "why"}`: the encoder choices this device cannot make.
fn encoder_unavailable(st: &AppState) -> Value {
    Value::Object(
        st.encoder_switch
            .unavailable_all()
            .iter()
            .map(|(k, why)| (k.name().to_string(), json!(why)))
            .collect(),
    )
}

async fn reply(st: &AppState, settings: VideoSettings) -> Response {
    Json(reply_json(st, settings).await).into_response()
}

async fn get_settings(State(st): State<AppState>, _: crate::auth::Session) -> Response {
    reply(&st, current(&st)).await
}

/// What `GET /api/video/settings` answers (also for the MCP tools).
pub(crate) async fn settings_value(st: &AppState) -> Value {
    reply_json(st, current(st)).await
}

async fn put_settings(
    State(st): State<AppState>,
    _: crate::auth::Session,
    body: String,
) -> Response {
    update_settings(st, body).await
}

/// `PUT /api/video/settings` after the login check; the MCP tools have their own.
pub(crate) async fn update_settings(st: AppState, body: String) -> Response {
    let patch: SettingsPatch = match serde_json::from_str(&body) {
        Ok(p) => p,
        Err(e) => return error(StatusCode::BAD_REQUEST, format!("bad JSON: {e}")),
    };
    if st.video.is_none() {
        return error(StatusCode::SERVICE_UNAVAILABLE, "no video pipeline");
    }
    let mut new = current(&st);
    if let Some(name) = &patch.preset {
        let Some(p) = st.presets.iter().find(|p| &p.name == name) else {
            return error(StatusCode::BAD_REQUEST, format!("no preset named {name:?}"));
        };
        new.bitrate_kbps = p
            .bitrate_kbps
            .clamp(*BITRATE_KBPS.start(), *BITRATE_KBPS.end());
        new.fps_limit = p.fps_limit.min(FPS_LIMIT_MAX);
    }
    if let Some(v) = patch.auto {
        new.auto = v;
    }
    if let Some(v) = patch.bitrate_kbps {
        if !BITRATE_KBPS.contains(&v) {
            return error(
                StatusCode::BAD_REQUEST,
                format!(
                    "bitrate_kbps must be {} to {}",
                    BITRATE_KBPS.start(),
                    BITRATE_KBPS.end()
                ),
            );
        }
        new.bitrate_kbps = v;
    }
    if let Some(v) = patch.fps_limit {
        if v > FPS_LIMIT_MAX {
            return error(
                StatusCode::BAD_REQUEST,
                format!("fps_limit must be 0 to {FPS_LIMIT_MAX}"),
            );
        }
        new.fps_limit = v;
    }
    if let Some(v) = patch.gop {
        if v > GOP_MAX {
            return error(
                StatusCode::BAD_REQUEST,
                format!("gop must be 0 to {GOP_MAX}"),
            );
        }
        new.gop = v;
    }
    let jpeg = match patch.jpeg_decoder.as_deref().map(DecoderChoice::parse) {
        None => None,
        Some(Ok(c)) => Some(c),
        Some(Err(_)) => {
            return error(
                StatusCode::BAD_REQUEST,
                "jpeg_decoder must be \"auto\", \"software\" or \"hardware\"",
            )
        }
    };
    let encoder = match patch.encoder.as_deref() {
        None => None,
        Some(name @ ("auto" | "hardware" | "software")) => {
            let k = EncoderKind::parse(name).expect("a known name");
            if let Some(why) = st.encoder_switch.unavailable(k) {
                return error(
                    StatusCode::CONFLICT,
                    format!("encoder {name:?} is not available here: {why}"),
                );
            }
            Some(k)
        }
        Some(_) => {
            return error(
                StatusCode::BAD_REQUEST,
                "encoder must be \"auto\", \"hardware\" or \"software\"",
            )
        }
    };
    let quality = match patch.jpeg_quality.map(u8::try_from) {
        None => None,
        Some(Ok(q)) if q <= crate::video::quality::MAX => Some(q),
        Some(_) => return error(StatusCode::BAD_REQUEST, "jpeg_quality must be 0 to 100"),
    };
    // The capture mode first: if it fails nothing else of this request is applied.
    let mut capture_pending = false;
    if let Some(m) = patch.capture {
        match change_capture(&st, m).await {
            Ok(pending) => capture_pending = pending,
            Err(r) => return r,
        }
    }
    if let Some(q) = quality {
        if let Err(r) = change_quality(&st, q).await {
            return r;
        }
    }
    *st.settings.lock().unwrap_or_else(|e| e.into_inner()) = new;
    apply(&st, &new);
    if let Some(c) = jpeg {
        // Used by the capture from its next frame; an earlier hardware failure is forgotten.
        st.jpeg_switch.set(c);
        tracing::info!("video: MJPEG decoder choice set to \"{}\"", c.name());
    }
    if let Some(k) = encoder {
        // Built by the pipeline before its next frame, which is a keyframe; WebRTC sessions
        // switch to the new codec's payload type at that keyframe.
        st.encoder_switch.set(k);
        tracing::info!("video: encoder choice set to \"{}\"", k.name());
    }
    tracing::info!(
        "video settings: cap {} kbps, fps limit {}, gop {}, auto {}",
        new.bitrate_kbps,
        new.fps_limit,
        new.gop,
        new.auto
    );
    let mut r = reply_json(&st, new).await;
    if patch.capture.is_some() {
        // Not yet applied: no viewer, the device is opened with it at the next start.
        r["capture_pending"] = json!(capture_pending);
    }
    Json(r).into_response()
}

/// Switch the capture to `m` and wait for the answer. `Ok(true)`: nobody is
/// capturing, the mode is used at the next start. `Err`: the reply to send.
async fn change_capture(
    st: &AppState,
    m: crate::video::capture::CaptureMode,
) -> Result<bool, Response> {
    use crate::video::capture::{offered, Outcome};
    let Some(c) = st.video.as_ref().and_then(|v| v.capture()).cloned() else {
        return Err(error(
            StatusCode::BAD_REQUEST,
            "this video source has no selectable capture modes",
        ));
    };
    let c2 = c.clone();
    let info = tokio::task::spawn_blocking(move || c2.info())
        .await
        .map_err(|e| error(StatusCode::INTERNAL_SERVER_ERROR, e))?;
    if info.modes.is_empty() {
        return Err(error(
            StatusCode::CONFLICT,
            info.error
                .unwrap_or_else(|| "the capture device offers no MJPEG modes".into()),
        ));
    }
    if !offered(&info.modes, m) {
        return Err(error(
            StatusCode::BAD_REQUEST,
            format!("the device does not offer MJPEG {m} (see capture.modes)"),
        ));
    }
    let (n, active) = c.request(m);
    let c2 = c.clone();
    let outcome = tokio::task::spawn_blocking(move || c2.wait(n, CAPTURE_WAIT))
        .await
        .ok()
        .flatten();
    let video = st.video.as_ref().expect("checked above");
    match outcome {
        Some(Outcome::Applied(now)) => {
            tracing::info!("video: capture mode {now} applied");
            video.set_source_fps(now.fps);
            // A clean start at the new size for H.264 viewers.
            video.request_keyframe();
            Ok(false)
        }
        Some(Outcome::Failed { error: e, restored }) => {
            let back = restored.map_or_else(
                || "the capture is being reopened".to_string(),
                |r| format!("went back to {r}"),
            );
            let mut body = json!({ "error": format!("capture mode {m} failed: {e}; {back}") });
            body["capture"] = capture_json(st).await;
            Err((StatusCode::CONFLICT, Json(body)).into_response())
        }
        Some(Outcome::Deferred) => {
            video.set_source_fps(m.fps);
            Ok(true)
        }
        None if !active => {
            video.set_source_fps(m.fps);
            Ok(true)
        }
        None => Err(error(
            StatusCode::GATEWAY_TIMEOUT,
            format!(
                "the capture did not answer within {} s",
                CAPTURE_WAIT.as_secs()
            ),
        )),
    }
}

async fn stats(State(st): State<AppState>, _: crate::auth::Session) -> Json<Value> {
    let video = st.video.as_ref().map(|h| {
        let s = h.stats();
        let key = h.latest_keyframe();
        let jd = crate::video::hw_jpeg::status();
        json!({
            "jpeg_decoder": jd.decoder,
            "jpeg_decoder_note": jd.note,
            "jpeg_decoder_choice": st.jpeg_switch.choice().name(),
            "jpeg_decoder_failed": jd.hw_failed,
            "encoder": s.encoder,
            "encoder_choice": st.encoder_switch.choice().name(),
            "jpeg_decode_ms": jd.decode_ms,
            "decoder_active": jd.decoder_active,
            "last_decode_age_ms": jd.last_decode_age_ms,
            "running": s.running,
            "signal": s.signal.map(crate::control::VideoSignal::from),
            "fps_in": s.fps_in,
            "fps_out": s.fps_out,
            "bitrate_kbps": s.bitrate_kbps,
            "frames_in": s.frames_in,
            "frames_out": s.frames_out,
            "dropped": s.dropped,
            "limited": s.limited,
            "same_skipped": s.same_skipped,
            "encode_ms_last": s.encode_ms_last,
            "encode_ms_avg": s.encode_ms_avg,
            "encoder_active": s.encoder_active,
            "last_encode_age_ms": s.last_encode_age_ms,
            "capture_to_encoded_ms_median": s.capture_to_encoded_ms_median,
            "capture_to_encoded_ms_max": s.capture_to_encoded_ms_max,
            "last_error": s.last_error,
            "encoder_error": s.encoder_error,
            "encoder_failures": s.encoder_failures,
            "encoder_retry_in_ms": s.encoder_retry_in_ms,
            "encoder_note": s.encoder_note,
            "h264_viewers": s.h264_viewers,
            "mjpeg_viewers": s.mjpeg_viewers,
            "picture_unchanged_ms": super::picture_unchanged_ms(h, &s),
            "width": key.as_ref().map(|k| k.width),
            "height": key.as_ref().map(|k| k.height),
            // "h264" (hardware encoder) or "vp8" (software encoder), from the latest keyframe.
            "codec": key.as_ref().map(|k| match k.codec {
                crate::video::Codec::H264 => "h264",
                crate::video::Codec::Vp8 => "vp8",
                crate::video::Codec::Jpeg => "jpeg",
            }),
            "level_idc": key
                .as_ref()
                .filter(|k| k.codec == crate::video::Codec::H264)
                .and_then(|k| crate::webrtc::h264_level_idc(&k.data)),
        })
    });
    let webrtc = match &st.webrtc {
        Some(w) => w.snapshot().await.map(|s| json!(s)),
        None => None,
    };
    let mut mjpeg = super::mjpeg::availability(&st);
    if let Some(o) = mjpeg.as_object_mut() {
        o.insert("clients".into(), json!(st.mjpeg.clients()));
        if let Some(tap) = st.video.as_ref().and_then(|v| v.jpeg_tap()) {
            let t = tap.stats();
            o.insert(
                "source".into(),
                json!({ "published": t.published, "repeats": t.repeats, "rejected": t.rejected }),
            );
        }
    }
    let capture = capture_json(&st).await;
    // Per-session audio packets and kbit/s are in `webrtc.sessions[]`.
    let audio = st.audio.as_ref().map(|a| json!(a.status()));
    Json(json!({
        "settings": current(&st),
        "capture": capture,
        "video": video,
        "audio": audio,
        "webrtc": webrtc,
        "mjpeg": mjpeg,
        "server": {
            "version": env!("CARGO_PKG_VERSION"),
            "commit": option_env!("UNKVM_COMMIT"),
            "config_read_only": st.config_path.as_ref().map(|p| (st.read_only_check())(p)),
        },
    }))
}

#[cfg(test)]
mod tests;
