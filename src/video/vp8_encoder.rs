// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Ahmet OZER

//! The software encoder: VP8 via libvpx (crates/vpx-sys): realtime, CBR, no
//! lag, error-resilient, keyframes on request (or every `gop` frames).
//! Bitrate changes are applied in place (no keyframe). Each `EncodedFrame` is one VP8 frame (RFC 6386), ready
//! for an RFC 7741 packetiser.

use super::types::*;
use bytes::Bytes;
use vpx_sys::{Params, Vp8Encoder as Raw};

/// libvpx speed: fixed speed 8 (of 16). Faster settings cost as much CPU on
/// hard content (rate control overshoots) and lose about 8 dB PSNR; see
/// docs/vp8-design.md for the measurements.
pub const DEFAULT_CPU_USED: i32 = -8;
/// Highest quantizer: the full range, so CBR meets its target on content
/// that changes completely every frame (56, libwebrtc's value, overshoots by
/// up to 2.5x there without frame dropping).
const MAX_QUANTIZER: u32 = 63;

pub struct Vp8Encoder {
    inner: Option<Raw>,
    bitrate_kbps: u32,
    gop: u32,
    fps: u32,
    /// Most threads libvpx may use (cores, at most 4).
    threads: u32,
    /// Threads of the current encoder: starts at 1, doubled while encoding
    /// takes too long (see [`Vp8Encoder::adapt_threads`]).
    cur_threads: u32,
    /// Encode time, moving average, ms; frames since the encoder was built.
    avg_ms: f64,
    built_frames: u32,
    cpu_used: i32,
    force_key: bool,
    dirty: bool,
    size: Option<(u32, u32)>,
    scratch: Vec<u8>,
}

impl Vp8Encoder {
    pub fn new(bitrate_kbps: u32, fps: u32, gop: u32) -> anyhow::Result<Self> {
        let threads = std::thread::available_parallelism()
            .map(|n| n.get() as u32)
            .unwrap_or(1)
            .min(4);
        Ok(Self {
            inner: None,
            bitrate_kbps: bitrate_kbps.max(1),
            gop,
            fps: fps.max(1),
            threads,
            cur_threads: 1,
            avg_ms: 0.0,
            built_frames: 0,
            cpu_used: DEFAULT_CPU_USED,
            force_key: false,
            dirty: true,
            size: None,
            scratch: Vec::new(),
        })
    }

    /// A fixed thread count (no adaptation).
    pub fn with_threads(mut self, n: u32) -> Self {
        self.threads = n.max(1);
        self.cur_threads = self.threads;
        self.dirty = true;
        self
    }

    pub fn with_cpu_used(mut self, c: i32) -> Self {
        self.cpu_used = c.clamp(-16, 16);
        self.dirty = true;
        self
    }

    fn rebuild(&mut self, w: u32, h: u32) -> anyhow::Result<()> {
        self.inner = None;
        self.avg_ms = 0.0;
        self.built_frames = 0;
        let p = Params {
            width: w,
            height: h,
            fps: self.fps,
            kbps: self.bitrate_kbps,
            threads: self.cur_threads,
            cpu_used: self.cpu_used,
            screen_content: 1,
            kf_max_dist: self.gop,
            // Skip frames when the rate buffer runs low (libwebrtc's value): at a
            // very low bitrate even the top quantizer would overshoot.
            drop_frame_thresh: 30,
            psnr: 0,
            max_quantizer: MAX_QUANTIZER,
        };
        self.inner = Some(Raw::new(p).map_err(|e| anyhow::anyhow!("libvpx VP8: {e}"))?);
        self.dirty = false;
        Ok(())
    }

    /// One thread costs the least CPU (libvpx's VP8 threads wait for each
    /// other by spinning) and is fast enough up to 720p on a Cortex-A76.
    /// When the encode time stays above 60 % of the frame interval, the
    /// encoder is rebuilt with twice the threads (up to `threads`); the new
    /// encoder starts with a keyframe. Never goes back down.
    fn adapt_threads(&mut self, ms: f64) {
        self.built_frames += 1;
        self.avg_ms = if self.built_frames == 1 {
            ms
        } else {
            0.9 * self.avg_ms + 0.1 * ms
        };
        let budget = 0.6 * 1000.0 / f64::from(self.fps);
        if self.built_frames >= 30 && self.avg_ms > budget && self.cur_threads < self.threads {
            let n = (self.cur_threads * 2).min(self.threads);
            tracing::info!(
                "VP8 encoder: {:.1} ms per frame (budget {budget:.1}): {} -> {n} threads",
                self.avg_ms,
                self.cur_threads
            );
            self.cur_threads = n;
            self.dirty = true;
        }
    }
}

/// Convert packed 4:2:2 to I420 (chroma from the even rows) into `out`.
fn packed_to_i420(f: &RawFrame, out: &mut Vec<u8>) {
    let (w, h) = (f.width as usize, f.height as usize);
    out.clear();
    out.resize(w * h * 3 / 2, 0);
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

impl Encoder for Vp8Encoder {
    fn describe(&self) -> Option<String> {
        Some(format!("software (libvpx VP8 {})", vpx_sys::version()))
    }

    fn note(&self) -> Option<String> {
        (self.cur_threads > 1).then(|| format!("VP8 encoder on {} threads", self.cur_threads))
    }

    fn encode(&mut self, frame: &RawFrame) -> anyhow::Result<Option<EncodedFrame>> {
        let (w, h) = (frame.width as usize, frame.height as usize);
        let want = frame
            .format
            .frame_len(frame.width, frame.height)
            .ok_or_else(|| anyhow::anyhow!("invalid frame size {w}x{h}"))?;
        anyhow::ensure!(frame.data.len() == want, "frame data has wrong length");
        if self.size != Some((frame.width, frame.height)) {
            self.size = Some((frame.width, frame.height));
            self.dirty = true;
        }
        if self.dirty {
            self.rebuild(frame.width, frame.height)?;
        }
        let yuv: &[u8] = if frame.format == PixelFormat::I420 {
            &frame.data
        } else {
            packed_to_i420(frame, &mut self.scratch);
            &self.scratch
        };
        let (y, rest) = yuv.split_at(w * h);
        let (u, v) = rest.split_at(w * h / 4);
        let pts = (frame.captured_us as i64).saturating_mul(9) / 100;
        let dur = 90_000 / self.fps;
        let key = std::mem::take(&mut self.force_key);
        let enc = self.inner.as_mut().expect("built");
        let t = std::time::Instant::now();
        let (pkts, _) = enc
            .encode(y, w, u, w / 2, v, w / 2, pts, dur, key)
            .map_err(|e| anyhow::anyhow!("libvpx VP8 encode: {e}"))?;
        self.adapt_threads(t.elapsed().as_secs_f64() * 1000.0);
        // VP8 without temporal scalability gives at most one frame packet.
        let Some(p) = pkts.into_iter().next() else {
            return Ok(None);
        };
        Ok(Some(EncodedFrame {
            codec: Codec::Vp8,
            key: p.key,
            width: frame.width,
            height: frame.height,
            captured_us: frame.captured_us,
            sequence: 0,
            data: Bytes::from(p.data),
        }))
    }

    fn set_bitrate_kbps(&mut self, kbps: u32) {
        let kbps = kbps.max(1);
        if kbps == self.bitrate_kbps {
            return;
        }
        self.bitrate_kbps = kbps;
        if let Some(e) = self.inner.as_mut() {
            if e.set_kbps(kbps).is_err() {
                self.dirty = true;
            }
        }
    }

    fn set_gop(&mut self, frames: u32) {
        if frames != self.gop {
            self.gop = frames;
            self.dirty = true;
        }
    }

    fn force_keyframe(&mut self) {
        self.force_key = true;
    }

    fn set_source_fps(&mut self, fps: u32) {
        // Timestamps drive libvpx's rate control; only the frame duration
        // hint and the keyframe size cap use the nominal rate.
        self.fps = fps.max(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::video::{SourceEvent, TestPatternSource, VideoSource};

    fn frame(w: u32, h: u32) -> RawFrame {
        let mut s = TestPatternSource::new(w, h, 240).unwrap();
        loop {
            if let SourceEvent::Frame(f) = s.next_frame().unwrap() {
                return f;
            }
        }
    }

    #[test]
    fn keyframe_first_then_deltas_then_forced_key() {
        let f = frame(640, 360);
        let mut e = Vp8Encoder::new(1000, 30, 0).unwrap();
        let a = e.encode(&f).unwrap().unwrap();
        assert!(a.key && a.codec == Codec::Vp8);
        // RFC 6386 9.1: keyframe start code 9d 01 2a after the 3-byte tag.
        assert_eq!(&a.data[3..6], &[0x9d, 0x01, 0x2a]);
        let b = e.encode(&f).unwrap().unwrap();
        assert!(!b.key && b.data[0] & 1 == 1);
        e.set_bitrate_kbps(500);
        let c = e.encode(&f).unwrap().unwrap();
        assert!(!c.key, "a rate change must not force a keyframe");
        e.force_keyframe();
        assert!(e.encode(&f).unwrap().unwrap().key);
    }

    #[test]
    fn packed_input_and_resolution_change() {
        let mut e = Vp8Encoder::new(1000, 30, 0).unwrap();
        let mut f = frame(320, 240);
        f.format = PixelFormat::Uyvy;
        f.data = Bytes::from(vec![128u8; 320 * 240 * 2]);
        assert!(e.encode(&f).unwrap().unwrap().key);
        let r = e.encode(&frame(640, 360)).unwrap().unwrap();
        assert!(r.key && r.width == 640);
    }
}

/// Encoder benchmark: `cargo test --release vp8bench -- --ignored --nocapture`.
/// Settings by environment, see `bench::Cfg::from_env`.
#[cfg(test)]
mod bench;
