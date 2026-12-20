// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Ahmet OZER

use super::jpeg_enc::JpegEncoder;
use super::jpeg_tap::{Availability, JpegTap};
use super::types::*;
use bytes::Bytes;
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Moving colour bars with a burned-in frame counter and millisecond clock.
pub struct TestPatternSource {
    width: u32,
    height: u32,
    interval: Duration,
    started: Instant,
    next_due: Instant,
    counter: u64,
    /// `still()`: the one picture every frame repeats.
    still: Option<Bytes>,
    /// MJPEG passthrough: frames are JPEG-encoded while it has viewers.
    tap: Option<Arc<JpegTap>>,
    jpeg: Option<JpegEncoder>,
    /// `still()`: the encoded picture.
    still_jpeg: Option<Vec<u8>>,
}

// 75% bars: white, yellow, cyan, green, magenta, red, blue, black as (Y, U, V).
const BARS: [(u8, u8, u8); 8] = [
    (180, 128, 128),
    (162, 44, 142),
    (131, 156, 44),
    (112, 72, 58),
    (84, 184, 198),
    (65, 100, 212),
    (35, 212, 114),
    (16, 128, 128),
];

impl TestPatternSource {
    pub fn new(width: u32, height: u32, fps: u32) -> anyhow::Result<Self> {
        anyhow::ensure!(
            PixelFormat::I420.frame_len(width, height).is_some(),
            "test pattern needs even, non-zero dimensions"
        );
        anyhow::ensure!(fps > 0 && fps <= 240, "fps must be 1..=240");
        let now = Instant::now();
        Ok(Self {
            width,
            height,
            interval: Duration::from_secs_f64(1.0 / f64::from(fps)),
            started: now,
            next_due: now,
            counter: 0,
            still: None,
            tap: None,
            jpeg: None,
            still_jpeg: None,
        })
    }

    /// The bars without motion and with a fixed text: every frame is
    /// byte-identical, like an idle desktop from an HDMI capture.
    pub fn still(width: u32, height: u32, fps: u32) -> anyhow::Result<Self> {
        let mut s = Self::new(width, height, fps)?;
        s.still = Some(Bytes::from(s.render(0)));
        Ok(s)
    }

    fn render(&self, elapsed_ms: u64) -> Vec<u8> {
        let (w, h) = (self.width as usize, self.height as usize);
        let mut buf = vec![0u8; w * h * 3 / 2];
        let (yp, rest) = buf.split_at_mut(w * h);
        let (up, vp) = rest.split_at_mut(w * h / 4);
        // Bars scroll 4 px per frame (wrapped), always an even offset.
        let shift = (self.counter as usize * 4) % w;
        let bar = |x: usize| BARS[(((x + shift) % w) * 8) / w];
        let mut yrow = vec![0u8; w];
        for (x, p) in yrow.iter_mut().enumerate() {
            *p = bar(x).0;
        }
        for row in yp.chunks_exact_mut(w) {
            row.copy_from_slice(&yrow);
        }
        let cw = w / 2;
        let mut urow = vec![0u8; cw];
        let mut vrow = vec![0u8; cw];
        for x in 0..cw {
            let b = bar(x * 2);
            urow[x] = b.1;
            vrow[x] = b.2;
        }
        for row in up.chunks_exact_mut(cw) {
            row.copy_from_slice(&urow);
        }
        for row in vp.chunks_exact_mut(cw) {
            row.copy_from_slice(&vrow);
        }
        let text = format!(
            "F{:07} T{:05}.{:03}",
            self.counter % 10_000_000,
            (elapsed_ms / 1000) % 100_000,
            elapsed_ms % 1000
        );
        draw_text(yp, up, vp, w, h, &text);
        buf
    }
}

impl TestPatternSource {
    fn publish_jpeg(&mut self, i420: &[u8], captured_us: u64) {
        let Some(tap) = self.tap.as_ref().filter(|t| t.has_viewers()) else {
            return;
        };
        let enc = self.jpeg.get_or_insert_with(|| JpegEncoder::new(80));
        if self.still.is_some() {
            if self.still_jpeg.is_none() {
                self.still_jpeg = enc.encode_i420(i420, self.width, self.height);
            }
            if let Some(j) = &self.still_jpeg {
                tap.publish(j, captured_us);
            }
        } else if let Some(j) = enc.encode_i420(i420, self.width, self.height) {
            tap.publish(&j, captured_us);
        }
    }
}

impl VideoSource for TestPatternSource {
    fn attach_jpeg_tap(&mut self, tap: Arc<JpegTap>) -> bool {
        tap.set_availability(Availability::Yes);
        self.tap = Some(tap);
        true
    }

    fn next_frame(&mut self) -> anyhow::Result<SourceEvent> {
        let now = Instant::now();
        if now < self.next_due {
            let wait = self.next_due - now;
            if wait > Duration::from_millis(50) {
                std::thread::sleep(Duration::from_millis(50));
                return Ok(SourceEvent::Idle);
            }
            std::thread::sleep(wait);
        }
        // Keep the schedule; if we are far behind, do not burst to catch up.
        self.next_due += self.interval;
        if self.next_due < Instant::now() {
            self.next_due = Instant::now() + self.interval;
        }
        let elapsed_ms = self.started.elapsed().as_millis() as u64;
        let data = match &self.still {
            Some(b) => b.clone(),
            None => Bytes::from(self.render(elapsed_ms)),
        };
        self.counter += 1;
        let captured_us = now_us();
        self.publish_jpeg(&data, captured_us);
        Ok(SourceEvent::Frame(RawFrame {
            format: PixelFormat::I420,
            width: self.width,
            height: self.height,
            captured_us,
            data,
        }))
    }
}

/// 5x7 glyphs, one byte per row, bit 4 is the leftmost column.
fn glyph(c: char) -> [u8; 7] {
    match c {
        '0' => [0x0E, 0x11, 0x13, 0x15, 0x19, 0x11, 0x0E],
        '1' => [0x04, 0x0C, 0x04, 0x04, 0x04, 0x04, 0x0E],
        '2' => [0x0E, 0x11, 0x01, 0x02, 0x04, 0x08, 0x1F],
        '3' => [0x1F, 0x02, 0x04, 0x02, 0x01, 0x11, 0x0E],
        '4' => [0x02, 0x06, 0x0A, 0x12, 0x1F, 0x02, 0x02],
        '5' => [0x1F, 0x10, 0x1E, 0x01, 0x01, 0x11, 0x0E],
        '6' => [0x06, 0x08, 0x10, 0x1E, 0x11, 0x11, 0x0E],
        '7' => [0x1F, 0x01, 0x02, 0x04, 0x08, 0x08, 0x08],
        '8' => [0x0E, 0x11, 0x11, 0x0E, 0x11, 0x11, 0x0E],
        '9' => [0x0E, 0x11, 0x11, 0x0F, 0x01, 0x02, 0x0C],
        'F' => [0x1F, 0x10, 0x10, 0x1E, 0x10, 0x10, 0x10],
        'T' => [0x1F, 0x04, 0x04, 0x04, 0x04, 0x04, 0x04],
        '.' => [0, 0, 0, 0, 0, 0x0C, 0x0C],
        'A' => [0x0E, 0x11, 0x11, 0x1F, 0x11, 0x11, 0x11],
        'B' => [0x1E, 0x11, 0x11, 0x1E, 0x11, 0x11, 0x1E],
        'C' => [0x0E, 0x11, 0x10, 0x10, 0x10, 0x11, 0x0E],
        'D' => [0x1C, 0x12, 0x11, 0x11, 0x11, 0x12, 0x1C],
        'E' => [0x1F, 0x10, 0x10, 0x1E, 0x10, 0x10, 0x1F],
        'G' => [0x0E, 0x11, 0x10, 0x17, 0x11, 0x11, 0x0F],
        'H' => [0x11, 0x11, 0x11, 0x1F, 0x11, 0x11, 0x11],
        'I' => [0x0E, 0x04, 0x04, 0x04, 0x04, 0x04, 0x0E],
        'K' => [0x11, 0x12, 0x14, 0x18, 0x14, 0x12, 0x11],
        'L' => [0x10, 0x10, 0x10, 0x10, 0x10, 0x10, 0x1F],
        'M' => [0x11, 0x1B, 0x15, 0x15, 0x11, 0x11, 0x11],
        'N' => [0x11, 0x11, 0x19, 0x15, 0x13, 0x11, 0x11],
        'O' => [0x0E, 0x11, 0x11, 0x11, 0x11, 0x11, 0x0E],
        'P' => [0x1E, 0x11, 0x11, 0x1E, 0x10, 0x10, 0x10],
        'R' => [0x1E, 0x11, 0x11, 0x1E, 0x14, 0x12, 0x11],
        'S' => [0x0F, 0x10, 0x10, 0x0E, 0x01, 0x01, 0x1E],
        'U' => [0x11, 0x11, 0x11, 0x11, 0x11, 0x11, 0x0E],
        'V' => [0x11, 0x11, 0x11, 0x11, 0x11, 0x0A, 0x04],
        'W' => [0x11, 0x11, 0x11, 0x15, 0x15, 0x15, 0x0A],
        'Y' => [0x11, 0x11, 0x11, 0x0A, 0x04, 0x04, 0x04],
        'x' => [0, 0, 0x11, 0x0A, 0x04, 0x0A, 0x11],
        '-' => [0, 0, 0, 0x1F, 0, 0, 0],
        ':' => [0, 0x0C, 0x0C, 0, 0x0C, 0x0C, 0],
        _ => [0; 7],
    }
}

/// A dark grey I420 frame with one centred line of light grey text, used
/// as the "no signal" picture. `None` if the size is invalid.
pub fn render_message(width: u32, height: u32, text: &str) -> Option<Vec<u8>> {
    let len = PixelFormat::I420.frame_len(width, height)?;
    let (w, h) = (width as usize, height as usize);
    let mut buf = vec![128u8; len];
    let (y, _) = buf.split_at_mut(w * h);
    y.fill(32);
    let chars = text.chars().count().max(1);
    // Glyph cell is 6x8; fill about half the width, at most 1/8 of the height.
    let scale = (w / 2 / (chars * 6)).min(h / 8 / 8).max(1);
    let tw = chars * 6 * scale;
    let th = 7 * scale;
    let (x0, y0) = (w.saturating_sub(tw) / 2, h.saturating_sub(th) / 2);
    for (i, c) in text.chars().enumerate() {
        for (gy, bits) in glyph(c).iter().enumerate() {
            for gx in 0..5 {
                if bits & (0x10 >> gx) == 0 {
                    continue;
                }
                let px = x0 + (i * 6 + gx) * scale;
                let py = y0 + gy * scale;
                if px + scale > w || py + scale > h {
                    continue;
                }
                for r in py..py + scale {
                    y[r * w + px..r * w + px + scale].fill(200);
                }
            }
        }
    }
    Some(buf)
}

/// Black box with white text at the top left; scale follows the frame height.
fn draw_text(y: &mut [u8], u: &mut [u8], v: &mut [u8], w: usize, h: usize, text: &str) {
    let scale = (h / 120).clamp(2, 8) & !1usize; // even keeps chroma alignment
    let (x0, y0, pad) = (scale * 2, scale * 2, scale * 2);
    let box_w = (text.chars().count() * 6 * scale + pad * 2).min(w.saturating_sub(x0));
    let box_h = (7 * scale + pad * 2).min(h.saturating_sub(y0));
    for row in y0..y0 + box_h {
        y[row * w + x0..row * w + x0 + box_w].fill(16);
    }
    for row in (y0 / 2)..((y0 + box_h) / 2) {
        let cw = w / 2;
        u[row * cw + x0 / 2..row * cw + (x0 + box_w) / 2].fill(128);
        v[row * cw + x0 / 2..row * cw + (x0 + box_w) / 2].fill(128);
    }
    for (i, c) in text.chars().enumerate() {
        let g = glyph(c);
        for (gy, bits) in g.iter().enumerate() {
            for gx in 0..5 {
                if bits & (0x10 >> gx) == 0 {
                    continue;
                }
                let px = x0 + pad + (i * 6 + gx) * scale;
                let py = y0 + pad + gy * scale;
                if px + scale > x0 + box_w || py + scale > y0 + box_h {
                    continue;
                }
                for r in py..py + scale {
                    y[r * w + px..r * w + px + scale].fill(235);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frames_are_i420_sized_and_paced() {
        let mut s = TestPatternSource::new(320, 240, 50).unwrap();
        let t = Instant::now();
        let mut n = 0;
        while n < 10 {
            if let SourceEvent::Frame(f) = s.next_frame().unwrap() {
                assert_eq!(f.data.len(), 320 * 240 * 3 / 2);
                n += 1;
            }
        }
        let e = t.elapsed();
        assert!(
            e >= Duration::from_millis(150) && e < Duration::from_millis(400),
            "{e:?}"
        );
    }

    #[test]
    fn consecutive_frames_differ() {
        let mut s = TestPatternSource::new(640, 360, 100).unwrap();
        let mut get = || loop {
            if let SourceEvent::Frame(f) = s.next_frame().unwrap() {
                return f.data;
            }
        };
        assert_ne!(get(), get());
    }

    #[test]
    fn message_frame_has_text() {
        let f = render_message(640, 360, "NO SIGNAL").unwrap();
        assert_eq!(f.len(), 640 * 360 * 3 / 2);
        let bright = f[..640 * 360].iter().filter(|&&p| p == 200).count();
        assert!(bright > 1000, "{bright}");
        assert!(render_message(641, 360, "X").is_none());
    }

    #[test]
    fn rejects_odd_size() {
        assert!(TestPatternSource::new(641, 360, 30).is_err());
    }
}
