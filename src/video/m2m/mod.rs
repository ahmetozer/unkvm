// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Ahmet OZER

//! Hardware H.264 through a V4L2 memory-to-memory (stateful) encoder: the
//! Raspberry Pi's `bcm2835-codec` at `/dev/video11` on a Pi 4 or Zero 2 W,
//! and MediaTek's vendor `mtk-vcodec-enc` (checked on a MediaTek phone, kernel
//! 4.14, `/dev/video1`).
//!
//! # Negotiated, not assumed
//!
//! - Profile: Constrained Baseline, else Baseline ([`PROFILES`]); MediaTek's
//!   firmware offers Baseline, Main and High only.
//! - Optional controls are set only when `VIDIOC_QUERYCTRL` lists them, so a
//!   driver without one is not warned about (MediaTek has no
//!   `REPEAT_SEQ_HEADER` and no `MIN_QP`, but `PREPEND_SPSPPS_TO_IDR`,
//!   `GOP_SIZE` and `B_FRAMES`).
//! - Input size: a driver may pad it to its alignment (MediaTek: 1080 rows
//!   become 1088); the padding rows are skipped when copying and the encoder
//!   crops them in the SPS.
//! - Buffers: the driver's MMAP buffers, or imported DMA-BUFs when it has
//!   none (MediaTek); see [`device`].
//!
//! Settings follow ustreamer's `src/ustreamer/m2m.c` (GPL-3.0, like this
//! project): Constrained Baseline, level 4.0 up to 1080p (5.1 above),
//! `REPEAT_SEQ_HEADER = 1`, QP 16..32, a 1.5 MiB coded buffer, an input frame
//! interval of 1/60 up to 720p and 1/30 above, controls set before formats.
//!
//! # Level
//!
//! What is asked from the encoder (`V4L2_CID_MPEG_VIDEO_H264_LEVEL`) and what
//! the stream is labelled with are separate ([`level_plan`]):
//!
//! - `video.h264_level = "auto"` (default): ask for ustreamer's level, then
//!   let [`super::h264::LevelGuard`] lower `level_idc` in the SPS to the
//!   lowest level that fits ([`super::h264::choose_level`] for the real frame
//!   rate) when the stream fits it.
//! - `"lowest"`: ask the encoder for the computed level itself, computed for
//!   the frame rate the encoder is told (the input frame interval, 60 fps up
//!   to 720p), so 720p asks for 3.2.
//! - `"3.1"` etc.: ask for that level.
//! - `"encoder"`: no level control, no SPS change.
//!
//! Asking for less than ustreamer's level broke streaming on a Pi Zero 2 W
//! (f9fc39e asked for 3.1 at 720p): `VIDIOC_STREAMON` failed with `ESRCH`.
//! In `bcm2835-v4l2-codec.c` the level becomes `MMAL_PARAMETER_PROFILE` on
//! the encoder's output port and `VIDIOC_S_PARM` becomes the ports'
//! `frame_rate`; `start_streaming` returns the firmware's port-enable status
//! negated as an errno (`mmal-vchiq.c`: `ret = -rmsg->u.port_action_reply.status`),
//! and `MMAL_MSG_STATUS_EINVAL` is 3, which reads as `ESRCH`. So the firmware
//! refused the port configuration; 720p at the 1/60 interval it was given is
//! 216000 macroblocks/s, above level 3.1's 108000. So whenever a level other
//! than ustreamer's was asked for and the encoder then fails to configure or
//! start, it is torn down and configured once more with ustreamer's level,
//! and that is kept for the rest of the process ([`M2mStats::level_fallback`]).
//!
//! The driver offers levels 1.0 to 5.1 with 4.0 as its default and hands
//! the value to the firmware when the component is created; whether the
//! firmware writes it into the SPS is checked on every keyframe.
//! The order of the format calls follows the kernel's stateful encoder
//! interface (`dev-encoder.rst`): coded format on CAPTURE first, then the raw
//! format on OUTPUT, frame interval, buffers, streaming.
//!
//! # Fitting an asynchronous device to the synchronous `Encoder` trait
//!
//! [`Encoder::encode`] is one frame in, at most one frame out. A V4L2 M2M
//! encoder is a pair of queues whose output may lag its input. This encoder
//! keeps them in lock step: `encode` copies the frame into a free input
//! buffer, queues it with a unique timestamp (a counter), then blocks on the
//! capture queue until a buffer carrying that same timestamp contains a
//! picture, and returns it. The driver copies the timestamp from input to
//! output, so stale or garbage buffers (ustreamer saw a first buffer with a
//! zero timestamp) are recognised and dropped, and a separate header-only
//! buffer (SPS/PPS) is joined to the picture that follows it. The wait is
//! bounded ([`M2mConfig::timeout`], 1 s like ustreamer): the pipeline runs the
//! encoder on its own thread and keeps only the newest frame in front of it,
//! so blocking here adds no queueing, and returning the previous frame's
//! output instead would add a frame of delay for nothing.
//!
//! A timeout or I/O error while streaming is treated as transient: the device
//! is closed, `encode` returns `Ok(None)`, and the next frame reopens it (its
//! first picture is a keyframe). Three such failures in a row, or a failure to
//! configure the device at all, return an error, which stops the pipeline.
//!
//! # Changes while streaming
//!
//! Bitrate and GOP are set with `VIDIOC_S_CTRL` on the running encoder. If the
//! driver refuses (for example `EBUSY`), the encoder is closed and reopened
//! with the new value before the next frame, whose output is then a keyframe.
//! Both outcomes are logged and counted in [`M2mStats`]. A change of input
//! size or pixel format reopens the device the same way (as ustreamer does).
//! A requested keyframe is `V4L2_CID_MPEG_VIDEO_FORCE_KEY_FRAME` before the
//! next frame is queued; if that control fails the encoder is reopened.
//!
//! SPS and PPS are cached from the stream and put in front of any keyframe
//! that arrives without them, so the "SPS/PPS before every keyframe" contract
//! holds even if a driver ignores `REPEAT_SEQ_HEADER`.
//!
//! Input is copied once into the encoder's buffers, honouring the driver's
//! line stride and plane layout. The buffers are the driver's (MMAP) where
//! it offers them, else DMA-BUFs this process allocates and the driver
//! imports ([`device`], MediaTek's vendor driver). Frames reach the encoder
//! as owned bytes ([`RawFrame::data`]), never as a capture device's buffer.

#![allow(dead_code)]

pub mod device;
#[cfg(test)]
mod tests;

use super::h264::{self, LevelChoice, LevelGuard};
use super::types::*;
use super::v4l2::FourCc;
use bytes::Bytes;
use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

// ---- control IDs, from linux/v4l2-controls.h (checked in tests) ----

pub const V4L2_CID_CODEC_BASE: u32 = 0x0099_0000 | 0x900;
pub const CID_B_FRAMES: u32 = V4L2_CID_CODEC_BASE + 202;
pub const CID_GOP_SIZE: u32 = V4L2_CID_CODEC_BASE + 203;
pub const CID_BITRATE: u32 = V4L2_CID_CODEC_BASE + 207;
pub const CID_REPEAT_SEQ_HEADER: u32 = V4L2_CID_CODEC_BASE + 226;
pub const CID_FORCE_KEY_FRAME: u32 = V4L2_CID_CODEC_BASE + 229;
pub const CID_H264_MIN_QP: u32 = V4L2_CID_CODEC_BASE + 353;
pub const CID_H264_MAX_QP: u32 = V4L2_CID_CODEC_BASE + 354;
pub const CID_H264_I_PERIOD: u32 = V4L2_CID_CODEC_BASE + 358;
pub const CID_H264_LEVEL: u32 = V4L2_CID_CODEC_BASE + 359;
pub const CID_H264_PROFILE: u32 = V4L2_CID_CODEC_BASE + 363;
pub const CID_PREPEND_SPSPPS_TO_IDR: u32 = V4L2_CID_CODEC_BASE + 644;
pub const H264_PROFILE_BASELINE: i32 = 0;
pub const H264_PROFILE_CONSTRAINED_BASELINE: i32 = 1;

/// Profiles asked for, in order. The browser is offered Constrained Baseline
/// and Baseline (`profile-level-id` 42e01f / 42001f), so nothing else is
/// tried. A Baseline stream without B-frames, FMO, ASO or redundant slices
/// (what these encoders write) decodes wherever Constrained Baseline does.
/// The Pi's codec takes the first; MediaTek's `mtk-vcodec-enc` refuses
/// Constrained Baseline (its firmware lists Baseline, Main and High) and
/// takes the second.
pub const PROFILES: [(i32, &str); 2] = [
    (H264_PROFILE_CONSTRAINED_BASELINE, "Constrained Baseline"),
    (H264_PROFILE_BASELINE, "Baseline"),
];
pub const H264_LEVEL_4_0: i32 = 11;
pub const H264_LEVEL_5_1: i32 = 15;

/// Coded (CAPTURE) buffer size hint, as ustreamer: 1.5 MiB
/// (ustreamer issue 169, raspberrypi/linux PR 5232).
pub const CODED_SIZEIMAGE: u32 = (1024 + 512) << 10;

/// Consecutive transient failures after which `encode` returns an error.
const MAX_FAILURES: u32 = 3;

/// How the device laid out a raw frame on its input (OUTPUT) queue.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InputLayout {
    pub width: u32,
    pub height: u32,
    /// Bytes per line of the first (luma or packed) plane.
    pub bytesperline: u32,
    /// Bytes of one input buffer as the driver computed it.
    pub sizeimage: u32,
}

/// One dequeued capture buffer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OutBuf {
    /// The timestamp of the input buffer it was made from.
    pub token: u64,
    /// `V4L2_BUF_FLAG_ERROR`.
    pub error: bool,
}

/// The device operations the encoder needs, in the order it calls them.
/// [`device::RealM2m`] implements it with V4L2 ioctls; tests use a fake.
/// Dropping the value stops streaming, frees the buffers and closes the node.
pub trait M2mDevice: Send {
    /// `VIDIOC_S_CTRL`.
    fn set_control(&mut self, id: u32, value: i32) -> io::Result<()>;
    /// Whether the driver lists the control (`VIDIOC_QUERYCTRL`). Optional
    /// controls the driver does not have are skipped without a warning.
    /// `true` when the driver cannot tell.
    fn has_control(&mut self, _id: u32) -> bool {
        true
    }
    /// `VIDIOC_S_FMT` on the CAPTURE queue: H.264 with this size and buffer
    /// size hint. Fails if the driver will not produce H.264.
    fn set_coded_format(&mut self, width: u32, height: u32, sizeimage: u32) -> io::Result<()>;
    /// `VIDIOC_ENUM_FMT` on the OUTPUT queue: raw formats accepted.
    fn input_formats(&mut self) -> io::Result<Vec<FourCc>>;
    /// `VIDIOC_S_FMT` on the OUTPUT queue, then the coded format again (the
    /// driver may have changed it) and `VIDIOC_S_PARM` with `1/fps`.
    fn set_input_format(
        &mut self,
        fourcc: FourCc,
        width: u32,
        height: u32,
        fps: u32,
    ) -> io::Result<InputLayout>;
    /// `VIDIOC_REQBUFS` + mmap on both queues, queue every capture buffer,
    /// `VIDIOC_STREAMON` on both.
    fn start_streaming(&mut self, input_buffers: u32, capture_buffers: u32) -> io::Result<()>;
    /// Index of an input buffer userspace owns, waiting up to `timeout` for
    /// the driver to hand one back. `Ok(None)` on timeout.
    fn free_input(&mut self, timeout: Duration) -> io::Result<Option<u32>>;
    /// Let `f` fill input buffer `index`; returns what `f` returns
    /// (`bytesused`). Cache maintenance, where the memory needs it, is done
    /// around the call.
    fn write_input(
        &mut self,
        index: u32,
        f: &mut dyn FnMut(&mut [u8]) -> io::Result<usize>,
    ) -> io::Result<usize>;
    /// `VIDIOC_QBUF` on the OUTPUT queue with `token` as timestamp.
    fn queue_input(&mut self, index: u32, bytesused: u32, token: u64) -> io::Result<()>;
    /// Wait up to `timeout` for an encoded buffer; append its payload to
    /// `out` and give the buffer back to the driver. `Ok(None)` on timeout.
    fn dequeue_output(
        &mut self,
        timeout: Duration,
        out: &mut Vec<u8>,
    ) -> io::Result<Option<OutBuf>>;
}

/// Opens the device node; called again for every (re)configuration.
pub type Opener = Box<dyn FnMut(&Path) -> io::Result<Box<dyn M2mDevice>> + Send>;

#[derive(Debug, Clone)]
pub struct M2mConfig {
    pub device: PathBuf,
    pub bitrate_kbps: u32,
    pub gop: u32,
    pub input_buffers: u32,
    pub capture_buffers: u32,
    /// Longest wait for a free input buffer or for the encoded picture.
    pub timeout: Duration,
    /// The source's frame rate (`video.fps`), for the level choice.
    pub fps: u32,
    /// `video.h264_level`.
    pub level: LevelChoice,
}

/// The level request and the stream label for one configuration.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LevelPlan {
    /// `level_idc` and control value to set; `None` = leave the driver's.
    pub request: Option<(u8, i32)>,
    /// The level the SPS should say when the stream fits it.
    pub label: Option<u8>,
}

impl LevelPlan {
    /// Whether the request differs from what ustreamer (and this project
    /// before f9fc39e) asked for, so a start failure may be its fault.
    pub fn is_unusual(&self, width: u32, height: u32) -> bool {
        self.request
            .is_some_and(|r| r != ustreamer_level(width, height))
    }
}

impl M2mConfig {
    pub fn new(device: impl Into<PathBuf>, bitrate_kbps: u32, gop: u32) -> Self {
        Self {
            device: device.into(),
            bitrate_kbps,
            gop,
            input_buffers: 2,
            capture_buffers: 2,
            timeout: Duration::from_secs(1),
            fps: 30,
            level: LevelChoice::Auto,
        }
    }
}

/// What happened to settings changes and failures since creation.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct M2mStats {
    /// Device (re)configurations, including the first.
    pub configures: u32,
    /// Bitrate/GOP changes the running encoder accepted.
    pub live_changes: u32,
    /// Bitrate/GOP/keyframe requests the running encoder refused, each
    /// followed by a restart.
    pub refused_changes: u32,
    /// Timeouts and I/O errors while streaming, each followed by a restart.
    pub transient_failures: u32,
    /// Capture buffers dropped because their timestamp did not match.
    pub stale_buffers: u32,
    /// The encoder refused to start with the configured level and now runs
    /// with ustreamer's level for the rest of the process.
    pub level_fallback: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Active {
    format: PixelFormat,
    width: u32,
    height: u32,
    layout: InputLayout,
}

pub struct M2mEncoder {
    cfg: M2mConfig,
    opener: Opener,
    dev: Option<Box<dyn M2mDevice>>,
    active: Option<Active>,
    /// Set when a refused change needs the device reopened.
    restart: Option<&'static str>,
    force_key: bool,
    token: u64,
    failures: u32,
    sps_pps: Vec<u8>,
    stats: M2mStats,
    guard: LevelGuard,
    /// Capture times of the frames of the last [`RATE_WINDOW_US`].
    times: std::collections::VecDeque<u64>,
    /// What the last configuration asked for, for [`Encoder::note`].
    asked: Option<u8>,
    /// Streaming with a level other than ustreamer's that has not produced
    /// a picture yet in this process.
    unproven: bool,
    /// Such a level has produced a picture.
    level_proven: bool,
    /// The profile the driver accepted; `None` if it has no profile control.
    profile: Option<&'static str>,
}

/// Frame-rate measurement window.
const RATE_WINDOW_US: u64 = 2_000_000;

pub fn fourcc_of(f: PixelFormat) -> FourCc {
    match f {
        PixelFormat::I420 => FourCc::YUV420,
        PixelFormat::Uyvy => FourCc::UYVY,
        PixelFormat::Yuyv => FourCc::YUYV,
    }
}

/// The level (`level_idc`) to ask for, and its `V4L2_CID_MPEG_VIDEO_H264_LEVEL`
/// value, when the encoder is to be asked for the computed or a fixed level;
/// `None` leaves the driver's default (4.0). The driver offers 1.0 to 5.1,
/// so anything above is asked as 5.1.
pub fn h264_level(
    choice: LevelChoice,
    width: u32,
    height: u32,
    fps: u32,
    kbps: u32,
) -> Option<(u8, i32)> {
    let idc = choice.wanted(width, height, fps, kbps)?.min(51);
    Some((idc, h264::v4l2_level(idc)?))
}

/// ustreamer's request (and this project's until f9fc39e, which streamed on
/// a Pi Zero 2 W): 4.0 up to 1080p, 5.1 above.
pub fn ustreamer_level(width: u32, height: u32) -> (u8, i32) {
    if u64::from(width) * u64::from(height) <= 1920 * 1080 {
        (40, H264_LEVEL_4_0)
    } else {
        (51, H264_LEVEL_5_1)
    }
}

/// What to ask the encoder for and what to label the stream with.
/// `fps` is the source's frame rate (`video.fps`); the encoder is told
/// [`fps_limit`] as its frame interval, and a level asked from it is
/// computed for the higher of the two, because that is the rate the firmware
/// checks the level against. The label is computed for `fps` (the stream's
/// rate; [`LevelGuard`] checks it against the measured rate and the SPS's
/// own timing info before relabelling). After a start failure
/// (`fallback`) the request is ustreamer's whatever was configured.
pub fn level_plan(
    choice: LevelChoice,
    width: u32,
    height: u32,
    fps: u32,
    kbps: u32,
    fallback: bool,
) -> LevelPlan {
    let label = choice.wanted(width, height, fps, kbps);
    let told = fps.max(fps_limit(width, height));
    let request = match choice {
        LevelChoice::Encoder => None,
        _ if fallback => Some(ustreamer_level(width, height)),
        LevelChoice::Auto => Some(ustreamer_level(width, height)),
        LevelChoice::Lowest => h264_level(choice, width, height, told, kbps),
        LevelChoice::Fixed(_) => h264_level(choice, width, height, fps, kbps),
    };
    LevelPlan { request, label }
}

/// ustreamer's input frame-interval limit: the Pi encoder misbehaves with 0
/// and slows down above 30 fps for frames larger than 720p.
pub fn fps_limit(width: u32, height: u32) -> u32 {
    if u64::from(width) * u64::from(height) <= 1280 * 720 {
        60
    } else {
        30
    }
}

fn bitrate_bps(kbps: u32) -> i32 {
    i32::try_from(u64::from(kbps) * 1000).unwrap_or(i32::MAX)
}

fn gop_value(gop: u32) -> i32 {
    i32::try_from(gop).unwrap_or(i32::MAX)
}

impl M2mEncoder {
    /// Uses the real V4L2 device. Nothing is opened until the first frame,
    /// because the input format and size are not known before.
    pub fn new(cfg: M2mConfig) -> Self {
        Self::with_opener(
            cfg,
            Box::new(|p: &Path| {
                device::RealM2m::open(p).map(|d| Box::new(d) as Box<dyn M2mDevice>)
            }),
        )
    }

    pub fn with_opener(mut cfg: M2mConfig, opener: Opener) -> Self {
        cfg.bitrate_kbps = cfg.bitrate_kbps.max(1);
        Self {
            cfg,
            opener,
            dev: None,
            active: None,
            restart: None,
            force_key: false,
            token: 0,
            failures: 0,
            sps_pps: Vec::new(),
            stats: M2mStats::default(),
            guard: LevelGuard::new("H.264 encoder"),
            times: std::collections::VecDeque::new(),
            asked: None,
            unproven: false,
            level_proven: false,
            profile: None,
        }
    }

    pub fn stats(&self) -> M2mStats {
        self.stats
    }

    fn name(&self) -> String {
        self.cfg.device.display().to_string()
    }

    fn close(&mut self) {
        self.dev = None;
        self.active = None;
    }

    /// Open and configure for `f`. Errors here are configuration errors
    /// (device missing, format not accepted, streaming refused) and are
    /// returned to the caller, after one retry with ustreamer's level when
    /// another level was asked for.
    fn configure(&mut self, f: &RawFrame) -> anyhow::Result<()> {
        let fallback = self.stats.level_fallback;
        match self.configure_with(f, fallback) {
            Ok(()) => Ok(()),
            Err((e, true)) if !fallback => {
                let name = self.name();
                let (idc, _) = ustreamer_level(f.width, f.height);
                tracing::warn!(
                    "H.264 encoder {name}: {e:#}{} after asking for level {}; retrying with level {} \
                     (as before f9fc39e) for the rest of this process",
                    esrch_hint(&e),
                    self.asked.map(h264::Name).map_or("?".into(), |n| n.to_string()),
                    h264::Name(idc),
                );
                self.close();
                self.stats.level_fallback = true;
                self.configure_with(f, true).map_err(|(e, _)| e)?;
                tracing::info!(
                    "H.264 encoder {name}: started with level {} after the fallback",
                    h264::Name(idc)
                );
                Ok(())
            }
            Err((e, _)) => Err(e),
        }
    }

    /// One configuration attempt. On error, the flag says whether a level
    /// other than ustreamer's had been set on the device.
    fn configure_with(
        &mut self,
        f: &RawFrame,
        fallback: bool,
    ) -> Result<(), (anyhow::Error, bool)> {
        self.close();
        let name = self.name();
        let fourcc = fourcc_of(f.format);
        let plain = |e: anyhow::Error| (e, false);
        let mut dev = (self.opener)(&self.cfg.device)
            .map_err(|e| plain(anyhow::anyhow!("H.264 encoder {name}: open: {e}")))?;
        // Controls first, as ustreamer does; the kernel allows them at any time.
        let v = bitrate_bps(self.cfg.bitrate_kbps);
        dev.set_control(CID_BITRATE, v).map_err(|e| {
            plain(anyhow::anyhow!(
                "H.264 encoder {name}: set bitrate to {v}: {e}"
            ))
        })?;
        self.profile = negotiate_profile(dev.as_mut(), &name).map_err(plain)?;
        // Optional: set when the driver lists the control, warned about when
        // it lists it but refuses the value. Both GOP controls, because
        // drivers differ in which one they act on (MediaTek applies GOP_SIZE
        // while streaming and I_PERIOD only at start); both repeat-header
        // controls, for the same reason (the Pi has REPEAT_SEQ_HEADER,
        // MediaTek PREPEND_SPSPPS_TO_IDR); and no B-frames (MediaTek offers
        // up to 3), which would reorder output and break one in, one out.
        let gop = gop_value(self.cfg.gop);
        let optional = [
            (CID_H264_I_PERIOD, gop, "I-frame period"),
            (CID_GOP_SIZE, gop, "GOP size"),
            (CID_REPEAT_SEQ_HEADER, 1, "repeat-seq-header"),
            (CID_PREPEND_SPSPPS_TO_IDR, 1, "prepend SPS/PPS to IDR"),
            (CID_B_FRAMES, 0, "B-frames"),
            (CID_H264_MIN_QP, 16, "min QP"),
            (CID_H264_MAX_QP, 32, "max QP"),
        ];
        for (id, v, what) in optional {
            if !dev.has_control(id) {
                tracing::debug!("H.264 encoder {name}: no {what} control");
                continue;
            }
            if let Err(e) = dev.set_control(id, v) {
                tracing::warn!("H.264 encoder {name}: cannot set {what} to {v}: {e}");
            }
        }
        let fps = self.cfg.fps.max(1);
        let interval = fps_limit(f.width, f.height);
        let plan = level_plan(
            self.cfg.level,
            f.width,
            f.height,
            fps,
            self.cfg.bitrate_kbps,
            fallback,
        );
        self.asked = None;
        let mut unusual = false;
        match plan.request {
            Some((idc, v)) => match dev.set_control(CID_H264_LEVEL, v) {
                Ok(()) => {
                    self.asked = Some(idc);
                    unusual = plan.is_unusual(f.width, f.height);
                    tracing::info!(
                        "H.264 encoder {name}: level {} requested for {}x{}, frame interval 1/{interval}, \
                         {} kbps (video.h264_level = \"{}\"{}); stream label aimed at {}",
                        h264::Name(idc),
                        f.width,
                        f.height,
                        self.cfg.bitrate_kbps,
                        self.cfg.level,
                        if fallback { ", start fallback" } else { "" },
                        plan.label.map_or("-".into(), |l| h264::Name(l).to_string()),
                    )
                }
                Err(e) => tracing::info!(
                    "H.264 encoder {name}: level control refused ({e}); the driver's default \
                     (4.0) stays, the SPS is checked on the first keyframe"
                ),
            },
            None => tracing::info!(
                "H.264 encoder {name}: level left to the driver (video.h264_level = \"encoder\")"
            ),
        }
        self.guard
            .reset(plan.label, self.stream_fps(), self.cfg.bitrate_kbps);
        // From here on a failure may be the level's fault.
        let err = |e: anyhow::Error| (e, unusual);
        dev.set_coded_format(f.width, f.height, CODED_SIZEIMAGE)
            .map_err(|e| {
                err(anyhow::anyhow!(
                    "H.264 encoder {name}: set H.264 format: {e}"
                ))
            })?;
        let accepted = dev.input_formats().map_err(|e| {
            err(anyhow::anyhow!(
                "H.264 encoder {name}: list input formats: {e}"
            ))
        })?;
        if !accepted.contains(&fourcc) {
            let list: Vec<String> = accepted.iter().map(|c| c.to_string()).collect();
            return Err(plain(anyhow::anyhow!(
                "H.264 encoder {name} does not accept {fourcc} input (it accepts: {})",
                list.join(", ")
            )));
        }
        let layout = dev
            .set_input_format(fourcc, f.width, f.height, interval)
            .map_err(|e| {
                err(anyhow::anyhow!(
                    "H.264 encoder {name}: set input format: {e}"
                ))
            })?;
        if !size_fits(f.width, f.height, &layout) {
            return Err(plain(anyhow::anyhow!(
                "H.264 encoder {name} cannot take {}x{} {fourcc} (driver offered {}x{})",
                f.width,
                f.height,
                layout.width,
                layout.height
            )));
        }
        if (layout.width, layout.height) != (f.width, f.height) {
            tracing::info!(
                "H.264 encoder {name}: driver pads {}x{} to {}x{} (alignment); the extra rows \
                 and columns are padding",
                f.width,
                f.height,
                layout.width,
                layout.height
            );
        }
        // From here on the layout describes the picture; padding rows are
        // found from `sizeimage` ([`luma_rows`]).
        let layout = InputLayout {
            width: f.width,
            height: f.height,
            ..layout
        };
        let need = f.format.frame_len(f.width, f.height).unwrap_or(0);
        if input_need(f.format, &layout) > layout.sizeimage as usize || need == 0 {
            return Err(plain(anyhow::anyhow!(
                "H.264 encoder {name}: input buffer of {} bytes too small for {}x{} {fourcc}",
                layout.sizeimage,
                f.width,
                f.height
            )));
        }
        dev.start_streaming(self.cfg.input_buffers, self.cfg.capture_buffers)
            .map_err(|e| {
                err(anyhow::anyhow!(
                    "H.264 encoder {name}: start streaming: {e}"
                ))
            })?;
        tracing::info!(
            "H.264 encoder {name}: {}x{} {fourcc} in, {} kbps, GOP {}, stride {}, profile {}",
            f.width,
            f.height,
            self.cfg.bitrate_kbps,
            self.cfg.gop,
            layout.bytesperline,
            self.profile.unwrap_or("driver default")
        );
        self.dev = Some(dev);
        self.active = Some(Active {
            format: f.format,
            width: f.width,
            height: f.height,
            layout,
        });
        self.stats.configures += 1;
        self.unproven = unusual && !self.level_proven;
        // A fresh encoder starts with an IDR.
        self.force_key = false;
        Ok(())
    }

    /// The stream's frame rate for the level label: `video.fps`, or the
    /// measured input rate when that is clearly higher (a source faster than
    /// configured).
    fn stream_fps(&self) -> u32 {
        let fps = self.cfg.fps.max(1);
        let (Some(first), Some(last)) = (self.times.front(), self.times.back()) else {
            return fps;
        };
        let span = last.saturating_sub(*first);
        if self.times.len() < 3 || span < RATE_WINDOW_US / 2 {
            return fps;
        }
        let measured = (self.times.len() - 1) as f64 * 1e6 / span as f64;
        if measured > f64::from(fps) * 1.1 {
            measured.ceil() as u32
        } else {
            fps
        }
    }

    fn note_frame(&mut self, captured_us: u64) {
        if self.times.back().is_some_and(|&t| captured_us < t) {
            self.times.clear(); // a clock or source restart
        }
        self.times.push_back(captured_us);
        while self
            .times
            .front()
            .is_some_and(|&t| captured_us - t > RATE_WINDOW_US)
        {
            self.times.pop_front();
        }
    }

    /// A control change on the running encoder; on refusal, schedule a restart.
    fn live_change(&mut self, id: u32, value: i32, what: &'static str) {
        let Some(dev) = self.dev.as_mut() else {
            return; // applied at the next configuration
        };
        match dev.set_control(id, value) {
            Ok(()) => {
                self.stats.live_changes += 1;
                tracing::info!("H.264 encoder: {what} {value} applied while streaming");
            }
            Err(e) => {
                self.stats.refused_changes += 1;
                tracing::warn!(
                    "H.264 encoder: driver refused {what} {value} while streaming ({e}); restarting the encoder"
                );
                self.restart = Some(what);
            }
        }
    }

    /// One frame through the device. `Err` means a transient failure.
    fn run_frame(&mut self, f: &RawFrame) -> io::Result<Option<EncodedFrame>> {
        let timeout = self.cfg.timeout;
        let layout = self.active.expect("configured").layout;
        let dev = self.dev.as_mut().expect("configured");
        if std::mem::take(&mut self.force_key) {
            if let Err(e) = dev.set_control(CID_FORCE_KEY_FRAME, 1) {
                self.stats.refused_changes += 1;
                tracing::warn!("H.264 encoder: forcing a keyframe failed ({e}); restarting");
                return Err(e);
            }
        }
        let deadline = Instant::now() + timeout;
        let Some(index) = dev.free_input(timeout)? else {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "no free input buffer",
            ));
        };
        let used = dev.write_input(index, &mut |buf| fill_input(f, &layout, buf))?;
        self.token += 1;
        let token = self.token;
        dev.queue_input(index, used as u32, token)?;
        let mut data = Vec::new();
        let mut chunk = Vec::new();
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            chunk.clear();
            let Some(b) = dev.dequeue_output(left, &mut chunk)? else {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "no encoded picture within the timeout",
                ));
            };
            if b.token != token {
                self.stats.stale_buffers += 1;
                continue;
            }
            if b.error {
                return Err(io::Error::other("driver flagged the encoded buffer as bad"));
            }
            data.extend_from_slice(&chunk);
            if has_picture(&data) {
                break;
            }
            // Headers only so far (or empty): the picture follows.
        }
        Ok(Some(self.finish(f, data)))
    }

    fn finish(&mut self, f: &RawFrame, data: Vec<u8>) -> EncodedFrame {
        let nals = nal_units(&data);
        let key = nals.iter().any(|n| n.kind == NAL_IDR);
        let has_sps = nals.iter().any(|n| n.kind == NAL_SPS);
        if has_sps {
            let mut hdr = Vec::new();
            for n in nals
                .iter()
                .filter(|n| n.kind == NAL_SPS || n.kind == NAL_PPS)
            {
                hdr.extend_from_slice(&[0, 0, 0, 1]);
                hdr.extend_from_slice(&data[n.start..n.end]);
            }
            self.sps_pps = hdr;
        }
        let mut data = if key && !has_sps && !self.sps_pps.is_empty() {
            let mut v = Vec::with_capacity(self.sps_pps.len() + data.len());
            v.extend_from_slice(&self.sps_pps);
            v.extend_from_slice(&data);
            v
        } else {
            data
        };
        if key {
            let fps = self.stream_fps();
            if fps != self.guard.fps() {
                self.guard.set_fps(fps);
            }
            self.guard.apply(&mut data);
        }
        EncodedFrame {
            codec: Codec::H264,
            key,
            width: f.width,
            height: f.height,
            captured_us: f.captured_us,
            sequence: 0,
            data: Bytes::from(data),
        }
    }
}

impl Encoder for M2mEncoder {
    fn encode(&mut self, f: &RawFrame) -> anyhow::Result<Option<EncodedFrame>> {
        let want = f
            .format
            .frame_len(f.width, f.height)
            .ok_or_else(|| anyhow::anyhow!("invalid frame size {}x{}", f.width, f.height))?;
        anyhow::ensure!(f.data.len() == want, "frame data has wrong length");
        self.note_frame(f.captured_us);
        let matches = self
            .active
            .is_some_and(|a| a.format == f.format && a.width == f.width && a.height == f.height);
        if let Some(why) = self.restart.take() {
            tracing::info!("H.264 encoder: restarting to apply {why}");
            self.configure(f)?;
        } else if !matches || self.dev.is_none() {
            if let Some(a) = self.active {
                tracing::info!(
                    "H.264 encoder: input changed from {}x{} {:?} to {}x{} {:?}; reconfiguring",
                    a.width,
                    a.height,
                    a.format,
                    f.width,
                    f.height,
                    f.format
                );
            }
            self.configure(f)?;
        }
        match self.run_frame(f) {
            Ok(out) => {
                self.failures = 0;
                if out.is_some() && self.unproven {
                    self.unproven = false;
                    self.level_proven = true;
                }
                Ok(out)
            }
            Err(e) => {
                self.close();
                self.failures += 1;
                self.stats.transient_failures += 1;
                if self.failures >= MAX_FAILURES && self.unproven && !self.stats.level_fallback {
                    // Started but never produced a picture with the level
                    // asked for: treat it like a refused start.
                    tracing::warn!(
                        "H.264 encoder {}: {e} ({} failures in a row, no picture yet) after asking for \
                         level {}; retrying with ustreamer's level for the rest of this process",
                        self.name(),
                        self.failures,
                        self.asked.map(h264::Name).map_or("?".into(), |n| n.to_string()),
                    );
                    self.stats.level_fallback = true;
                    self.failures = 0;
                    return Ok(None);
                }
                if self.failures >= MAX_FAILURES {
                    anyhow::bail!(
                        "H.264 encoder {}: {e} ({} failures in a row)",
                        self.name(),
                        self.failures
                    );
                }
                tracing::warn!(
                    "H.264 encoder {}: {e}; frame skipped, reopening",
                    self.name()
                );
                Ok(None)
            }
        }
    }

    fn set_bitrate_kbps(&mut self, kbps: u32) {
        let kbps = kbps.max(1);
        if kbps != self.cfg.bitrate_kbps {
            self.cfg.bitrate_kbps = kbps;
            self.live_change(CID_BITRATE, bitrate_bps(kbps), "bitrate (bps)");
        }
    }

    fn set_gop(&mut self, frames: u32) {
        if frames != self.cfg.gop {
            self.cfg.gop = frames;
            self.live_change(CID_H264_I_PERIOD, gop_value(frames), "GOP");
            // Drivers that apply only GOP_SIZE while streaming (MediaTek).
            if self.restart.is_none()
                && self
                    .dev
                    .as_mut()
                    .is_some_and(|d| d.has_control(CID_GOP_SIZE))
            {
                self.live_change(CID_GOP_SIZE, gop_value(frames), "GOP size");
            }
        }
    }

    fn force_keyframe(&mut self) {
        self.force_key = true;
    }

    fn set_source_fps(&mut self, fps: u32) {
        // The level label and the encoder's frame interval follow at the
        // next configuration (a size change) and through `stream_fps`.
        self.cfg.fps = fps.max(1);
    }

    fn describe(&self) -> Option<String> {
        Some(format!("hardware ({})", self.cfg.device.display()))
    }

    fn note(&self) -> Option<String> {
        self.stats.level_fallback.then(|| {
            format!(
                "hardware encoder refused to start with video.h264_level = \"{}\"; running with ustreamer's level{}",
                self.cfg.level,
                self.asked
                    .map(|l| format!(" ({})", h264::Name(l)))
                    .unwrap_or_default()
            )
        })
    }
}

/// Ask for the first of [`PROFILES`] the driver accepts. `Ok(None)` when the
/// driver has no profile control (its default is used and the SPS shows it).
fn negotiate_profile(dev: &mut dyn M2mDevice, name: &str) -> anyhow::Result<Option<&'static str>> {
    if !dev.has_control(CID_H264_PROFILE) {
        tracing::info!("H.264 encoder {name}: no profile control; the driver's default is used");
        return Ok(None);
    }
    let mut refused = Vec::new();
    for (v, what) in PROFILES {
        match dev.set_control(CID_H264_PROFILE, v) {
            Ok(()) => {
                if !refused.is_empty() {
                    tracing::info!(
                        "H.264 encoder {name}: profile {what} ({} refused)",
                        refused.join(", ")
                    );
                }
                return Ok(Some(what));
            }
            Err(e) => refused.push(format!("{what}: {e}")),
        }
    }
    anyhow::bail!(
        "H.264 encoder {name} accepts neither Constrained Baseline nor Baseline profile ({})",
        refused.join("; ")
    )
}

/// The driver may round the input size up to its alignment (MediaTek pads
/// 1080 rows to 1088); accept up to 15 extra rows and columns, never fewer.
fn size_fits(width: u32, height: u32, l: &InputLayout) -> bool {
    (width..width + 16).contains(&l.width) && (height..height + 16).contains(&l.height)
}

/// For `ESRCH` from this driver: what the number really is.
fn esrch_hint(e: &anyhow::Error) -> &'static str {
    // The device layer's io::Error is formatted into the message.
    if format!("{e:#}").contains("(os error 3)") {
        " (bcm2835-codec passes the firmware's MMAL status through: errno 3 is MMAL_MSG_STATUS_EINVAL, \
         the firmware refused the port configuration)"
    } else {
        ""
    }
}

// ---- input copy ----

/// Number of luma rows the driver reserves in a single-buffer YU12 image.
/// The V4L2 spec puts Cb right after `height` rows; the Pi's codec pads the
/// height to a multiple of 16 (1080 -> 1088) and reports that only through
/// `sizeimage` (= `bytesperline * rows * 3 / 2`). Use that when it fits.
fn luma_rows(l: &InputLayout) -> usize {
    let (bpl, h) = (l.bytesperline as usize, l.height as usize);
    if bpl == 0 {
        return h;
    }
    let rows = (l.sizeimage as usize * 2 / 3) / bpl;
    if rows >= h && rows < h + 32 {
        rows & !1
    } else {
        h
    }
}

fn stride_of(format: PixelFormat, l: &InputLayout) -> usize {
    let row = match format {
        PixelFormat::I420 => l.width as usize,
        PixelFormat::Uyvy | PixelFormat::Yuyv => l.width as usize * 2,
    };
    (l.bytesperline as usize).max(row)
}

/// Bytes of input buffer that a frame in `format` occupies with `l`.
fn input_need(format: PixelFormat, l: &InputLayout) -> usize {
    let (w, h) = (l.width as usize, l.height as usize);
    let s = stride_of(format, l);
    match format {
        PixelFormat::Uyvy | PixelFormat::Yuyv => s * h.saturating_sub(1) + w * 2,
        PixelFormat::I420 => {
            let rows = luma_rows(l);
            let cs = s / 2;
            s * rows + cs * (rows / 2) + cs * (h / 2).saturating_sub(1) + w / 2
        }
    }
}

/// Copy a tightly packed frame into an input buffer laid out as `l`.
/// Returns `bytesused`.
pub fn fill_input(f: &RawFrame, l: &InputLayout, dst: &mut [u8]) -> io::Result<usize> {
    let need = input_need(f.format, l);
    if dst.len() < need {
        return Err(io::Error::other(format!(
            "input buffer has {} bytes, frame needs {need}",
            dst.len()
        )));
    }
    let (w, h) = (f.width as usize, f.height as usize);
    let s = stride_of(f.format, l);
    let copy_plane = |dst: &mut [u8], src: &[u8], row: usize, stride: usize, rows: usize| {
        if stride == row {
            dst[..row * rows].copy_from_slice(&src[..row * rows]);
        } else {
            for (d, s) in dst.chunks_mut(stride).zip(src.chunks(row)).take(rows) {
                d[..row].copy_from_slice(s);
            }
        }
    };
    match f.format {
        PixelFormat::Uyvy | PixelFormat::Yuyv => copy_plane(dst, &f.data, w * 2, s, h),
        PixelFormat::I420 => {
            let rows = luma_rows(l);
            let cs = s / 2;
            let (y, rest) = f.data.split_at(w * h);
            let (u, v) = rest.split_at(w * h / 4);
            copy_plane(dst, y, w, s, h);
            let u_off = s * rows;
            let v_off = u_off + cs * (rows / 2);
            copy_plane(&mut dst[u_off..], u, w / 2, cs, h / 2);
            copy_plane(&mut dst[v_off..], v, w / 2, cs, h / 2);
        }
    }
    Ok((l.sizeimage as usize).clamp(need, dst.len()))
}

// ---- Annex-B ----

pub const NAL_SLICE: u8 = 1;
pub const NAL_IDR: u8 = 5;
pub const NAL_SPS: u8 = 7;
pub const NAL_PPS: u8 = 8;

/// A NAL unit inside an Annex-B buffer: `start..end` is the NAL itself
/// (header byte onwards), without its start code.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Nal {
    pub kind: u8,
    pub start: usize,
    pub end: usize,
}

pub fn nal_units(data: &[u8]) -> Vec<Nal> {
    let mut starts = Vec::new(); // (start code position, payload start)
    let mut i = 0;
    while i + 3 <= data.len() {
        if data[i] == 0 && data[i + 1] == 0 && data[i + 2] == 1 {
            let sc = if i > 0 && data[i - 1] == 0 { i - 1 } else { i };
            starts.push((sc, i + 3));
            i += 3;
        } else {
            i += 1;
        }
    }
    let mut out = Vec::with_capacity(starts.len());
    for (k, &(_, p)) in starts.iter().enumerate() {
        let end = starts.get(k + 1).map_or(data.len(), |&(sc, _)| sc);
        if p < end {
            out.push(Nal {
                kind: data[p] & 0x1f,
                start: p,
                end,
            });
        }
    }
    out
}

/// True if the buffer holds a coded picture (a slice), not only headers.
pub fn has_picture(data: &[u8]) -> bool {
    nal_units(data)
        .iter()
        .any(|n| n.kind == NAL_SLICE || n.kind == NAL_IDR)
}
