// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Ahmet OZER

use bytes::Bytes;
use std::sync::OnceLock;
use std::time::Instant;

/// Microseconds on a process-wide monotonic clock. All capture timestamps use it.
pub fn now_us() -> u64 {
    static EPOCH: OnceLock<Instant> = OnceLock::new();
    EPOCH.get_or_init(Instant::now).elapsed().as_micros() as u64
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PixelFormat {
    /// Planar Y, U, V with 4:2:0 subsampling, tightly packed.
    I420,
    /// Packed U0 Y0 V0 Y1 (what the TC358743 delivers).
    Uyvy,
    /// Packed Y0 U0 Y1 V0.
    Yuyv,
}

impl PixelFormat {
    /// Bytes needed for a tightly packed frame, or `None` if the size is invalid
    /// (4:2:0 and 4:2:2 need even dimensions).
    pub fn frame_len(self, width: u32, height: u32) -> Option<usize> {
        if width == 0 || height == 0 || !width.is_multiple_of(2) || !height.is_multiple_of(2) {
            return None;
        }
        let px = (width as usize).checked_mul(height as usize)?;
        match self {
            PixelFormat::I420 => px.checked_add(px / 2),
            PixelFormat::Uyvy | PixelFormat::Yuyv => px.checked_mul(2),
        }
    }
}

/// An uncompressed frame from a source. Data is tightly packed (no stride padding).
#[derive(Debug, Clone)]
pub struct RawFrame {
    pub format: PixelFormat,
    pub width: u32,
    pub height: u32,
    /// Capture time, see [`now_us`].
    pub captured_us: u64,
    pub data: Bytes,
}

/// The frame as tightly packed I420: as it is, or converted from packed 4:2:2 (chroma from
/// the even rows).
pub fn to_i420(f: &RawFrame) -> std::borrow::Cow<'_, [u8]> {
    if f.format == PixelFormat::I420 {
        return std::borrow::Cow::Borrowed(&f.data);
    }
    let mut out = Vec::new();
    packed_to_i420(f, &mut out);
    std::borrow::Cow::Owned(out)
}

/// Convert packed 4:2:2 to I420 (chroma from the even rows) into `out`.
pub fn packed_to_i420(f: &RawFrame, out: &mut Vec<u8>) {
    let (w, h) = (f.width as usize, f.height as usize);
    out.clear();
    out.resize(w * h * 3 / 2, 0);
    if f.data.len() < w * h * 2 {
        return;
    }
    let (y, rest) = out.split_at_mut(w * h);
    let (u, v) = rest.split_at_mut(w * h / 4);
    let (yo, uo, vo) = match f.format {
        PixelFormat::Uyvy => (1, 0, 2),
        _ => (0, 1, 3),
    };
    for row in 0..h {
        let src = &f.data[row * w * 2..(row + 1) * w * 2];
        for (x, px) in src.as_chunks::<4>().0.iter().enumerate() {
            y[row * w + x * 2] = px[yo];
            y[row * w + x * 2 + 1] = px[yo + 2];
            if row % 2 == 0 {
                u[(row / 2) * (w / 2) + x] = px[uo];
                v[(row / 2) * (w / 2) + x] = px[vo];
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Codec {
    H264,
    /// One VP8 frame (RFC 6386), as libvpx emits it.
    Vp8,
    Jpeg,
}

/// One encoded picture. For VP8 this is one frame (RFC 6386). For H.264 this is a complete Annex-B access unit
/// (start codes, SPS/PPS in front of every keyframe), directly usable by an
/// RTP packetiser or a WebSocket frame. Cloning is cheap.
#[derive(Debug, Clone)]
pub struct EncodedFrame {
    pub codec: Codec,
    pub key: bool,
    pub width: u32,
    pub height: u32,
    /// Capture time of the raw frame this was made from, see [`now_us`].
    pub captured_us: u64,
    /// Assigned by the pipeline, starts at 0, increments per published frame.
    pub sequence: u64,
    pub data: Bytes,
}

/// Signal state a source can report.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Signal {
    Ok,
    /// No signal (cable present, or the source cannot tell).
    Lost,
    /// Signal present but timings unsupported / not locked.
    Unstable,
    /// The source reports that no cable is connected (HDMI +5 V absent).
    NoCable,
    /// The capture device is missing or cannot be opened.
    NoDevice,
}

#[derive(Debug)]
pub enum SourceEvent {
    /// A new frame. A change of `width`/`height` between frames is a
    /// resolution change; the pipeline and encoders cope with it.
    Frame(RawFrame),
    /// The signal state changed.
    Signal(Signal),
    /// Nothing happened within the source's wait interval (at most ~100 ms),
    /// so the caller can check for shutdown.
    Idle,
}

/// A frame source. Runs on its own OS thread.
pub trait VideoSource: Send {
    /// Block until something happens, but for no longer than about 100 ms.
    fn next_frame(&mut self) -> anyhow::Result<SourceEvent>;

    /// Give the source a tap for its JPEG frames (MJPEG passthrough). A
    /// source that has none returns false. The source publishes each JPEG
    /// while the tap has viewers, and skips decoding while
    /// [`super::jpeg_tap::JpegTap::want_raw`] is false.
    fn attach_jpeg_tap(&mut self, _tap: std::sync::Arc<super::jpeg_tap::JpegTap>) -> bool {
        false
    }

    /// The source's capture mode control (selectable resolution and frame
    /// rate), if it has one. See [`super::capture`].
    fn capture_control(&self) -> Option<std::sync::Arc<super::capture::CaptureControl>> {
        None
    }

    /// The source's JPEG quality control, if it can have one. See [`super::quality`].
    fn quality_control(&self) -> Option<std::sync::Arc<super::quality::QualityControl>> {
        None
    }
}

/// A frame encoder. Runs on its own OS thread.
pub trait Encoder: Send {
    /// Encode one frame. `Ok(None)` means the encoder skipped it (rate control).
    /// The `sequence` of the result is overwritten by the pipeline.
    fn encode(&mut self, frame: &RawFrame) -> anyhow::Result<Option<EncodedFrame>>;
    fn set_bitrate_kbps(&mut self, kbps: u32);
    /// Keyframe interval in frames; 0 means only on request.
    fn set_gop(&mut self, frames: u32);
    /// Make the next encoded frame a keyframe.
    fn force_keyframe(&mut self);
    /// The frame rate of the source changed (a new capture mode): rate
    /// control and level should follow. Default: nothing to do.
    fn set_source_fps(&mut self, _fps: u32) {}
    /// Something about how the encoder runs that an operator should know
    /// (shown in the stats), e.g. a level fallback.
    fn note(&self) -> Option<String> {
        None
    }
    /// Which encoder this is, for the stats: "hardware (/dev/video11)", "software (libvpx VP8 v1.17.0)".
    fn describe(&self) -> Option<String> {
        None
    }
}
