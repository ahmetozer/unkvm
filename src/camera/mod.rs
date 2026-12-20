// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Ahmet OZER

//! The viewer's camera towards the target (docs/camera.md).
//!
//! The browser compresses its camera picture to JPEG itself, at exactly the size the target's
//! host asked for, and sends the frames over a WebSocket (`/api/camera/stream`) or, for a page
//! that dialled in, the tunnel's `camera` data channel. [`Camera`] takes the frames of the page
//! that holds the camera and sends them where `[functions] camera` says:
//!
//! - `local`: this host's [`uvc::Sink`], the USB gadget's UVC function (the target sees a USB
//!   webcam with an MJPEG format); the JPEG is handed over as it came, nothing is decoded;
//! - `helper`: the link's `camera` channel (4), newest frame first; the helper's sink;
//! - `off`: dropped.
//!
//! No video is decoded or encoded on either device: the browser does the only encode.

pub mod controls;
pub mod stream;
pub mod uvc;

use bytes::Bytes;
use serde::{Deserialize, Serialize};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;
use tokio::sync::watch;

pub use controls::FrameSpec;

/// `[camera]`: the USB camera the target sees (when `[functions] camera` is `local`, or on a
/// helper).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct CameraConfig {
    /// `"auto"`: the USB gadget's UVC function (`[hid.otg] camera = true`); `"null"`: an
    /// emulated host that streams the first size at the first rate (tests, trying the path
    /// without a gadget).
    pub device: String,
    /// Frame sizes the camera offers ("WxH"), the default first; at most 4.
    pub sizes: Vec<String>,
    /// Frame rates offered for every size, the default first; at most 4.
    pub fps: Vec<u32>,
    /// With the camera on a USB helper: the most the frames may take of the link, in kbit/s
    /// (0: no limit). The page is acked only as fast as this lets frames through, so a busy
    /// Wi-Fi link is never filled with pictures (keyboard and mouse share it).
    pub link_kbps: u32,
}

impl Default for CameraConfig {
    fn default() -> Self {
        Self {
            device: "auto".into(),
            sizes: vec!["640x480".into(), "1280x720".into()],
            fps: vec![15, 30, 10],
            link_kbps: DEFAULT_LINK_KBPS,
        }
    }
}

/// Default `camera.link_kbps`: a 640x480 picture of a camera at the browser's default quality
/// (25-40 KB) 15 times a second, a third of what a Pi Zero 2 W receives over 2.4 GHz Wi-Fi.
pub const DEFAULT_LINK_KBPS: u32 = 5000;

/// The page's ack waits until the link budget is committed at most this far ahead (the page
/// keeps two frames unacked, so the next one is on its way while the link sends this one).
pub const PACE_SLACK: std::time::Duration = std::time::Duration::from_millis(100);
/// A frame while the budget is committed further ahead than this is dropped (a page that does
/// not wait for its acks).
pub const PACE_MAX: std::time::Duration = std::time::Duration::from_secs(2);

/// The largest JPEG accepted for a frame size: half a byte per pixel (a browser JPEG of a
/// camera picture at quality 0.85 is about a quarter of that), at least 64 KiB.
pub fn max_bytes(w: u16, h: u16) -> u32 {
    (u32::from(w) * u32::from(h) / 2).clamp(64 * 1024, 4 << 20)
}

impl CameraConfig {
    /// `device = "null"`.
    pub fn is_null(&self) -> bool {
        self.device.trim().eq_ignore_ascii_case("null")
    }

    /// The frames the UVC function declares, in `bFrameIndex` order.
    pub fn frames(&self) -> anyhow::Result<Vec<FrameSpec>> {
        anyhow::ensure!(
            (1..=4).contains(&self.sizes.len()),
            "camera.sizes: one to four sizes"
        );
        anyhow::ensure!(
            (1..=4).contains(&self.fps.len()),
            "camera.fps: one to four rates"
        );
        let mut intervals = Vec::new();
        for &f in &self.fps {
            anyhow::ensure!((1..=60).contains(&f), "camera.fps: {f} is not 1..60");
            intervals.push(10_000_000 / f);
        }
        let mut v = Vec::new();
        for s in &self.sizes {
            let (w, h) = s
                .trim()
                .split_once(['x', 'X'])
                .and_then(|(w, h)| {
                    Some((w.trim().parse::<u16>().ok()?, h.trim().parse::<u16>().ok()?))
                })
                .ok_or_else(|| anyhow::anyhow!("camera.sizes: {s:?} is not \"WxH\""))?;
            anyhow::ensure!(
                (16..=1920).contains(&w) && (16..=1080).contains(&h),
                "camera.sizes: {s} is outside 16x16..1920x1080"
            );
            v.push(FrameSpec {
                width: w,
                height: h,
                intervals: intervals.clone(),
                max_bytes: max_bytes(w, h),
            });
        }
        Ok(v)
    }

    /// The emulated host's sink.
    pub fn null_sink(&self) -> anyhow::Result<Arc<uvc::Sink>> {
        let frames = self.frames()?;
        let host = uvc::NullHost::new(1, frames[0].intervals[0]);
        Ok(uvc::Sink::start(Box::new(host), frames, MAXPACKET))
    }
}

/// `streaming_maxpacket` of the UVC function: one 1024-byte packet per microframe (8 MB/s).
/// 3072 binds on a Zero 2 W's dwc2 but gets no FIFO when the stream starts.
pub const MAXPACKET: u32 = 1024;

// ---- the frame message ----

/// Header of a frame message (WebSocket message, tunnel channel, link channel 4), little
/// endian: version 1, kind 1, width u16, height u16, 0 u16, seq u32, 0 u32, capture time u64
/// (ms since the Unix epoch, the browser's clock); the JPEG follows.
pub const HEADER_LEN: usize = 24;
pub const VERSION: u8 = 1;
pub const KIND_FRAME: u8 = 1;

/// One JPEG from the browser; `data` is the whole message (header and JPEG), shared.
#[derive(Debug, Clone)]
pub struct Frame {
    pub seq: u32,
    pub width: u16,
    pub height: u16,
    pub capture_ms: u64,
    /// When it arrived on this host.
    pub received: Instant,
    pub data: Bytes,
}

/// Header fields without validating the JPEG.
pub fn header(b: &[u8]) -> Option<(u32, u16, u16, u64)> {
    if b.len() < HEADER_LEN || b[0] != VERSION || b[1] != KIND_FRAME {
        return None;
    }
    let w = u16::from_le_bytes([b[2], b[3]]);
    let h = u16::from_le_bytes([b[4], b[5]]);
    let seq = u32::from_le_bytes(b[8..12].try_into().ok()?);
    let t = u64::from_le_bytes(b[16..24].try_into().ok()?);
    Some((seq, w, h, t))
}

#[cfg_attr(not(test), allow(dead_code))]
pub fn encode_header(seq: u32, w: u16, h: u16, capture_ms: u64) -> [u8; HEADER_LEN] {
    let mut b = [0u8; HEADER_LEN];
    b[0] = VERSION;
    b[1] = KIND_FRAME;
    b[2..4].copy_from_slice(&w.to_le_bytes());
    b[4..6].copy_from_slice(&h.to_le_bytes());
    b[8..12].copy_from_slice(&seq.to_le_bytes());
    b[16..24].copy_from_slice(&capture_ms.to_le_bytes());
    b
}

impl Frame {
    /// A frame made here (tests, the emulated browser).
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn new(seq: u32, w: u16, h: u16, capture_ms: u64, jpeg: &[u8]) -> Self {
        let mut v = encode_header(seq, w, h, capture_ms).to_vec();
        v.extend_from_slice(jpeg);
        Self {
            seq,
            width: w,
            height: h,
            capture_ms,
            received: Instant::now(),
            data: v.into(),
        }
    }

    /// A received message: the header is well formed, the JPEG whole and of the size the
    /// header says.
    pub fn parse(data: Bytes) -> Result<Self, CameraDrop> {
        let (seq, w, h, t) = header(&data).ok_or(CameraDrop::Invalid)?;
        let j = &data[HEADER_LEN..];
        if !crate::video::jpeg::is_complete(j)
            || crate::video::jpeg::dimensions(j) != Some((u32::from(w), u32::from(h)))
        {
            return Err(CameraDrop::Invalid);
        }
        Ok(Self {
            seq,
            width: w,
            height: h,
            capture_ms: t,
            received: Instant::now(),
            data,
        })
    }

    pub fn jpeg(&self) -> &[u8] {
        &self.data[HEADER_LEN..]
    }
}

/// What the target's host does with the camera (the `state` message's fields).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct HostState {
    /// The host has the camera open (UVC alternate setting 1).
    pub streaming: bool,
    pub width: Option<u16>,
    pub height: Option<u16>,
    pub fps: Option<f32>,
}

/// Why a frame of the page was not sent to the camera.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CameraDrop {
    /// Nowhere to send it: `[functions] camera` is off, the USB helper is not connected or
    /// offers no camera.
    NoDestination,
    /// Not a frame message with a whole JPEG of the size its header says.
    Invalid,
    /// Larger than [`max_bytes`] of its size.
    TooLarge,
    /// Not the size the host streams.
    WrongSize,
    /// The host does not have the camera open.
    NotStreaming,
    /// The page does not hold the camera.
    NotHolder,
    /// Over `camera.link_kbps` (a page that does not wait for its acks).
    LinkBudget,
}

// ---- the router ----

/// Where the frames go.
pub enum Route {
    Off,
    Local(Arc<uvc::Sink>),
    Helper(Arc<crate::link::primary::LinkPrimary>),
}

#[derive(Default)]
struct Counters {
    frames: AtomicU64,
    ignored: AtomicU64,
    no_destination: AtomicU64,
    invalid: AtomicU64,
    too_large: AtomicU64,
    wrong_size: AtomicU64,
    not_streaming: AtomicU64,
    link_budget: AtomicU64,
}

/// `camera.link_kbps` towards the helper: when the budget is spent up to.
struct Pacer {
    /// Bytes per second; 0: no limit.
    bps: u64,
    free_at: Option<Instant>,
}

struct Inner {
    route: Route,
    source: crate::link::Source,
    why: String,
    sizes: Vec<[u16; 2]>,
    /// The page holding the camera: its stream id and who it is.
    holder: Mutex<Option<(u64, String)>>,
    holder_tx: watch::Sender<u64>,
    next_id: AtomicU64,
    off_host: watch::Sender<HostState>,
    c: Counters,
    pacer: Mutex<Pacer>,
}

/// The camera's router (cheap to clone).
#[derive(Clone)]
pub struct Camera {
    inner: Arc<Inner>,
}

/// `GET /api/camera` `drops`.
#[derive(Debug, Clone, Serialize, Default, PartialEq)]
pub struct CameraDrops {
    pub no_destination: u64,
    /// Replaced by a newer frame before it went over the link to the helper.
    pub link_backlog: u64,
    pub invalid: u64,
    pub too_large: u64,
    pub wrong_size: u64,
    pub not_streaming: u64,
    /// Over `camera.link_kbps`.
    pub link_budget: u64,
}

/// `GET /api/camera`.
#[derive(Debug, Clone, Serialize, Default, PartialEq)]
pub struct CameraStatus {
    pub source: String,
    pub why: String,
    pub ready: bool,
    pub reason: Option<String>,
    pub holder: Option<String>,
    /// Frames of the holder.
    pub frames: u64,
    /// Frames of pages that do not hold the camera.
    pub ignored: u64,
    pub dropped: u64,
    pub drops: CameraDrops,
    pub link_backlog_bytes: Option<usize>,
    /// The camera's figures: this host's sink, or the helper's from its last health message.
    pub host: Option<uvc::HostStatus>,
    /// Sizes this host's camera offers (empty with the helper: its own config decides).
    pub sizes: Vec<[u16; 2]>,
    /// Largest JPEG accepted at the size streamed now (or the largest size offered).
    pub max_bytes: u32,
}

impl Camera {
    pub fn new(
        route: Route,
        source: crate::link::Source,
        why: impl Into<String>,
        sizes: Vec<[u16; 2]>,
    ) -> Self {
        Self {
            inner: Arc::new(Inner {
                route,
                source,
                why: why.into(),
                sizes,
                holder: Mutex::new(None),
                holder_tx: watch::channel(0).0,
                next_id: AtomicU64::new(1),
                off_host: watch::channel(HostState::default()).0,
                c: Counters::default(),
                pacer: Mutex::new(Pacer {
                    bps: 0,
                    free_at: None,
                }),
            }),
        }
    }

    fn holder(&self) -> std::sync::MutexGuard<'_, Option<(u64, String)>> {
        self.inner.holder.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// A page starts sending its camera: it takes it from any other. Returns its stream id.
    pub fn take(&self, who: &str) -> u64 {
        let id = self.inner.next_id.fetch_add(1, Ordering::Relaxed);
        let mut h = self.holder();
        tracing::info!(
            "camera: {who} holds the camera{} (to {})",
            h.as_ref()
                .map_or(String::new(), |(_, o)| format!(", taken from {o}")),
            self.inner.source.as_str()
        );
        *h = Some((id, who.to_owned()));
        self.inner.holder_tx.send_replace(id);
        id
    }

    /// That page stops (if it still holds the camera).
    pub fn release(&self, id: u64) {
        let mut h = self.holder();
        if h.as_ref().is_some_and(|x| x.0 == id) {
            tracing::info!("camera: {} released the camera", h.as_ref().unwrap().1);
            *h = None;
            self.inner.holder_tx.send_replace(0);
        }
    }

    /// The holder's id (0: none), on every change.
    pub fn holder_changes(&self) -> watch::Receiver<u64> {
        self.inner.holder_tx.subscribe()
    }

    /// The target's host: streaming or not, size and rate.
    pub fn host(&self) -> watch::Receiver<HostState> {
        match &self.inner.route {
            Route::Off => self.inner.off_host.subscribe(),
            Route::Local(s) => s.host(),
            Route::Helper(l) => l.camera_host(),
        }
    }

    /// Whether frames have somewhere to go, or why not.
    pub fn ready(&self) -> Result<(), String> {
        match &self.inner.route {
            Route::Off => Err(self.inner.why.clone()),
            Route::Local(_) => Ok(()),
            Route::Helper(l) => l.camera_ready(),
        }
    }

    fn count(&self, d: CameraDrop) {
        let c = &self.inner.c;
        match d {
            CameraDrop::NoDestination => &c.no_destination,
            CameraDrop::Invalid => &c.invalid,
            CameraDrop::TooLarge => &c.too_large,
            CameraDrop::WrongSize => &c.wrong_size,
            CameraDrop::NotStreaming => &c.not_streaming,
            CameraDrop::NotHolder => &c.ignored,
            CameraDrop::LinkBudget => &c.link_budget,
        }
        .fetch_add(1, Ordering::Relaxed);
    }

    /// A frame message of the page with stream `id` (never waits).
    pub fn frame(&self, id: u64, data: Bytes) -> Result<(), CameraDrop> {
        let r = self.route_frame(id, data);
        if let Err(d) = r {
            self.count(d);
        }
        r
    }

    fn route_frame(&self, id: u64, data: Bytes) -> Result<(), CameraDrop> {
        if self.holder().as_ref().map(|x| x.0) != Some(id) {
            return Err(CameraDrop::NotHolder);
        }
        self.inner.c.frames.fetch_add(1, Ordering::Relaxed);
        let f = Frame::parse(data)?;
        if f.jpeg().len() > max_bytes(f.width, f.height) as usize {
            return Err(CameraDrop::TooLarge);
        }
        if self.ready().is_err() {
            return Err(CameraDrop::NoDestination);
        }
        let host = self.host().borrow().clone();
        if !host.streaming {
            return Err(CameraDrop::NotStreaming);
        }
        if (Some(f.width), Some(f.height)) != (host.width, host.height) {
            return Err(CameraDrop::WrongSize);
        }
        match &self.inner.route {
            Route::Off => Err(CameraDrop::NoDestination),
            Route::Local(s) => s.put(Arc::new(f)),
            Route::Helper(l) => {
                let now = Instant::now();
                let len = f.data.len();
                let free = self.pace_admit(now)?;
                l.send_camera(f.seq, f.data)?;
                self.pace_commit(free, len);
                Ok(())
            }
        }
    }

    /// Frames to the helper take at most `kbps` of the link (0: no limit).
    pub fn set_link_kbps(&self, kbps: u32) {
        let mut p = self.pacer();
        p.bps = u64::from(kbps) * 1000 / 8;
        p.free_at = None;
        if let Route::Helper(l) = &self.inner.route {
            l.set_camera_bps(p.bps);
        }
    }

    fn pacer(&self) -> std::sync::MutexGuard<'_, Pacer> {
        self.inner.pacer.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// When the budget is spent up to (at least now), or `LinkBudget` if that is more than
    /// [`PACE_MAX`] ahead.
    fn pace_admit(&self, now: Instant) -> Result<Instant, CameraDrop> {
        let p = self.pacer();
        let free = p.free_at.map_or(now, |t| t.max(now));
        if p.bps > 0 && free > now + PACE_MAX {
            return Err(CameraDrop::LinkBudget);
        }
        Ok(free)
    }

    fn pace_commit(&self, free: Instant, len: usize) {
        let mut p = self.pacer();
        if p.bps > 0 {
            p.free_at = Some(free + std::time::Duration::from_secs_f64(len as f64 / p.bps as f64));
        }
    }

    /// How long the page's ack waits so that its next frame fits the link budget (zero
    /// without a limit; at most 2 s).
    pub fn ack_wait(&self) -> std::time::Duration {
        let p = self.pacer();
        match p.free_at {
            Some(t) if p.bps > 0 => t
                .saturating_duration_since(Instant::now() + PACE_SLACK)
                .min(PACE_MAX),
            _ => std::time::Duration::ZERO,
        }
    }

    pub fn status(&self) -> CameraStatus {
        let (ready, reason) = match self.ready() {
            Ok(()) => (true, None),
            Err(e) => (false, Some(e)),
        };
        let c = &self.inner.c;
        let (host, link_backlog, link_backlog_bytes) = match &self.inner.route {
            Route::Off => (None, 0, None),
            Route::Local(s) => (Some(s.status()), 0, None),
            Route::Helper(l) => (
                l.helper_camera(),
                l.camera_link_dropped(),
                l.camera_backlog(),
            ),
        };
        let drops = CameraDrops {
            no_destination: c.no_destination.load(Ordering::Relaxed),
            link_backlog,
            invalid: c.invalid.load(Ordering::Relaxed),
            too_large: c.too_large.load(Ordering::Relaxed),
            wrong_size: c.wrong_size.load(Ordering::Relaxed),
            not_streaming: c.not_streaming.load(Ordering::Relaxed),
            link_budget: c.link_budget.load(Ordering::Relaxed),
        };
        let st = self.host().borrow().clone();
        let max = match (st.width, st.height) {
            (Some(w), Some(h)) => max_bytes(w, h),
            _ => self
                .inner
                .sizes
                .iter()
                .map(|s| max_bytes(s[0], s[1]))
                .max()
                .unwrap_or(max_bytes(1280, 720)),
        };
        CameraStatus {
            source: self.inner.source.as_str().into(),
            why: self.inner.why.clone(),
            ready,
            reason,
            holder: self.holder().as_ref().map(|x| x.1.clone()),
            frames: c.frames.load(Ordering::Relaxed),
            ignored: c.ignored.load(Ordering::Relaxed),
            dropped: drops.no_destination
                + drops.link_backlog
                + drops.invalid
                + drops.too_large
                + drops.wrong_size
                + drops.not_streaming
                + drops.link_budget,
            drops,
            link_backlog_bytes,
            host,
            sizes: self.inner.sizes.clone(),
            max_bytes: max,
        }
    }
}

/// `GET /api/camera` and the WebSocket `GET /api/camera/stream` (login required, as every
/// `/api` route; the upgrade also needs a same-origin `Origin`).
pub fn routes(cam: Option<Camera>) -> axum::Router {
    use axum::{routing::get, Json};
    let c2 = cam.clone();
    axum::Router::new()
        .route(
            "/api/camera",
            get(move || {
                let c = c2.clone();
                async move {
                    Json(match c {
                        Some(c) => c.status(),
                        None => CameraStatus {
                            source: "off".into(),
                            why: "no camera on this host".into(),
                            reason: Some("no camera on this host".into()),
                            ..Default::default()
                        },
                    })
                }
            }),
        )
        .route(
            "/api/camera/stream",
            get(
                move |peer: Option<axum::extract::ConnectInfo<std::net::SocketAddr>>,
                      session: crate::auth::Session,
                      ws: axum::extract::ws::WebSocketUpgrade| {
                    let c = cam.clone();
                    async move { stream::route(c, peer, session, ws) }
                },
            ),
        )
}

/// Lines for `unkvm doctor`. `root` is `/` on a device.
pub fn doctor(cfg: &crate::config::Config, root: &std::path::Path) -> Vec<String> {
    use crate::link::Source;
    let plan = cfg.functions.resolve_all(cfg);
    let r = &plan.camera;
    let mut v = vec![format!("source: {} ({})", r.source.as_str(), r.why)];
    if r.source == Source::Local {
        match cfg.camera.frames() {
            Ok(f) => v.push(format!(
                "offers MJPEG {} at {} fps",
                f.iter()
                    .map(|f| format!("{}x{}", f.width, f.height))
                    .collect::<Vec<_>>()
                    .join(", "),
                cfg.camera
                    .fps
                    .iter()
                    .map(u32::to_string)
                    .collect::<Vec<_>>()
                    .join("/")
            )),
            Err(e) => v.push(format!("REFUSED at start: {e:#}")),
        }
        if cfg.camera.is_null() {
            v.push("sends to an emulated host (camera.device = \"null\")".into());
        } else {
            v.push(format!(
                "the USB gadget gets a UVC function ({}, maxpacket {MAXPACKET}); unkvm answers \
                 its requests itself and keeps its video node open while it runs (without it \
                 the whole gadget, keyboard included, stays off the bus); if that fails at \
                 start the gadget is built again without the camera",
                crate::hid::otg::gadget::CAMERA_FUNC
            ));
            v.push(if root.join("sys/module/usb_f_uvc").exists() {
                "usb_f_uvc is loaded".into()
            } else {
                "usb_f_uvc is not loaded now (it loads when the function is made; a kernel \
                 without it leaves the gadget without a camera)"
                    .into()
            });
        }
    } else if r.source == Source::Helper {
        v.push(
            "frames go to the USB helper over the link (JPEG as the browser made it, channel \
             4); the helper's camera sends them (its own doctor shows its gadget)"
                .into(),
        );
    }
    v
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn header_layout_is_pinned() {
        let h = encode_header(0x0102_0304, 1280, 720, 0x0000_0190_0000_0001);
        assert_eq!(
            h,
            [
                1, 1, 0x00, 0x05, 0xD0, 0x02, 0, 0, 0x04, 0x03, 0x02, 0x01, 0, 0, 0, 0, 0x01, 0, 0,
                0, 0x90, 0x01, 0, 0
            ]
        );
        assert_eq!(
            header(&h),
            Some((0x0102_0304, 1280, 720, 0x0000_0190_0000_0001))
        );
        assert_eq!(header(&h[..23]), None);
        let mut bad = h;
        bad[0] = 2;
        assert_eq!(header(&bad), None);
    }

    #[test]
    fn frames_are_checked() {
        let j = uvc::placeholder_jpeg(320, 240);
        let f = Frame::new(7, 320, 240, 5, &j);
        let g = Frame::parse(f.data.clone()).unwrap();
        assert_eq!((g.seq, g.width, g.height, g.capture_ms), (7, 320, 240, 5));
        assert_eq!(g.jpeg(), &j[..]);
        // The header says another size.
        let lie = Frame::new(7, 640, 480, 5, &j);
        assert_eq!(Frame::parse(lie.data).unwrap_err(), CameraDrop::Invalid);
        // A cut JPEG.
        let cut = Frame::new(7, 320, 240, 5, &j[..j.len() - 10]);
        assert_eq!(Frame::parse(cut.data).unwrap_err(), CameraDrop::Invalid);
        assert_eq!(
            Frame::parse(Bytes::from_static(b"x")).unwrap_err(),
            CameraDrop::Invalid
        );
    }

    #[test]
    fn config_sizes_and_rates() {
        let c = CameraConfig::default();
        let f = c.frames().unwrap();
        // 640x480 first: the size a host takes by default (a third of the bytes of 720p).
        assert_eq!((f[0].width, f[0].height), (640, 480));
        assert_eq!((f[1].width, f[1].height), (1280, 720));
        assert_eq!(f[0].intervals, vec![666_666, 333_333, 1_000_000]);
        assert_eq!(f[0].max_bytes, 153_600);
        assert_eq!(f[1].max_bytes, 460_800);
        assert_eq!(c.link_kbps, DEFAULT_LINK_KBPS);
        assert_eq!(max_bytes(160, 120), 65_536);
        for bad in [
            CameraConfig {
                sizes: vec!["1280*720".into()],
                ..Default::default()
            },
            CameraConfig {
                sizes: vec!["4096x2160".into()],
                ..Default::default()
            },
            CameraConfig {
                fps: vec![0],
                ..Default::default()
            },
            CameraConfig {
                sizes: vec![],
                ..Default::default()
            },
        ] {
            assert!(bad.frames().is_err(), "{bad:?}");
        }
        let t: crate::config::Config =
            toml::from_str("[camera]\nsizes = [\"640x360\"]\nfps = [30]\n").unwrap();
        assert_eq!(t.camera.frames().unwrap()[0].intervals, vec![333_333]);
        assert_eq!(t.camera.device, "auto");
    }

    fn wait_until(within: std::time::Duration, mut f: impl FnMut() -> bool) -> bool {
        let t = Instant::now();
        while !f() {
            if t.elapsed() > within {
                return false;
            }
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        true
    }

    #[test]
    fn only_the_holder_is_sent_and_drops_are_counted() {
        let sink = CameraConfig {
            device: "null".into(),
            sizes: vec!["320x240".into()],
            fps: vec![30],
            ..Default::default()
        }
        .null_sink()
        .unwrap();
        let cam = Camera::new(
            Route::Local(sink.clone()),
            crate::link::Source::Local,
            "test",
            vec![[320, 240]],
        );
        let mut host = cam.host();
        assert!(wait_until(std::time::Duration::from_secs(2), || host
            .borrow_and_update()
            .streaming));
        let j = uvc::placeholder_jpeg(320, 240);
        let ok = || Frame::new(1, 320, 240, uvc::wall_ms(), &j).data;
        assert_eq!(cam.frame(1, ok()), Err(CameraDrop::NotHolder));
        let a = cam.take("page a");
        assert_eq!(cam.frame(a, ok()), Ok(()));
        let b = cam.take("page b");
        assert_eq!(cam.frame(a, ok()), Err(CameraDrop::NotHolder));
        assert_eq!(cam.frame(b, ok()), Ok(()));
        let other = uvc::placeholder_jpeg(640, 480);
        assert_eq!(
            cam.frame(b, Frame::new(2, 640, 480, 0, &other).data),
            Err(CameraDrop::WrongSize)
        );
        assert_eq!(
            cam.frame(b, Bytes::from_static(&[1u8; 30])),
            Err(CameraDrop::Invalid)
        );
        cam.release(a); // not the holder: no change
        let s = cam.status();
        assert_eq!(s.holder.as_deref(), Some("page b"));
        assert_eq!((s.frames, s.ignored, s.dropped), (4, 2, 2));
        assert_eq!((s.drops.wrong_size, s.drops.invalid), (1, 1));
        assert!(s.ready);
        assert_eq!(s.max_bytes, 65_536);
        assert!(s.host.unwrap().streaming);
        cam.release(b);
        assert_eq!(cam.status().holder, None);
        assert_eq!(*cam.holder_changes().borrow(), 0);
        // Off: no destination.
        let off = Camera::new(Route::Off, crate::link::Source::Off, "off here", vec![]);
        let i = off.take("p");
        assert_eq!(off.frame(i, ok()), Err(CameraDrop::NoDestination));
        assert_eq!(off.status().reason.as_deref(), Some("off here"));
        sink.stop();
    }
}
