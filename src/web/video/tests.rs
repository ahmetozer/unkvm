// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Ahmet OZER

//! `PUT /api/video/settings` with `capture`: validation, rollback, saving and the read-only disk,
//! against a fake source that answers capture requests like the UVC source does.

use super::*;
use crate::video::capture::{CaptureControl, CaptureMode, ModeSize, Outcome};
use crate::video::{
    Codec, EncodedFrame, Encoder, Pipeline, PipelineConfig, RawFrame, SourceEvent, VideoSource,
};
use axum::body::Body;
use axum::extract::connect_info::MockConnectInfo;
use axum::http::Request;
use std::net::SocketAddr;
use std::sync::atomic::AtomicBool;
use std::time::Duration;
use tower::ServiceExt;

const PW: &str = "correct horse battery";

fn cm(width: u32, height: u32, fps: u32) -> CaptureMode {
    CaptureMode { width, height, fps }
}

struct NullEncoder;
impl Encoder for NullEncoder {
    fn encode(&mut self, f: &RawFrame) -> anyhow::Result<Option<EncodedFrame>> {
        Ok(Some(EncodedFrame {
            codec: Codec::H264,
            key: true,
            width: f.width,
            height: f.height,
            captured_us: f.captured_us,
            sequence: 0,
            data: bytes::Bytes::from_static(&[0, 0, 0, 1, 9]),
        }))
    }
    fn set_bitrate_kbps(&mut self, _: u32) {}
    fn set_gop(&mut self, _: u32) {}
    fn force_keyframe(&mut self) {}
}

/// Answers capture requests: mode 1920x1080 fails (the "device" is busy), the rest work.
struct FakeCapture {
    ctl: Arc<CaptureControl>,
    with_tap: bool,
}

impl VideoSource for FakeCapture {
    fn next_frame(&mut self) -> anyhow::Result<SourceEvent> {
        std::thread::sleep(Duration::from_millis(10));
        if let Some((n, want)) = self.ctl.poll() {
            if want.width == 1920 {
                self.ctl.answer(
                    n,
                    Outcome::Failed {
                        error: "device or resource busy".into(),
                        restored: self.ctl.current(),
                    },
                );
            } else {
                self.ctl.set_current(Some(want));
                self.ctl.answer(n, Outcome::Applied(want));
            }
        }
        Ok(SourceEvent::Idle)
    }
    fn attach_jpeg_tap(&mut self, _: Arc<crate::video::JpegTap>) -> bool {
        self.with_tap
    }
    fn capture_control(&self) -> Option<Arc<CaptureControl>> {
        Some(self.ctl.clone())
    }
}

struct NoModes;
impl VideoSource for NoModes {
    fn next_frame(&mut self) -> anyhow::Result<SourceEvent> {
        std::thread::sleep(Duration::from_millis(10));
        Ok(SourceEvent::Idle)
    }
}

struct Rig {
    app: axum::Router,
    cookie: String,
    pipeline: Pipeline,
    ctl: Arc<CaptureControl>,
    dir: tempfile::TempDir,
    asked_ro: Arc<AtomicBool>,
    switch: Arc<crate::video::hw_jpeg::DecoderSwitch>,
    enc_switch: Arc<crate::video::EncoderSwitch>,
}

impl Rig {
    fn config(&self) -> std::path::PathBuf {
        self.dir.path().join("config.toml")
    }

    async fn stats(&self) -> Value {
        let r = self
            .app
            .clone()
            .oneshot(
                Request::get("/api/video/stats")
                    .header("host", "kvm.test")
                    .header("cookie", &self.cookie)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r.status(), 200);
        let b = http_body_util::BodyExt::collect(r.into_body())
            .await
            .unwrap()
            .to_bytes();
        serde_json::from_slice(&b).unwrap()
    }

    fn file(&self) -> String {
        std::fs::read_to_string(self.config()).unwrap()
    }

    /// The web page's Save button.
    async fn save(&self) -> (StatusCode, Value) {
        self.send("POST", "/api/settings/save", Value::Null).await
    }

    async fn call(&self, method: &str, body: Value) -> (StatusCode, Value) {
        self.send(method, "/api/video/settings", body).await
    }

    async fn send(&self, method: &str, uri: &str, body: Value) -> (StatusCode, Value) {
        let r = self
            .app
            .clone()
            .oneshot(
                Request::builder()
                    .method(method)
                    .uri(uri)
                    .header("host", "kvm.test")
                    .header("origin", "http://kvm.test")
                    .header("cookie", &self.cookie)
                    .header("content-type", "application/json")
                    .body(Body::from(if body.is_null() {
                        String::new()
                    } else {
                        body.to_string()
                    }))
                    .unwrap(),
            )
            .await
            .unwrap();
        let st = r.status();
        let b = http_body_util::BodyExt::collect(r.into_body())
            .await
            .unwrap()
            .to_bytes();
        (st, serde_json::from_slice(&b).unwrap_or(Value::Null))
    }
}

async fn rig(read_only: bool, modes: bool) -> Rig {
    // As on a device without a hardware H.264 encoder.
    rig_with(
        read_only,
        modes,
        Arc::new(crate::video::EncoderSwitch::with_unavailable(
            crate::video::EncoderKind::Auto,
            vec![(
                crate::video::EncoderKind::M2m,
                "no hardware H.264 encoder (/dev/video11: No such file)".into(),
            )],
        )),
    )
    .await
}

async fn rig_with(
    read_only: bool,
    modes: bool,
    enc_switch: Arc<crate::video::EncoderSwitch>,
) -> Rig {
    let ctl = Arc::new(CaptureControl::new(
        cm(1280, 720, 30),
        Some(Box::new(|| {
            Ok(vec![
                ModeSize {
                    width: 640,
                    height: 480,
                    fps: vec![30, 15],
                },
                ModeSize {
                    width: 1920,
                    height: 1080,
                    fps: vec![30],
                },
                ModeSize {
                    width: 1280,
                    height: 720,
                    fps: vec![60, 30],
                },
            ])
        })),
    ));
    let source: Box<dyn VideoSource> = if modes {
        Box::new(FakeCapture {
            ctl: ctl.clone(),
            with_tap: true,
        })
    } else {
        Box::new(NoModes)
    };
    let pipeline = Pipeline::new(source, Box::new(NullEncoder), PipelineConfig::default());
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("config.toml"),
        "# mine\n[video]\nwidth = 1280\n",
    )
    .unwrap();
    let asked_ro = Arc::new(AtomicBool::new(false));
    let flag = asked_ro.clone();
    let switch = Arc::new(crate::video::hw_jpeg::DecoderSwitch::default());
    let state = AppState {
        jpeg_switch: switch.clone(),
        encoder_switch: enc_switch.clone(),
        video: Some(pipeline.handle()),
        pipeline: Some(pipeline.clone()),
        config_path: Some(dir.path().join("config.toml")),
        read_only: Some(Arc::new(move |_| {
            flag.store(true, std::sync::atomic::Ordering::SeqCst);
            read_only
        })),
        ..Default::default()
    };
    let cheap = argon2::Params::new(256, 1, 1, None).unwrap();
    let cfg = crate::config::Auth {
        password_hash: crate::auth::password::hash(PW, &cheap).unwrap(),
        ..Default::default()
    };
    let ctrl = crate::control::Control::new(
        Arc::new(crate::hid::MockHid::new()),
        crate::config::Control::default(),
    );
    let app = crate::web::app_with(crate::auth::Auth::new(&cfg, None), ctrl, &state);
    let login = app
        .clone()
        .layer(MockConnectInfo(SocketAddr::from(([192, 0, 2, 7], 5555))))
        .oneshot(
            Request::post("/api/login")
                .header("host", "kvm.test")
                .header("content-type", "application/json")
                .body(Body::from(json!({ "password": PW }).to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(login.status(), 200);
    let cookie = login.headers()[axum::http::header::SET_COOKIE]
        .to_str()
        .unwrap()
        .split(';')
        .next()
        .unwrap()
        .to_owned();
    Rig {
        app,
        cookie,
        pipeline,
        ctl,
        dir,
        asked_ro,
        switch,
        enc_switch,
    }
}

fn cap(w: u32, h: u32, f: u32) -> Value {
    json!({ "capture": { "width": w, "height": h, "fps": f } })
}

#[tokio::test]
async fn get_lists_the_modes_sorted_even_with_the_pipeline_stopped() {
    let r = rig(false, true).await;
    let (st, v) = r.call("GET", Value::Null).await;
    assert_eq!(st, 200, "{v}");
    let sizes: Vec<(u64, u64)> = v["capture"]["modes"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| (m["width"].as_u64().unwrap(), m["height"].as_u64().unwrap()))
        .collect();
    assert_eq!(sizes, vec![(1920, 1080), (1280, 720), (640, 480)]);
    assert_eq!(v["capture"]["modes"][1]["fps"], json!([60, 30]));
    assert_eq!(
        v["capture"]["wanted"],
        json!({"width":1280,"height":720,"fps":30})
    );
    assert_eq!(v["capture"]["current"], Value::Null);
    assert_eq!(v["capture"]["active"], false);
    // The existing fields are as before.
    assert_eq!(v["bitrate_kbps"], 4000);
}

#[tokio::test]
async fn a_source_without_modes_has_capture_null_and_refuses_a_change() {
    let r = rig(false, false).await;
    let (_, v) = r.call("GET", Value::Null).await;
    assert_eq!(v["capture"], Value::Null);
    let (st, v) = r.call("PUT", cap(640, 480, 30)).await;
    assert_eq!(st, 400, "{v}");
}

#[tokio::test]
async fn validation() {
    let r = rig(false, true).await;
    for body in [
        cap(800, 600, 30),                      // not offered
        cap(640, 480, 60),                      // rate not offered at that size
        json!({ "capture": { "width": 640 } }), // incomplete
        json!({ "capture": 5 }),
        json!({ "capture": { "width": 640, "height": 480, "fps": 30, "x": 1 } }),
    ] {
        let (st, v) = r.call("PUT", body.clone()).await;
        assert_eq!(st, 400, "{body} -> {v}");
        assert!(v["error"].is_string());
    }
    assert_eq!(
        r.ctl.wanted(),
        cm(1280, 720, 30),
        "nothing was asked of the capture"
    );
    assert_eq!(
        std::fs::read_to_string(r.config()).unwrap(),
        "# mine\n[video]\nwidth = 1280\n"
    );
}

#[tokio::test]
async fn a_running_capture_changes_and_the_mode_is_saved() {
    let r = rig(false, true).await;
    let _viewer = r.pipeline.subscribe().unwrap(); // starts the source
    tokio::time::sleep(Duration::from_millis(100)).await;
    let (st, v) = r.call("PUT", cap(640, 480, 15)).await;
    assert_eq!(st, 200, "{v}");
    assert_eq!(
        v["capture"]["current"],
        json!({"width":640,"height":480,"fps":15})
    );
    assert_eq!(v["capture"]["active"], true);
    assert_eq!(v["capture_pending"], false);
    assert_eq!(
        r.file(),
        "# mine\n[video]\nwidth = 1280\n",
        "kept in memory until Save"
    );
    let (st, v) = r.save().await;
    assert_eq!(st, 200, "{v}");
    assert_eq!(v["unsaved"], json!([]));
    let c: crate::config::Config = toml::from_str(&r.file()).unwrap();
    assert_eq!((c.video.width, c.video.height, c.video.fps), (640, 480, 15));
    // Other settings in the same request go with it.
    let mut body = cap(640, 480, 30);
    body["bitrate_kbps"] = json!(900);
    let (st, v) = r.call("PUT", body).await;
    assert_eq!(st, 200, "{v}");
    assert_eq!(
        (
            v["bitrate_kbps"].as_u64(),
            v["capture"]["current"]["fps"].as_u64()
        ),
        (Some(900), Some(30))
    );
}

#[tokio::test]
async fn a_mode_that_fails_is_a_409_and_nothing_else_is_applied_or_saved() {
    let r = rig(false, true).await;
    let _viewer = r.pipeline.subscribe().unwrap();
    tokio::time::sleep(Duration::from_millis(100)).await;
    let (st, _) = r.call("PUT", cap(640, 480, 30)).await;
    assert_eq!(st, 200);
    let saved = std::fs::read_to_string(r.config()).unwrap();
    let mut body = cap(1920, 1080, 30);
    body["bitrate_kbps"] = json!(777);
    let (st, v) = r.call("PUT", body).await;
    assert_eq!(st, 409, "{v}");
    let e = v["error"].as_str().unwrap();
    assert!(
        e.contains("1920x1080@30") && e.contains("busy") && e.contains("went back to 640x480@30"),
        "{e}"
    );
    assert_eq!(
        v["capture"]["current"],
        json!({"width":640,"height":480,"fps":30})
    );
    let (_, g) = r.call("GET", Value::Null).await;
    assert_eq!(
        g["bitrate_kbps"], 4000,
        "the bitrate in the same request was not applied"
    );
    assert_eq!(std::fs::read_to_string(r.config()).unwrap(), saved);
}

#[tokio::test]
async fn read_only_disk_applies_in_memory_with_no_write_attempt() {
    let r = rig(true, true).await;
    let _viewer = r.pipeline.subscribe().unwrap();
    tokio::time::sleep(Duration::from_millis(100)).await;
    let (st, v) = r.call("PUT", cap(640, 480, 15)).await;
    assert_eq!(st, 200, "{v}");
    assert_eq!(v["capture"]["current"]["width"], 640);
    assert!(!r.asked_ro.load(std::sync::atomic::Ordering::SeqCst));
    let (st, v) = r.save().await;
    assert_eq!(st, 409, "{v}");
    assert!(r.asked_ro.load(std::sync::atomic::Ordering::SeqCst));
    assert_eq!(
        std::fs::read_to_string(r.config()).unwrap(),
        "# mine\n[video]\nwidth = 1280\n"
    );
    assert_eq!(
        std::fs::read_dir(r.dir.path()).unwrap().count(),
        1,
        "no temporary file"
    );
}

#[tokio::test]
async fn with_no_viewer_the_mode_is_remembered_for_the_next_start() {
    let r = rig(false, true).await;
    let (st, v) = r.call("PUT", cap(640, 480, 15)).await;
    assert_eq!(st, 200, "{v}");
    assert_eq!(v["capture_pending"], true);
    assert_eq!(
        v["capture"]["wanted"],
        json!({"width":640,"height":480,"fps":15})
    );
    assert_eq!(v["capture"]["current"], Value::Null);
    let (st, v) = r.save().await;
    assert_eq!(st, 200, "{v}");
    let c: crate::config::Config = toml::from_str(&r.file()).unwrap();
    assert_eq!((c.video.width, c.video.height, c.video.fps), (640, 480, 15));
}

#[tokio::test]
async fn jpeg_decoder_is_validated_applied_live_and_saved() {
    use crate::video::hw_jpeg::DecoderChoice;
    let r = rig(false, true).await;
    let (st, v) = r.call("GET", Value::Null).await;
    assert_eq!(
        (st.as_u16(), v["jpeg_decoder"].as_str()),
        (200, Some("auto"))
    );
    for bad in [
        json!({ "jpeg_decoder": "gpu" }),
        json!({ "jpeg_decoder": 3 }),
        json!({ "jpeg_decoder": "" }),
    ] {
        let (st, v) = r.call("PUT", bad).await;
        assert_eq!(st, 400, "{v}");
    }
    // A rejected value changes nothing.
    assert_eq!(r.switch.choice(), DecoderChoice::Auto);
    assert!(!std::fs::read_to_string(r.config())
        .unwrap()
        .contains("jpeg_decoder"));
    let (st, v) = r.call("PUT", json!({ "jpeg_decoder": "hardware" })).await;
    assert_eq!(st, 200, "{v}");
    assert_eq!(v["jpeg_decoder"], "hardware");
    assert!(!r.file().contains("jpeg_decoder"));
    let (st, s) = r.save().await;
    assert_eq!(st, 200, "{s}");
    // The running pipeline's switch moved (the capture applies it at its next frame).
    assert_eq!(r.switch.choice(), DecoderChoice::Hardware);
    assert_eq!(r.switch.get().1, 1);
    let saved = std::fs::read_to_string(r.config()).unwrap();
    assert!(saved.contains("jpeg_decoder = \"hardware\""), "{saved}");
    assert!(saved.contains("# mine"));
    // Other settings keep their values and the choice is in the next GET and in the stats.
    let (_, g) = r.call("GET", Value::Null).await;
    assert_eq!(
        (g["jpeg_decoder"].as_str(), g["bitrate_kbps"].as_u64()),
        (Some("hardware"), v["bitrate_kbps"].as_u64())
    );
    // Choosing the same value again is a request to try again: the generation moves.
    let (st, _) = r.call("PUT", json!({ "jpeg_decoder": "hardware" })).await;
    assert_eq!(st, 200);
    assert_eq!(r.switch.get().1, 2);
}

#[tokio::test]
async fn encoder_is_validated_applied_live_and_saved() {
    use crate::video::EncoderKind;
    let r = rig(false, true).await;
    let (st, v) = r.call("GET", Value::Null).await;
    assert_eq!(st, 200, "{v}");
    assert_eq!(v["encoder"], "auto");
    assert_eq!(
        v["encoder_unavailable"],
        json!({ "hardware": "no hardware H.264 encoder (/dev/video11: No such file)" })
    );
    for bad in [
        json!({ "encoder": "m2m" }),
        json!({ "encoder": "vp9" }),
        json!({ "encoder": 1 }),
        json!({ "encoder": "" }),
    ] {
        let (st, v) = r.call("PUT", bad).await;
        assert_eq!(st, 400, "{v}");
    }
    // Not available here: refused with the reason, nothing changes.
    let (st, v) = r.call("PUT", json!({ "encoder": "hardware" })).await;
    assert_eq!(st, 409, "{v}");
    assert!(
        v["error"].as_str().unwrap().contains("no hardware H.264"),
        "{v}"
    );
    assert_eq!(r.enc_switch.get(), (EncoderKind::Auto, 0));
    assert!(!std::fs::read_to_string(r.config())
        .unwrap()
        .contains("encoder"));

    let (st, v) = r.call("PUT", json!({ "encoder": "software" })).await;
    assert_eq!(st, 200, "{v}");
    assert_eq!(v["encoder"], "software");
    assert!(!r.file().contains("encoder"));
    let (st, s) = r.save().await;
    assert_eq!(st, 200, "{s}");
    // The pipeline's encoder follows the switch before its next frame.
    assert_eq!(r.enc_switch.get(), (EncoderKind::Software, 1));
    let saved = std::fs::read_to_string(r.config()).unwrap();
    assert!(saved.contains("encoder = \"software\""), "{saved}");
    assert!(saved.contains("# mine"));
    // Saved in the config's own words: what any version reads at the next start.
    let (st, _) = r.call("PUT", json!({ "encoder": "auto" })).await;
    assert_eq!(st, 200);
    let (st, s) = r.save().await;
    assert_eq!(st, 200, "{s}");
    assert!(std::fs::read_to_string(r.config())
        .unwrap()
        .contains("encoder = \"auto\""));
    // In the next GET and in the stats.
    let (_, g) = r.call("GET", Value::Null).await;
    assert_eq!(g["encoder"], "auto");
    let s = r.stats().await;
    assert_eq!(s["video"]["encoder_choice"], "auto");
    // The same value again rebuilds the encoder (a retry): the generation moves.
    let (st, _) = r.call("PUT", json!({ "encoder": "auto" })).await;
    assert_eq!(st, 200);
    assert_eq!(r.enc_switch.get(), (EncoderKind::Auto, 3));
}

#[tokio::test]
async fn hardware_encoder_choice_is_saved_as_m2m() {
    use crate::video::EncoderKind;
    // A device with a hardware encoder.
    let sw = Arc::new(crate::video::EncoderSwitch::new(EncoderKind::Software));
    let r = rig_with(false, true, sw.clone()).await;
    let (st, v) = r.call("PUT", json!({ "encoder": "hardware" })).await;
    assert_eq!(st, 200, "{v}");
    assert_eq!(v["encoder"], "hardware");
    assert_eq!(v["encoder_unavailable"], json!({}));
    assert_eq!(sw.choice(), EncoderKind::M2m);
    let (st, v) = r.save().await;
    assert_eq!(st, 200, "{v}");
    let saved = r.file();
    assert!(saved.contains("encoder = \"m2m\""), "{saved}");
}

#[tokio::test]
async fn jpeg_decoder_on_a_read_only_disk_applies_in_memory_with_no_write() {
    use crate::video::hw_jpeg::DecoderChoice;
    let r = rig(true, true).await;
    let (st, v) = r.call("PUT", json!({ "jpeg_decoder": "software" })).await;
    assert_eq!(st, 200, "{v}");
    assert_eq!(v["jpeg_decoder"], "software");
    let (st, e) = r.save().await;
    assert_eq!(st, 409, "{e}");
    assert_eq!(r.switch.choice(), DecoderChoice::Software);
    assert_eq!(
        std::fs::read_to_string(r.config()).unwrap(),
        "# mine\n[video]\nwidth = 1280\n"
    );
    assert_eq!(
        std::fs::read_dir(r.dir.path()).unwrap().count(),
        1,
        "no temporary file"
    );
}

#[tokio::test]
async fn stats_name_the_encoder_the_decoder_choice_and_the_server() {
    use axum::body::Body;
    let r = rig(true, true).await;
    let resp = r
        .app
        .clone()
        .oneshot(
            Request::get("/api/video/stats")
                .header("host", "kvm.test")
                .header("cookie", &r.cookie)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    let b = http_body_util::BodyExt::collect(resp.into_body())
        .await
        .unwrap()
        .to_bytes();
    let v: Value = serde_json::from_slice(&b).unwrap();
    assert_eq!(v["video"]["jpeg_decoder_choice"], "auto");
    assert!(v["video"]["jpeg_decoder_failed"].is_boolean());
    assert!(v["video"].get("encoder").is_some());
    // What is active now: nothing runs in the rig.
    assert_eq!(v["video"]["encoder_active"], false);
    // The decoder state is process-wide: other tests may have decoded in this process.
    assert!(v["video"]["decoder_active"].is_boolean());
    assert!(v["video"]["last_encode_age_ms"].is_null());
    assert!(v["video"]["encode_ms_avg"].is_number());
    assert_eq!(v["server"]["version"], env!("CARGO_PKG_VERSION"));
    // The test rig says the config disk is read-only.
    assert_eq!(v["server"]["config_read_only"], true);
}
