// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Ahmet OZER

//! A small baseline JPEG encoder for I420 pictures (4:2:0, standard tables).
//!
//! Only for pictures unkvm makes itself: the test pattern and the "no
//! signal" placeholders, so the MJPEG passthrough (`/api/video/mjpeg`) has
//! something to show without a dongle. Not tuned for speed (a plain
//! separable float DCT): about 20-40 ms for 720p in a release build on a
//! desktop CPU, much more on a Pi. Real dongle frames are never re-encoded.

use super::jpeg::STD_DHT;

/// ITU T.81 Annex K tables, natural (row-major) order.
const LUMA_Q: [u8; 64] = [
    16, 11, 10, 16, 24, 40, 51, 61, 12, 12, 14, 19, 26, 58, 60, 55, 14, 13, 16, 24, 40, 57, 69, 56,
    14, 17, 22, 29, 51, 87, 80, 62, 18, 22, 37, 56, 68, 109, 103, 77, 24, 35, 55, 64, 81, 104, 113,
    92, 49, 64, 78, 87, 103, 121, 120, 101, 72, 92, 95, 98, 112, 100, 103, 99,
];
const CHROMA_Q: [u8; 64] = [
    17, 18, 24, 47, 99, 99, 99, 99, 18, 21, 26, 66, 99, 99, 99, 99, 24, 26, 56, 99, 99, 99, 99, 99,
    47, 66, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99,
    99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99,
];

/// Zigzag position -> natural index.
const ZIGZAG: [usize; 64] = [
    0, 1, 8, 16, 9, 2, 3, 10, 17, 24, 32, 25, 18, 11, 4, 5, 12, 19, 26, 33, 40, 48, 41, 34, 27, 20,
    13, 6, 7, 14, 21, 28, 35, 42, 49, 56, 57, 50, 43, 36, 29, 22, 15, 23, 30, 37, 44, 51, 58, 59,
    52, 45, 38, 31, 39, 46, 53, 60, 61, 54, 47, 55, 62, 63,
];

/// Code and length per symbol.
#[derive(Clone)]
struct Huff {
    code: [u16; 256],
    len: [u8; 256],
}

impl Huff {
    /// From one DHT table body: 16 counts, then the symbols (T.81 Annex C).
    fn from_spec(bits: &[u8], vals: &[u8]) -> Self {
        let mut h = Huff {
            code: [0; 256],
            len: [0; 256],
        };
        let (mut code, mut k) = (0u16, 0usize);
        for (i, &n) in bits.iter().enumerate() {
            for _ in 0..n {
                let s = vals[k] as usize;
                h.code[s] = code;
                h.len[s] = (i + 1) as u8;
                code += 1;
                k += 1;
            }
            code <<= 1;
        }
        h
    }
}

/// The four standard tables, read from the DHT segments: DC0, AC0, DC1, AC1.
fn std_tables() -> [Huff; 4] {
    let mut out: Vec<(u8, Huff)> = Vec::with_capacity(4);
    let mut i = 0;
    while i + 4 <= STD_DHT.len() {
        let len = usize::from(u16::from_be_bytes([STD_DHT[i + 2], STD_DHT[i + 3]]));
        let mut p = i + 4;
        let end = i + 2 + len;
        while p < end {
            let class_id = STD_DHT[p];
            let bits = &STD_DHT[p + 1..p + 17];
            let n: usize = bits.iter().map(|&b| usize::from(b)).sum();
            let vals = &STD_DHT[p + 17..p + 17 + n];
            out.push((class_id, Huff::from_spec(bits, vals)));
            p += 17 + n;
        }
        i = end;
    }
    let get = |id: u8| {
        out.iter()
            .find(|(c, _)| *c == id)
            .map(|(_, h)| h.clone())
            .expect("standard DHT has all four tables")
    };
    [get(0x00), get(0x10), get(0x01), get(0x11)]
}

fn scaled(q: &[u8; 64], quality: u8) -> [u8; 64] {
    let quality = u32::from(quality.clamp(1, 100));
    let s = if quality < 50 {
        5000 / quality
    } else {
        200 - quality * 2
    };
    let mut out = [0u8; 64];
    for (o, &v) in out.iter_mut().zip(q) {
        *o = ((u32::from(v) * s + 50) / 100).clamp(1, 255) as u8;
    }
    out
}

struct BitWriter {
    out: Vec<u8>,
    acc: u32,
    n: u32,
}

impl BitWriter {
    fn put(&mut self, code: u16, len: u8) {
        if len == 0 {
            return;
        }
        self.acc = (self.acc << len) | u32::from(code);
        self.n += u32::from(len);
        while self.n >= 8 {
            let b = (self.acc >> (self.n - 8)) as u8;
            self.out.push(b);
            if b == 0xFF {
                self.out.push(0);
            }
            self.n -= 8;
        }
        self.acc &= (1 << self.n) - 1;
    }
    fn flush(&mut self) {
        if self.n > 0 {
            let pad = 8 - self.n;
            self.put((1 << pad) - 1, pad as u8);
        }
    }
}

/// Number of bits of |v| and the T.81 bit pattern for v.
fn category(v: i32) -> (u8, u16) {
    let a = v.unsigned_abs();
    let n = (32 - a.leading_zeros()) as u8;
    let bits = if v < 0 { v - 1 } else { v };
    (n, (bits as u32 & ((1u32 << n) - 1)) as u16)
}

pub struct JpegEncoder {
    q: [[f32; 64]; 2],
    qt: [[u8; 64]; 2],
    huff: [Huff; 4],
    cos: [[f32; 8]; 8],
}

impl JpegEncoder {
    pub fn new(quality: u8) -> Self {
        let qt = [scaled(&LUMA_Q, quality), scaled(&CHROMA_Q, quality)];
        let mut q = [[0f32; 64]; 2];
        for t in 0..2 {
            for i in 0..64 {
                q[t][i] = f32::from(qt[t][i]);
            }
        }
        let mut cos = [[0f32; 8]; 8];
        for (u, row) in cos.iter_mut().enumerate() {
            let c = if u == 0 { 1.0 / 2f32.sqrt() } else { 1.0 };
            for (x, v) in row.iter_mut().enumerate() {
                *v =
                    c * 0.5 * (((2 * x + 1) as f32 * u as f32 * std::f32::consts::PI) / 16.0).cos();
            }
        }
        Self {
            q,
            qt,
            huff: std_tables(),
            cos,
        }
    }

    /// Encode a tightly packed I420 picture (even width and height).
    pub fn encode_i420(&self, data: &[u8], width: u32, height: u32) -> Option<Vec<u8>> {
        let (w, h) = (width as usize, height as usize);
        let (cw, ch) = (w / 2, h / 2);
        if w == 0 || h == 0 || w > 65535 || h > 65535 || data.len() < w * h + 2 * cw * ch {
            return None;
        }
        let (yp, rest) = data.split_at(w * h);
        let (up, vp) = rest.split_at(cw * ch);
        let mut out = Vec::with_capacity(w * h / 4 + 1024);
        self.headers(&mut out, width as u16, height as u16);
        let mut bw = BitWriter { out, acc: 0, n: 0 };
        let mut dc = [0i32; 3];
        let mut blk = [0f32; 64];
        for my in (0..h).step_by(16) {
            for mx in (0..w).step_by(16) {
                for (bx, by) in [(0, 0), (8, 0), (0, 8), (8, 8)] {
                    load(&mut blk, yp, w, h, mx + bx, my + by);
                    self.block(&mut bw, &mut blk, &mut dc[0], 0);
                }
                load(&mut blk, up, cw, ch, mx / 2, my / 2);
                self.block(&mut bw, &mut blk, &mut dc[1], 1);
                load(&mut blk, vp, cw, ch, mx / 2, my / 2);
                self.block(&mut bw, &mut blk, &mut dc[2], 1);
            }
        }
        bw.flush();
        let mut out = bw.out;
        out.extend_from_slice(&[0xFF, 0xD9]);
        Some(out)
    }

    fn headers(&self, out: &mut Vec<u8>, w: u16, h: u16) {
        out.extend_from_slice(&[0xFF, 0xD8]);
        // DQT: two 8-bit tables in zigzag order.
        out.extend_from_slice(&[0xFF, 0xDB, 0, 132]);
        for (t, table) in self.qt.iter().enumerate() {
            out.push(t as u8);
            out.extend(ZIGZAG.iter().map(|&i| table[i]));
        }
        // SOF0: 8-bit, three components, Y at 2x2, Cb and Cr at 1x1.
        out.extend_from_slice(&[0xFF, 0xC0, 0, 17, 8]);
        out.extend_from_slice(&h.to_be_bytes());
        out.extend_from_slice(&w.to_be_bytes());
        out.extend_from_slice(&[3, 1, 0x22, 0, 2, 0x11, 1, 3, 0x11, 1]);
        out.extend_from_slice(STD_DHT);
        out.extend_from_slice(&[0xFF, 0xDA, 0, 12, 3, 1, 0x00, 2, 0x11, 3, 0x11, 0, 63, 0]);
    }

    fn block(&self, bw: &mut BitWriter, blk: &mut [f32; 64], pred: &mut i32, t: usize) {
        // Separable DCT: rows, then columns.
        let mut tmp = [0f32; 64];
        for y in 0..8 {
            for u in 0..8 {
                let mut s = 0.0;
                for x in 0..8 {
                    s += blk[y * 8 + x] * self.cos[u][x];
                }
                tmp[y * 8 + u] = s;
            }
        }
        for u in 0..8 {
            for v in 0..8 {
                let mut s = 0.0;
                for y in 0..8 {
                    s += tmp[y * 8 + u] * self.cos[v][y];
                }
                blk[v * 8 + u] = s;
            }
        }
        let mut z = [0i32; 64];
        for (k, &i) in ZIGZAG.iter().enumerate() {
            z[k] = (blk[i] / self.q[t][i]).round() as i32;
        }
        let (dch, ach) = (&self.huff[t * 2], &self.huff[t * 2 + 1]);
        let diff = z[0] - *pred;
        *pred = z[0];
        let (n, bits) = category(diff);
        bw.put(dch.code[n as usize], dch.len[n as usize]);
        bw.put(bits, n);
        let mut run = 0;
        for &c in &z[1..] {
            if c == 0 {
                run += 1;
                continue;
            }
            while run > 15 {
                bw.put(ach.code[0xF0], ach.len[0xF0]);
                run -= 16;
            }
            let (n, bits) = category(c);
            let sym = (run << 4) | n as usize;
            bw.put(ach.code[sym], ach.len[sym]);
            bw.put(bits, n);
            run = 0;
        }
        if run > 0 {
            bw.put(ach.code[0], ach.len[0]);
        }
    }
}

/// An 8x8 block at (x0, y0) of a plane, edges repeated, level-shifted.
fn load(blk: &mut [f32; 64], plane: &[u8], w: usize, h: usize, x0: usize, y0: usize) {
    for y in 0..8 {
        let row = (y0 + y).min(h - 1) * w;
        for x in 0..8 {
            blk[y * 8 + x] = f32::from(plane[row + (x0 + x).min(w - 1)]) - 128.0;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::video::jpeg::{dimensions, MjpegDecoder};

    fn picture(w: usize, h: usize) -> Vec<u8> {
        let mut d = vec![0u8; w * h * 3 / 2];
        for y in 0..h {
            for x in 0..w {
                d[y * w + x] = ((x * 255) / w) as u8;
            }
        }
        for (i, v) in d[w * h..].iter_mut().enumerate() {
            *v = if i < w * h / 4 { 90 } else { 200 };
        }
        d
    }

    #[test]
    fn round_trip_through_the_decoder() {
        let (w, h) = (100usize, 36usize);
        let src = picture(w, h);
        let jpeg = JpegEncoder::new(90)
            .encode_i420(&src, w as u32, h as u32)
            .unwrap();
        assert_eq!(dimensions(&jpeg), Some((100, 36)));
        let mut out = Vec::new();
        let d = MjpegDecoder::new().decode_i420(&jpeg, &mut out).unwrap();
        assert_eq!((d.width, d.height), (100, 36));
        // Close to the source (lossy, so a tolerance).
        let err: u64 = src
            .iter()
            .zip(&out)
            .map(|(a, b)| u64::from(a.abs_diff(*b)))
            .sum();
        let mean = err as f64 / src.len() as f64;
        assert!(mean < 3.0, "mean abs error {mean}");
    }

    #[test]
    fn rejects_short_input() {
        assert!(JpegEncoder::new(75).encode_i420(&[0; 10], 16, 16).is_none());
    }
}
