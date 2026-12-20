// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Ahmet OZER

//! MJPEG frames to planar I420 (Y, U, V with 4:2:0 subsampling), with no RGB
//! detour, using libjpeg-turbo's planar YUV output (`tj3DecompressToYUVPlanes8`;
//! NEON SIMD on armv7 and aarch64, which the old pure-Rust decoder only had on aarch64).
//!
//! - A baseline JPEG that is already 4:2:0 is decoded straight into the
//!   caller's I420 buffer (no copy, no conversion).
//! - Other subsamplings (4:2:2 from most dongles, 4:4:4, 4:4:0, 4:1:1,
//!   greyscale) are decoded into reused scratch planes and the chroma is
//!   box-filtered down to 4:2:0.
//! - Dongles often send frames cut short, and some cheap ones leave out the
//!   Huffman tables (as the MJPEG-in-AVI convention allows). The first is
//!   detected by [`is_complete`] before decoding, the second is repaired by
//!   inserting the standard tables.
//!
//! The libjpeg-turbo handle and the output and scratch planes are reused between
//! frames. [`simd_enabled`] says whether the SIMD routines are in use.

use std::ffi::CStr;
use std::time::Instant;
use turbojpeg_sys as tj;

extern "C" {
    // libjpeg-turbo's own SIMD probe (it is in the static library; returns 1 when the
    // NEON/SSE2 inverse DCT is compiled in and the CPU has it).
    fn jsimd_can_idct_islow() -> libc::c_int;
}

/// True if libjpeg-turbo decodes with SIMD (NEON on arm, SSE2/AVX2 on x86): the build has
/// the routines (the build fails without them, `REQUIRE_SIMD`) and this CPU has the
/// instructions. `JSIMD_FORCENONE=1` in the environment switches them off.
pub fn simd_enabled() -> bool {
    // SAFETY: no arguments, no state besides libjpeg-turbo's own one-time CPU probe.
    unsafe { jsimd_can_idct_islow() != 0 }
}

/// One-line description of the decoder for `unkvm doctor`.
pub fn decoder_description() -> String {
    format!(
        "libjpeg-turbo (TurboJPEG 3), SIMD {}",
        if simd_enabled() {
            "on"
        } else {
            "OFF: scalar decode, 2-3 times slower"
        }
    )
}

/// libjpeg-turbo decompressor handle.
struct Tj(tj::tjhandle);

// SAFETY: a TurboJPEG handle may be used from any one thread at a time and `Tj` is only
// reached through `&mut MjpegDecoder`.
unsafe impl Send for Tj {}

impl Tj {
    fn new() -> Result<Self, JpegError> {
        // SAFETY: plain constructor.
        let h = unsafe { tj::tj3Init(tj::TJINIT_TJINIT_DECOMPRESS as _) };
        if h.is_null() {
            return Err(JpegError::Corrupt("libjpeg-turbo: out of memory".into()));
        }
        // Refuse absurd sizes inside the library too (progressive scans and so on).
        // SAFETY: valid handle.
        unsafe {
            tj::tj3Set(h, tj::TJPARAM_TJPARAM_MAXPIXELS as _, MAX_PIXELS as _);
        }
        Ok(Tj(h))
    }

    fn message(&self) -> String {
        // SAFETY: the returned string lives in the handle until the next call.
        unsafe { CStr::from_ptr(tj::tj3GetErrorStr(self.0)) }
            .to_string_lossy()
            .into_owned()
    }

    fn get(&self, param: tj::TJPARAM) -> i32 {
        // SAFETY: valid handle.
        unsafe { tj::tj3Get(self.0, param as _) }
    }

    /// True if the last failed call only raised a warning (the picture is complete).
    fn only_warning(&self) -> bool {
        // SAFETY: valid handle.
        unsafe { tj::tj3GetErrorCode(self.0) == tj::TJERR_TJERR_WARNING as i32 }
    }
}

impl Drop for Tj {
    fn drop(&mut self) {
        // SAFETY: the handle came from tj3Init and is not used again.
        unsafe { tj::tj3Destroy(self.0) }
    }
}

/// Standard Huffman tables (ITU T.81 Annex K) as four DHT segments, for
/// frames that come without any.
pub(crate) const STD_DHT: &[u8] = include_bytes!("std_dht.bin");

/// Refuse pictures bigger than this (about 2560x1600): scratch planes for
/// a 4:4:4 picture would be three times the pixel count on a small board.
const MAX_PIXELS: usize = 2560 * 1600;

#[derive(Debug, PartialEq, Eq)]
pub enum JpegError {
    /// Missing SOI, or no EOI at the end: cut short in transit.
    Incomplete,
    /// The decoder rejected the data.
    Corrupt(String),
    /// Valid JPEG, but not something this path handles.
    Unsupported(String),
}

impl std::fmt::Display for JpegError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            JpegError::Incomplete => write!(f, "incomplete JPEG (no SOI/EOI)"),
            JpegError::Corrupt(e) => write!(f, "corrupt JPEG: {e}"),
            JpegError::Unsupported(e) => write!(f, "unsupported JPEG: {e}"),
        }
    }
}

impl std::error::Error for JpegError {}

/// Cheap check for a whole frame: starts with SOI and, ignoring trailing
/// zero padding, ends with EOI (what ustreamer's `us_is_jpeg` does).
pub fn is_complete(data: &[u8]) -> bool {
    if data.len() < 100 || data[0] != 0xFF || data[1] != 0xD8 {
        return false;
    }
    let mut end = data.len();
    while end > 2 && data[end - 1] == 0 {
        end -= 1;
    }
    data[end - 2] == 0xFF && data[end - 1] == 0xD9
}

/// True if a DHT marker precedes the first scan.
fn has_huffman_tables(data: &[u8]) -> bool {
    let mut i = 2;
    while i + 4 <= data.len() {
        if data[i] != 0xFF {
            return true; // not walkable; let the decoder judge
        }
        match data[i + 1] {
            0xC4 => return true,
            0xDA => return false,
            0xFF => i += 1, // fill byte
            0x01 | 0xD0..=0xD7 => i += 2,
            _ => i += 2 + u16::from_be_bytes([data[i + 2], data[i + 3]]) as usize,
        }
    }
    true
}

/// Picture size from the first SOF marker, without decoding.
pub fn dimensions(data: &[u8]) -> Option<(u32, u32)> {
    if data.len() < 4 || data[0] != 0xFF || data[1] != 0xD8 {
        return None;
    }
    let mut i = 2;
    while i + 4 <= data.len() {
        if data[i] != 0xFF {
            return None;
        }
        match data[i + 1] {
            0xC0..=0xCF if !matches!(data[i + 1], 0xC4 | 0xC8 | 0xCC) => {
                let s = data.get(i + 5..i + 9)?;
                let h = u32::from(u16::from_be_bytes([s[0], s[1]]));
                let w = u32::from(u16::from_be_bytes([s[2], s[3]]));
                return (w > 0 && h > 0).then_some((w, h));
            }
            0xDA => return None,
            0xFF => i += 1,
            0x01 | 0xD0..=0xD7 => i += 2,
            _ => i += 2 + u16::from_be_bytes([data[i + 2], data[i + 3]]) as usize,
        }
    }
    None
}

/// `data` as a JPEG any decoder takes: the standard Huffman tables are
/// inserted when the frame has none (MJPEG-in-AVI style dongles).
pub fn with_tables(data: &[u8]) -> std::borrow::Cow<'_, [u8]> {
    if has_huffman_tables(data) {
        return std::borrow::Cow::Borrowed(data);
    }
    match sos_offset(data) {
        Some(at) => {
            let mut v = Vec::with_capacity(data.len() + STD_DHT.len());
            v.extend_from_slice(&data[..at]);
            v.extend_from_slice(STD_DHT);
            v.extend_from_slice(&data[at..]);
            std::borrow::Cow::Owned(v)
        }
        None => std::borrow::Cow::Borrowed(data),
    }
}

/// Where the tables go: just before SOS.
fn sos_offset(data: &[u8]) -> Option<usize> {
    let mut i = 2;
    while i + 4 <= data.len() {
        if data[i] != 0xFF {
            return None;
        }
        match data[i + 1] {
            0xDA => return Some(i),
            0xFF => i += 1,
            0x01 | 0xD0..=0xD7 => i += 2,
            _ => i += 2 + u16::from_be_bytes([data[i + 2], data[i + 3]]) as usize,
        }
    }
    None
}

/// What one decode produced and what it cost.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Decoded {
    /// Output size (the picture's size rounded down to even).
    pub width: u32,
    pub height: u32,
    pub decode_us: u32,
    /// Chroma downsampling and cropping; 0 for 4:2:0 input.
    pub convert_us: u32,
}

#[derive(Default)]
pub struct MjpegDecoder {
    scratch: [Vec<u8>; 3],
    repaired: Vec<u8>,
    tj: Option<Tj>,
}

impl MjpegDecoder {
    pub fn new() -> Self {
        Self::default()
    }

    /// Decode `jpeg` into `out` as tightly packed I420 (`w*h` luma, then
    /// two `w/2*h/2` chroma planes). `out` is resized, never shrunk below
    /// what was needed.
    pub fn decode_i420(&mut self, jpeg: &[u8], out: &mut Vec<u8>) -> Result<Decoded, JpegError> {
        if !is_complete(jpeg) {
            return Err(JpegError::Incomplete);
        }
        let data: &[u8] = if has_huffman_tables(jpeg) {
            jpeg
        } else {
            let at = sos_offset(jpeg).ok_or(JpegError::Incomplete)?;
            self.repaired.clear();
            self.repaired.extend_from_slice(&jpeg[..at]);
            self.repaired.extend_from_slice(STD_DHT);
            self.repaired.extend_from_slice(&jpeg[at..]);
            &self.repaired
        };

        let t0 = Instant::now();
        if self.tj.is_none() {
            self.tj = Some(Tj::new()?);
        }
        let t = self.tj.as_ref().expect("just set");
        // After a failed call the library handle can be left in the middle of a header
        // (a later call would then skip reading the next frame's header): it is dropped
        // and made anew on the next frame.
        // SAFETY: valid handle; `data` is a live slice for the call.
        if unsafe { tj::tj3DecompressHeader(t.0, data.as_ptr(), data.len() as _) } != 0
            && !t.only_warning()
        {
            let e = JpegError::Corrupt(t.message());
            self.tj = None;
            return Err(e);
        }
        let (w, h) = (
            t.get(tj::TJPARAM_TJPARAM_JPEGWIDTH),
            t.get(tj::TJPARAM_TJPARAM_JPEGHEIGHT),
        );
        let subsamp = t.get(tj::TJPARAM_TJPARAM_SUBSAMP);
        let (w, h) = (w.max(0) as usize, h.max(0) as usize);
        // A stream without a frame header (only tables, or garbage between SOI and EOI)
        // makes the header call return success and keep the previous frame's values.
        if dimensions(data) != Some((w as u32, h as u32)) {
            self.tj = None;
            return Err(JpegError::Corrupt("no frame header".into()));
        }
        if w == 0 || h == 0 || w.saturating_mul(h) > MAX_PIXELS {
            return Err(JpegError::Unsupported(format!("picture size {w}x{h}")));
        }
        if t.get(tj::TJPARAM_TJPARAM_PRECISION) != 8 || t.get(tj::TJPARAM_TJPARAM_LOSSLESS) != 0 {
            return Err(JpegError::Unsupported("not 8-bit lossy".into()));
        }
        let cs = t.get(tj::TJPARAM_TJPARAM_COLORSPACE);
        if cs == tj::TJCS_TJCS_CMYK as i32 || cs == tj::TJCS_TJCS_YCCK as i32 {
            return Err(JpegError::Unsupported("CMYK".into()));
        }
        if subsamp < 0 || subsamp >= tj::TJ_NUMSAMP as i32 {
            return Err(JpegError::Unsupported("chroma subsampling".into()));
        }
        let (ew, eh) = (w & !1, h & !1);
        if ew == 0 || eh == 0 {
            return Err(JpegError::Unsupported(format!("picture size {w}x{h}")));
        }
        let (cw, ch) = (ew / 2, eh / 2);
        let (ysz, csz) = (ew * eh, cw * ch);
        out.resize(ysz + 2 * csz, 0);

        let gray = subsamp == tj::TJSAMP_TJSAMP_GRAY;
        // Plane sizes as libjpeg-turbo writes them.
        let mut pw = [0usize; 3];
        let mut ph = [0usize; 3];
        for i in 0..if gray { 1 } else { 3 } {
            // SAFETY: pure functions.
            unsafe {
                pw[i] = tj::tj3YUVPlaneWidth(i as _, w as _, subsamp) as usize;
                ph[i] = tj::tj3YUVPlaneHeight(i as _, h as _, subsamp) as usize;
            }
        }
        // 4:2:0 with even size: decode straight into the output planes.
        let direct = subsamp == tj::TJSAMP_TJSAMP_420 && (w, h) == (ew, eh);
        let mut ptrs = [std::ptr::null_mut::<u8>(); 3];
        let mut strides = [0i32; 3];
        if direct {
            let (y, rest) = out.split_at_mut(ysz);
            let (u, v) = rest.split_at_mut(csz);
            ptrs = [y.as_mut_ptr(), u.as_mut_ptr(), v.as_mut_ptr()];
            strides = [w as i32, cw as i32, cw as i32];
        } else {
            for (i, s) in self.scratch.iter_mut().enumerate() {
                s.resize(pw[i] * ph[i], 0);
                ptrs[i] = s.as_mut_ptr();
                strides[i] = pw[i] as i32;
            }
            if gray {
                // The library wants three plane pointers only for colour pictures.
                ptrs[1] = std::ptr::null_mut();
                ptrs[2] = std::ptr::null_mut();
            }
        }
        // SAFETY: every plane pointer addresses `stride * plane height` writable bytes
        // (`out` or `scratch`, sized above), `data` is live for the call.
        let r = unsafe {
            tj::tj3DecompressToYUVPlanes8(
                t.0,
                data.as_ptr(),
                data.len() as _,
                ptrs.as_mut_ptr(),
                strides.as_mut_ptr(),
            )
        };
        if r != 0 && !t.only_warning() {
            let e = JpegError::Corrupt(t.message());
            self.tj = None;
            return Err(e);
        }
        let t1 = Instant::now();
        if direct {
            return Ok(Decoded {
                width: ew as u32,
                height: eh as u32,
                decode_us: (t1 - t0).as_micros() as u32,
                convert_us: 0,
            });
        }

        let (y, rest) = out.split_at_mut(ysz);
        let (u, v) = rest.split_at_mut(csz);
        if w == ew && h == eh {
            y.copy_from_slice(&self.scratch[0][..ysz]);
        } else {
            // (the library's luma plane is padded to an even width)
            for row in 0..eh {
                y[row * ew..(row + 1) * ew].copy_from_slice(&self.scratch[0][row * pw[0]..][..ew]);
            }
        }
        if gray {
            u.fill(128);
            v.fill(128);
        } else {
            to_420(&self.scratch[1], pw[1], ph[1], u, cw, ch)?;
            to_420(&self.scratch[2], pw[2], ph[2], v, cw, ch)?;
        }
        Ok(Decoded {
            width: ew as u32,
            height: eh as u32,
            decode_us: (t1 - t0).as_micros() as u32,
            convert_us: t1.elapsed().as_micros() as u32,
        })
    }
}

/// Resample a `sw`x`sh` chroma plane to `dw`x`dh`: average when shrinking
/// (4:4:4 and 4:2:2 to 4:2:0), repeat when growing (4:1:1).
fn to_420(
    src: &[u8],
    sw: usize,
    sh: usize,
    dst: &mut [u8],
    dw: usize,
    dh: usize,
) -> Result<(), JpegError> {
    if sw == 0 || sh == 0 || sw > 4 * dw || sh > 2 * dh + 1 || src.len() < sw * sh {
        return Err(JpegError::Unsupported(format!(
            "chroma {sw}x{sh} for {dw}x{dh}"
        )));
    }
    // The two cases dongles produce, as plain row loops.
    if sw >= dw && sw <= dw + 1 && sh == 2 * dh {
        // 4:2:2: average vertical pairs.
        for y in 0..dh {
            let a = &src[2 * y * sw..][..dw];
            let b = &src[(2 * y + 1) * sw..][..dw];
            for ((d, &p), &q) in dst[y * dw..][..dw].iter_mut().zip(a).zip(b) {
                *d = ((u16::from(p) + u16::from(q) + 1) >> 1) as u8;
            }
        }
        return Ok(());
    }
    if sw == 2 * dw && sh == 2 * dh {
        // 4:4:4: average 2x2 blocks.
        for y in 0..dh {
            let a = &src[2 * y * sw..][..sw];
            let b = &src[(2 * y + 1) * sw..][..sw];
            for (x, d) in dst[y * dw..][..dw].iter_mut().enumerate() {
                let sum = u16::from(a[2 * x])
                    + u16::from(a[2 * x + 1])
                    + u16::from(b[2 * x])
                    + u16::from(b[2 * x + 1]);
                *d = ((sum + 2) >> 2) as u8;
            }
        }
        return Ok(());
    }
    let range = |i: usize, s: usize, d: usize| {
        let a = i * s / d;
        (a, ((i + 1) * s / d).max(a + 1).min(s))
    };
    for y in 0..dh {
        let (y0, y1) = range(y, sh, dh);
        for x in 0..dw {
            let (x0, x1) = range(x, sw, dw);
            let mut sum = 0u32;
            for row in y0..y1 {
                for &p in &src[row * sw + x0..row * sw + x1] {
                    sum += u32::from(p);
                }
            }
            let cnt = ((y1 - y0) * (x1 - x0)) as u32;
            dst[y * dw + x] = ((sum + cnt / 2) / cnt) as u8;
        }
    }
    Ok(())
}

/// `unkvm jpeg-bench`: per-frame decode and conversion time (median and p95, ms) of the
/// software decoder on each file, on this machine, on one thread.
pub fn bench(files: &[std::path::PathBuf], iterations: usize) -> anyhow::Result<()> {
    println!("decoder: {}", decoder_description());
    for f in files {
        let jpeg = std::fs::read(f)?;
        let mut d = MjpegDecoder::new();
        let mut out = Vec::new();
        let (mut dec, mut conv, mut tot) = (Vec::new(), Vec::new(), Vec::new());
        let mut size = (0, 0);
        for i in 0..30 + iterations {
            let t = Instant::now();
            let info = d
                .decode_i420(&jpeg, &mut out)
                .map_err(|e| anyhow::anyhow!("{}: {e}", f.display()))?;
            let total = t.elapsed().as_micros() as f64 / 1000.0;
            size = (info.width, info.height);
            if i >= 30 {
                dec.push(f64::from(info.decode_us) / 1000.0);
                conv.push(f64::from(info.convert_us) / 1000.0);
                tot.push(total);
            }
        }
        let stat = |v: &mut Vec<f64>| {
            v.sort_by(|a, b| a.total_cmp(b));
            (v[v.len() / 2], v[(v.len() * 95 / 100).min(v.len() - 1)])
        };
        let (d, c, t) = (stat(&mut dec), stat(&mut conv), stat(&mut tot));
        println!(
            "{} {}x{} {} bytes: decode {:.2} ms (p95 {:.2}) + convert {:.2} ms (p95 {:.2}) = total median {:.2} ms (p95 {:.2})",
            f.display(), size.0, size.1, jpeg.len(), d.0, d.1, c.0, c.1, t.0, t.1
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const P720_420: &[u8] = include_bytes!("fixtures/720p_420.jpg");
    const P720_422: &[u8] = include_bytes!("fixtures/720p_422.jpg");
    const P1080_420: &[u8] = include_bytes!("fixtures/1080p_420.jpg");
    const SMALL_444: &[u8] = include_bytes!("fixtures/small_444.jpg");

    /// FNV-1a, 64 bit.
    fn fnv(data: &[u8]) -> u64 {
        data.iter().fold(0xcbf2_9ce4_8422_2325u64, |h, &b| {
            (h ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3)
        })
    }

    fn decode(jpeg: &[u8]) -> (Decoded, Vec<u8>) {
        let mut d = MjpegDecoder::new();
        let mut out = Vec::new();
        let info = d.decode_i420(jpeg, &mut out).unwrap();
        (info, out)
    }

    fn mean(v: &[u8]) -> f64 {
        v.iter().map(|&b| f64::from(b)).sum::<f64>() / v.len() as f64
    }

    /// Output size and a checksum of the decoded planes. The checksums pin
    /// libjpeg-turbo's output for these fixtures (the same with and without SIMD, they
    /// were recorded on aarch64); a decoder upgrade that changes them needs a look at the
    /// pictures (see also `agrees_with_zune_jpeg`).
    #[test]
    fn fixtures_decode_to_expected_size_and_checksum() {
        let mut bad = Vec::new();
        for (name, jpeg, w, h, sum) in [
            ("720p 4:2:0", P720_420, 1280, 720, 0xf61f_6508_b7d9_3162),
            ("720p 4:2:2", P720_422, 1280, 720, 0x7bb1_9e95_0696_b4b7),
            ("1080p 4:2:0", P1080_420, 1920, 1080, 0x9b04_7353_7eb4_a29d),
            ("64x48 4:4:4", SMALL_444, 64, 48, 0xca80_0d44_4b88_c483),
        ] {
            let (info, out) = decode(jpeg);
            assert_eq!((info.width, info.height), (w, h), "{name}");
            assert_eq!(out.len(), (w * h * 3 / 2) as usize, "{name}");
            if fnv(&out) != sum {
                bad.push(name);
            }
        }
        assert!(bad.is_empty(), "checksum differs: {bad:?}");
    }

    #[test]
    fn decoded_pixels_are_plausible() {
        // The fixtures are bands of blue-ish gradient with coloured boxes:
        // luma is mid-range, chroma is not the neutral 128 it would be if
        // the chroma planes were left empty.
        for jpeg in [P720_420, P720_422, SMALL_444] {
            let (info, out) = decode(jpeg);
            let ysz = (info.width * info.height) as usize;
            let (y, c) = out.split_at(ysz);
            let (u, v) = c.split_at(c.len() / 2);
            let my = mean(y);
            assert!((30.0..200.0).contains(&my), "luma mean {my}");
            assert!((mean(u) - 128.0).abs() > 3.0, "u mean {}", mean(u));
            assert!((mean(v) - 128.0).abs() > 1.0, "v mean {}", mean(v));
        }
    }

    #[test]
    fn subsampled_422_agrees_with_420_in_flat_areas() {
        // Same picture content (same seed per name length), different
        // subsampling: the downsampled chroma must be close to the direct one.
        let (a, oa) = decode(P720_420);
        let (b, ob) = decode(P720_422);
        assert_eq!((a.width, a.height), (b.width, b.height));
        let ysz = (a.width * a.height) as usize;
        let (ua, ub) = (&oa[ysz..ysz + ysz / 4], &ob[ysz..ysz + ysz / 4]);
        assert!(
            (mean(ua) - mean(ub)).abs() < 3.0,
            "{} vs {}",
            mean(ua),
            mean(ub)
        );
    }

    #[test]
    fn direct_420_path_has_no_convert_step() {
        let (info, _) = decode(P720_420);
        assert_eq!(info.convert_us, 0);
        let (info, _) = decode(P720_422);
        assert!(info.decode_us > 0);
    }

    #[test]
    fn truncated_jpeg_is_rejected() {
        let mut d = MjpegDecoder::new();
        let mut out = Vec::new();
        for cut in [P720_420.len() - 1, P720_420.len() / 2, 150, 1] {
            let e = d.decode_i420(&P720_420[..cut], &mut out).unwrap_err();
            assert_eq!(e, JpegError::Incomplete, "cut at {cut}");
        }
        assert!(!is_complete(&[]));
        assert!(is_complete(P720_420));
        // Trailing zero padding after EOI is fine.
        let mut padded = P720_420.to_vec();
        padded.extend_from_slice(&[0; 7]);
        assert!(is_complete(&padded));
        assert!(d.decode_i420(&padded, &mut out).is_ok());
    }

    #[test]
    fn corrupt_headers_are_an_error_not_a_panic() {
        let mut d = MjpegDecoder::new();
        let mut out = Vec::new();
        // No frame header (libjpeg skips garbage before a marker, so wreck the SOF itself).
        let mut bad = P720_420.to_vec();
        let sof = bad.windows(2).position(|w| w == [0xFF, 0xC0]).unwrap();
        bad[sof..sof + 12].fill(0x11);
        let e = d.decode_i420(&bad, &mut out);
        assert!(e.is_err(), "{e:?}");
        // The decoder is still good afterwards.
        let r = d.decode_i420(P720_420, &mut out);
        assert!(r.is_ok(), "{r:?} after {e:?}");
    }

    #[test]
    fn frame_without_huffman_tables_is_repaired() {
        // Cut the four DHT segments out of a fixture, as some dongles do.
        let mut stripped = P720_420.to_vec();
        let at = sos_offset(&stripped).unwrap();
        let start = stripped
            .windows(STD_DHT.len())
            .position(|w| w == STD_DHT)
            .expect("fixture carries the standard tables");
        assert!(start < at);
        stripped.drain(start..start + STD_DHT.len());
        assert!(!has_huffman_tables(&stripped));
        let (_, with) = decode(P720_420);
        let (_, without) = decode(&stripped);
        assert_eq!(fnv(&with), fnv(&without));
    }

    #[test]
    fn odd_sizes_are_cropped_to_even() {
        // Re-encode is not available, so patch the frame header of the tiny
        // 4:4:4 fixture: 63x47 instead of 64x48 only crops the last column/row.
        let mut j = SMALL_444.to_vec();
        let sof = j.windows(2).position(|w| w == [0xFF, 0xC0]).unwrap();
        j[sof + 5..sof + 7].copy_from_slice(&47u16.to_be_bytes());
        j[sof + 7..sof + 9].copy_from_slice(&63u16.to_be_bytes());
        let (info, out) = decode(&j);
        assert_eq!((info.width, info.height), (62, 46));
        assert_eq!(out.len(), 62 * 46 * 3 / 2);
    }

    // ---- generated pictures and the zune-jpeg reference ----

    /// A test picture: smooth colour gradients plus a hard-edged box and some noise.
    fn picture(w: usize, h: usize) -> Vec<u8> {
        let mut px = Vec::with_capacity(w * h * 3);
        let mut seed = 12345u32;
        for y in 0..h {
            for x in 0..w {
                seed = seed.wrapping_mul(1_103_515_245).wrapping_add(12345);
                let n = ((seed >> 16) & 7) as usize;
                let boxed = (w / 4..w / 2).contains(&x) && (h / 4..h / 2).contains(&y);
                let (r, g, b) = if boxed {
                    (230, 40, 60)
                } else {
                    (x * 255 / w, y * 255 / h, 255 - (x + y) * 255 / (w + h))
                };
                px.extend_from_slice(&[(r + n) as u8, (g + n) as u8, (b + n) as u8]);
            }
        }
        px
    }

    /// Compress `picture(w, h)` with libjpeg-turbo; `restart_rows` > 0 adds restart markers.
    fn encode(w: usize, h: usize, subsamp: i32, restart_rows: i32, progressive: bool) -> Vec<u8> {
        let px = picture(w, h);
        let mut buf: *mut u8 = std::ptr::null_mut();
        let mut size = 0;
        // SAFETY: plain use of the compressor on a buffer of w*h*3 bytes; the output
        // buffer is copied and freed.
        unsafe {
            let c = tj::tj3Init(tj::TJINIT_TJINIT_COMPRESS as _);
            assert!(!c.is_null());
            tj::tj3Set(c, tj::TJPARAM_TJPARAM_SUBSAMP as _, subsamp);
            tj::tj3Set(c, tj::TJPARAM_TJPARAM_QUALITY as _, 90);
            tj::tj3Set(c, tj::TJPARAM_TJPARAM_RESTARTROWS as _, restart_rows);
            tj::tj3Set(c, tj::TJPARAM_TJPARAM_PROGRESSIVE as _, progressive as i32);
            let r = tj::tj3Compress8(
                c,
                px.as_ptr(),
                w as _,
                0,
                h as _,
                tj::TJPF_TJPF_RGB as _,
                &mut buf,
                &mut size,
            );
            assert_eq!(r, 0);
            let v = std::slice::from_raw_parts(buf, size as usize).to_vec();
            tj::tj3Free(buf.cast());
            tj::tj3Destroy(c);
            v
        }
    }

    const SUBSAMPS: [(&str, i32); 7] = [
        ("4:4:4", tj::TJSAMP_TJSAMP_444),
        ("4:2:2", tj::TJSAMP_TJSAMP_422),
        ("4:2:0", tj::TJSAMP_TJSAMP_420),
        ("gray", tj::TJSAMP_TJSAMP_GRAY),
        ("4:4:0", tj::TJSAMP_TJSAMP_440),
        ("4:1:1", tj::TJSAMP_TJSAMP_411),
        ("4:4:1", tj::TJSAMP_TJSAMP_441),
    ];

    /// What the previous decoder (zune-jpeg, same chroma box filter) gives.
    fn zune_i420(jpeg: &[u8]) -> (usize, usize, Vec<u8>) {
        use zune_jpeg::zune_core::bytestream::ZCursor;
        let mut d = zune_jpeg::JpegDecoder::new(ZCursor::new(jpeg));
        d.decode_headers().unwrap();
        let mut raw = d.raw_output();
        let n = raw.num_components().unwrap();
        let layout = raw.layout().unwrap();
        let (w, h) = (layout[0].width, layout[0].height);
        let mut planes: Vec<Vec<u8>> = (0..n)
            .map(|i| vec![0; layout[i].width * layout[i].height])
            .collect();
        let strides: Vec<usize> = layout[..n].iter().map(|p| p.width).collect();
        let mut refs: Vec<&mut [u8]> = planes.iter_mut().map(|v| v.as_mut_slice()).collect();
        raw.decode_into_planes_strided(&mut refs, &strides).unwrap();
        let (ew, eh) = (w & !1, h & !1);
        let (cw, ch) = (ew / 2, eh / 2);
        let mut out = vec![128u8; ew * eh + 2 * cw * ch];
        for row in 0..eh {
            out[row * ew..(row + 1) * ew].copy_from_slice(&planes[0][row * w..][..ew]);
        }
        if n == 3 {
            let (sw, sh) = (layout[1].width, layout[1].height);
            let (_, rest) = out.split_at_mut(ew * eh);
            let (u, v) = rest.split_at_mut(cw * ch);
            to_420(&planes[1], sw, sh, u, cw, ch).unwrap();
            to_420(&planes[2], sw, sh, v, cw, ch).unwrap();
        }
        (ew, eh, out)
    }

    /// (mean absolute difference, largest difference) per plane (Y, U, V).
    fn diff(a: &[u8], b: &[u8], w: usize, h: usize) -> [(f64, u8); 3] {
        assert_eq!(a.len(), b.len());
        let (y, c) = (w * h, w * h / 4);
        [(0, y), (y, y + c), (y + c, y + 2 * c)].map(|(s, e)| {
            let d: Vec<u8> = a[s..e]
                .iter()
                .zip(&b[s..e])
                .map(|(&p, &q)| p.abs_diff(q))
                .collect();
            (
                d.iter().map(|&x| f64::from(x)).sum::<f64>() / d.len() as f64,
                *d.iter().max().unwrap(),
            )
        })
    }

    #[test]
    fn agrees_with_zune_jpeg() {
        // Real fixtures and generated pictures of every subsampling, even and odd sizes,
        // with and without restart markers, baseline and progressive. Both decoders do
        // the same maths up to rounding, so the pictures match within a few levels.
        let mut cases: Vec<(String, Vec<u8>)> = vec![
            ("720p 4:2:0".into(), P720_420.to_vec()),
            ("720p 4:2:2".into(), P720_422.to_vec()),
            ("1080p 4:2:0".into(), P1080_420.to_vec()),
            ("64x48 4:4:4".into(), SMALL_444.to_vec()),
        ];
        for (name, ss) in SUBSAMPS {
            for (w, h) in [(160, 96), (101, 75), (33, 17)] {
                for restart in [0, 1] {
                    cases.push((
                        format!("{name} {w}x{h} restart={restart}"),
                        encode(w, h, ss, restart, false),
                    ));
                }
            }
            // (zune-jpeg gets progressive 4:1:1 wrong; 4:4:1 was left out with it, not
            // checked on its own; both are covered by `luma_matches_the_source_picture`)
            if ss != tj::TJSAMP_TJSAMP_411 && ss != tj::TJSAMP_TJSAMP_441 {
                cases.push((format!("{name} progressive"), encode(130, 66, ss, 0, true)));
            }
        }
        for (name, jpeg) in cases {
            let (info, out) = decode(&jpeg);
            let (zw, zh, zout) = zune_i420(&jpeg);
            assert_eq!(
                (info.width as usize, info.height as usize),
                (zw, zh),
                "{name}"
            );
            for (i, (mean, max)) in diff(&out, &zout, zw, zh).into_iter().enumerate() {
                assert!(
                    mean < 0.6 && max <= 8,
                    "{name} plane {i}: mean {mean:.3} max {max}"
                );
            }
        }
    }

    #[test]
    fn luma_matches_the_source_picture() {
        // Independent of any other decoder: luma of the decoded picture against the
        // BT.601 luma of the picture that was compressed (quality 90).
        for (name, ss) in SUBSAMPS {
            for (w, h) in [(160, 96), (101, 75), (33, 17)] {
                let px = picture(w, h);
                for progressive in [false, true] {
                    let (info, out) = decode(&encode(w, h, ss, 0, progressive));
                    let (ew, eh) = (info.width as usize, info.height as usize);
                    let mut sum = 0u64;
                    for y in 0..eh {
                        for x in 0..ew {
                            let p = &px[(y * w + x) * 3..][..3];
                            let l = (299 * u32::from(p[0])
                                + 587 * u32::from(p[1])
                                + 114 * u32::from(p[2])
                                + 500)
                                / 1000;
                            sum += u64::from(out[y * ew + x].abs_diff(l as u8));
                        }
                    }
                    let mean = sum as f64 / (ew * eh) as f64;
                    assert!(
                        mean < 4.0,
                        "{name} {w}x{h} progressive={progressive}: mean luma error {mean:.2}"
                    );
                }
            }
        }
    }

    #[test]
    fn every_subsampling_and_odd_size_gives_the_right_layout() {
        for (name, ss) in SUBSAMPS {
            for (w, h) in [(160, 96), (101, 75), (17, 33), (2, 2)] {
                let (info, out) = decode(&encode(w, h, ss, 0, false));
                let (ew, eh) = (w & !1, h & !1);
                assert_eq!(
                    (info.width as usize, info.height as usize),
                    (ew, eh),
                    "{name} {w}x{h}"
                );
                assert_eq!(out.len(), ew * eh * 3 / 2, "{name} {w}x{h}");
                if ss == tj::TJSAMP_TJSAMP_GRAY {
                    assert!(
                        out[ew * eh..].iter().all(|&b| b == 128),
                        "{name}: chroma is neutral"
                    );
                }
            }
        }
    }

    #[test]
    fn restart_markers_and_dht_repair_on_generated_frames() {
        // libjpeg-turbo writes the standard tables unless asked to optimise, so a frame
        // with its DHT segments cut out must decode to the same picture once repaired.
        for restart in [0, 2] {
            let j = encode(160, 96, tj::TJSAMP_TJSAMP_422, restart, false);
            if restart > 0 {
                assert!(j.windows(2).any(|w| w == [0xFF, 0xDD]), "DRI present");
            }
            let mut stripped = Vec::new();
            let mut i = 2;
            stripped.extend_from_slice(&j[..2]);
            while j[i + 1] != 0xDA {
                let len = 2 + u16::from_be_bytes([j[i + 2], j[i + 3]]) as usize;
                if j[i + 1] != 0xC4 {
                    stripped.extend_from_slice(&j[i..i + len]);
                }
                i += len;
            }
            stripped.extend_from_slice(&j[i..]);
            assert!(!has_huffman_tables(&stripped));
            assert_eq!(decode(&j).1, decode(&stripped).1, "restart {restart}");
        }
    }

    #[test]
    fn damaged_frames_never_panic() {
        // Flip bytes everywhere in headers and entropy data of several kinds of frame:
        // each decode is either a picture of the right size or an error, and the decoder
        // keeps working afterwards.
        let mut d = MjpegDecoder::new();
        let mut out = Vec::new();
        for (name, ss) in SUBSAMPS {
            let j = encode(96, 64, ss, 1, false);
            for k in 0..300usize {
                let mut bad = j.clone();
                let at = 2 + (k * 7919) % (bad.len() - 4);
                bad[at] ^= 0x5A ^ (k as u8);
                if let Ok(info) = d.decode_i420(&bad, &mut out) {
                    assert_eq!(
                        out.len(),
                        (info.width * info.height * 3 / 2) as usize,
                        "{name}"
                    );
                }
            }
            let r = d.decode_i420(&j, &mut out);
            assert!(r.is_ok(), "{name}: {r:?}");
        }
        // Entropy data cut out in the middle (EOI kept): an error or a picture.
        let j = encode(96, 64, tj::TJSAMP_TJSAMP_420, 0, false);
        let mut cut = j[..j.len() / 2].to_vec();
        cut.extend_from_slice(&[0xFF, 0xD9]);
        let _ = d.decode_i420(&cut, &mut out);
        // Garbage with valid SOI/EOI.
        let mut junk = vec![0xFF, 0xD8];
        junk.extend((0..400u32).map(|i| (i * 31 % 251) as u8));
        junk.extend_from_slice(&[0xFF, 0xD9]);
        assert!(d.decode_i420(&junk, &mut out).is_err());
    }

    #[test]
    fn unsupported_pictures_are_refused() {
        let mut d = MjpegDecoder::new();
        let mut out = Vec::new();
        // A picture over the pixel limit: patch the frame header of a small one.
        let mut j = encode(64, 48, tj::TJSAMP_TJSAMP_420, 0, false);
        let sof = j.windows(2).position(|w| w == [0xFF, 0xC0]).unwrap();
        j[sof + 5..sof + 7].copy_from_slice(&5000u16.to_be_bytes());
        j[sof + 7..sof + 9].copy_from_slice(&5000u16.to_be_bytes());
        assert!(matches!(
            d.decode_i420(&j, &mut out),
            Err(JpegError::Unsupported(_))
        ));
        // 1x1: no even-sized picture.
        let j = encode(1, 1, tj::TJSAMP_TJSAMP_444, 0, false);
        assert!(matches!(
            d.decode_i420(&j, &mut out),
            Err(JpegError::Unsupported(_))
        ));
    }

    /// The build has the SIMD routines and this CPU runs them (the `unkvm doctor` line).
    #[test]
    fn simd_is_in_use() {
        if cfg!(any(
            target_arch = "aarch64",
            target_arch = "arm",
            target_arch = "x86_64"
        )) && std::env::var_os("JSIMD_FORCENONE").is_none()
        {
            assert!(simd_enabled(), "libjpeg-turbo runs without SIMD");
            assert!(decoder_description().contains("SIMD on"));
        }
    }

    /// Not a test of correctness: prints decode time per frame. Run with
    /// `cargo test --release decode_timing -- --nocapture`.
    #[test]
    fn decode_timing() {
        for (name, jpeg) in [
            ("720p 4:2:0", P720_420),
            ("720p 4:2:2", P720_422),
            ("1080p 4:2:0", P1080_420),
        ] {
            let mut d = MjpegDecoder::new();
            let mut out = Vec::new();
            d.decode_i420(jpeg, &mut out).unwrap();
            let n = if cfg!(debug_assertions) { 3 } else { 40 };
            let t = Instant::now();
            let (mut dec, mut conv) = (0u64, 0u64);
            for _ in 0..n {
                let i = d.decode_i420(jpeg, &mut out).unwrap();
                dec += u64::from(i.decode_us);
                conv += u64::from(i.convert_us);
            }
            println!(
                "decode {name}: {:.2} ms per frame (decode {:.2}, convert {:.2}) over {n} frames, {} build",
                t.elapsed().as_secs_f64() * 1000.0 / n as f64,
                dec as f64 / n as f64 / 1000.0,
                conv as f64 / n as f64 / 1000.0,
                if cfg!(debug_assertions) { "debug" } else { "release" }
            );
        }
    }
}
