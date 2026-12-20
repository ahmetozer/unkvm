// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Ahmet OZER

//! Static libvpx (VP8 encoder only) behind a tiny C shim (shim.c), with a
//! safe Rust wrapper. libvpx is BSD-3-Clause with Google's VP8 patent grant
//! (LICENSE and PATENTS in the libvpx source).

use std::ffi::{c_char, c_int, c_void, CStr};

#[repr(C)]
struct Ukvp8 {
    _p: [u8; 0],
}

#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct Params {
    pub width: u32,
    pub height: u32,
    /// Nominal frame rate, for the keyframe size cap.
    pub fps: u32,
    pub kbps: u32,
    pub threads: u32,
    /// libvpx `VP8E_SET_CPUUSED`, -16..16. Negative: that speed, fixed.
    /// Positive: libvpx adapts the speed to the measured encode time.
    pub cpu_used: i32,
    /// `VP8E_SET_SCREEN_CONTENT_MODE`: 0 off, 1 on, 2 on with aggressive rate control.
    pub screen_content: u32,
    /// Keyframe interval in frames, 0 = only when asked for.
    pub kf_max_dist: u32,
    /// Drop frames when the rate buffer falls below this percentage (0 = never).
    pub drop_frame_thresh: u32,
    /// Compute PSNR (slower; benchmarks only).
    pub psnr: u32,
    /// Highest quantizer rate control may use, 1..=63; 0 = 56 (libwebrtc's value).
    pub max_quantizer: u32,
}

type Sink = extern "C" fn(*mut c_void, *const u8, usize, c_int);

extern "C" {
    fn ukvp8_version() -> *const c_char;
    fn ukvp8_build_config() -> *const c_char;
    fn ukvp8_open(p: *const Params, err: *mut *const c_char) -> *mut Ukvp8;
    fn ukvp8_error(e: *mut Ukvp8) -> *const c_char;
    fn ukvp8_set_kbps(e: *mut Ukvp8, kbps: u32) -> c_int;
    #[allow(clippy::too_many_arguments)]
    fn ukvp8_encode(
        e: *mut Ukvp8,
        y: *const u8,
        ys: c_int,
        u: *const u8,
        us: c_int,
        v: *const u8,
        vs: c_int,
        pts: i64,
        duration: u32,
        force_key: c_int,
        sink: Sink,
        opaque: *mut c_void,
        psnr: *mut f64,
    ) -> c_int;
    fn ukvp8_close(e: *mut Ukvp8);
}

fn cstr(p: *const c_char) -> String {
    if p.is_null() {
        return String::new();
    }
    // SAFETY: libvpx returns NUL-terminated static or context-owned strings.
    unsafe { CStr::from_ptr(p) }.to_string_lossy().into_owned()
}

/// libvpx version string, e.g. "v1.17.0".
pub fn version() -> String {
    // SAFETY: static string.
    cstr(unsafe { ukvp8_version() })
}

/// The configure line libvpx was built with.
pub fn build_config() -> String {
    // SAFETY: static string.
    cstr(unsafe { ukvp8_build_config() })
}

/// One encoded VP8 frame.
#[derive(Debug, Clone)]
pub struct Packet {
    pub data: Vec<u8>,
    pub key: bool,
}

pub struct Vp8Encoder {
    raw: *mut Ukvp8,
    params: Params,
}

// SAFETY: the libvpx context is only used through &mut self.
unsafe impl Send for Vp8Encoder {}

extern "C" fn sink(opaque: *mut c_void, data: *const u8, len: usize, key: c_int) {
    // SAFETY: opaque is the &mut Vec<Packet> passed to ukvp8_encode; data/len
    // is a libvpx packet buffer valid for this call.
    let out = unsafe { &mut *(opaque as *mut Vec<Packet>) };
    let d = unsafe { std::slice::from_raw_parts(data, len) };
    out.push(Packet {
        data: d.to_vec(),
        key: key != 0,
    });
}

impl Vp8Encoder {
    pub fn new(p: Params) -> Result<Self, String> {
        if p.width == 0
            || p.height == 0
            || !p.width.is_multiple_of(2)
            || !p.height.is_multiple_of(2)
        {
            return Err(format!("bad size {}x{}", p.width, p.height));
        }
        let mut err: *const c_char = std::ptr::null();
        // SAFETY: p is a valid repr(C) struct; err receives a static string.
        let raw = unsafe { ukvp8_open(&p, &mut err) };
        if raw.is_null() {
            return Err(cstr(err));
        }
        Ok(Self { raw, params: p })
    }

    pub fn params(&self) -> &Params {
        &self.params
    }

    /// Change the target bitrate in place (no keyframe).
    pub fn set_kbps(&mut self, kbps: u32) -> Result<(), String> {
        // SAFETY: raw is open.
        if unsafe { ukvp8_set_kbps(self.raw, kbps) } != 0 {
            return Err(self.error());
        }
        self.params.kbps = kbps;
        Ok(())
    }

    fn error(&self) -> String {
        // SAFETY: raw is open.
        cstr(unsafe { ukvp8_error(self.raw) })
    }

    /// Encode one I420 picture (`y`, `u`, `v` planes with strides). `pts` and
    /// `duration` in 1/90000 s. Returns the frame packets (empty if libvpx
    /// dropped the frame) and the PSNR if enabled.
    #[allow(clippy::too_many_arguments)]
    pub fn encode(
        &mut self,
        y: &[u8],
        ys: usize,
        u: &[u8],
        us: usize,
        v: &[u8],
        vs: usize,
        pts: i64,
        duration: u32,
        force_key: bool,
    ) -> Result<(Vec<Packet>, Option<f64>), String> {
        let (w, h) = (self.params.width as usize, self.params.height as usize);
        let (cw, ch) = (w.div_ceil(2), h.div_ceil(2));
        if ys < w || us < cw || vs < cw {
            return Err("stride smaller than width".into());
        }
        if y.len() < ys * (h - 1) + w
            || u.len() < us * (ch - 1) + cw
            || v.len() < vs * (ch - 1) + cw
        {
            return Err("plane too short".into());
        }
        let mut out: Vec<Packet> = Vec::new();
        let mut psnr = f64::NAN;
        // SAFETY: planes were checked to cover w x h at the given strides;
        // libvpx only reads them during the call. out outlives the call.
        let rc = unsafe {
            ukvp8_encode(
                self.raw,
                y.as_ptr(),
                ys as c_int,
                u.as_ptr(),
                us as c_int,
                v.as_ptr(),
                vs as c_int,
                pts,
                duration,
                force_key as c_int,
                sink,
                &mut out as *mut Vec<Packet> as *mut c_void,
                &mut psnr,
            )
        };
        if rc != 0 {
            return Err(self.error());
        }
        Ok((out, (!psnr.is_nan()).then_some(psnr)))
    }
}

impl Drop for Vp8Encoder {
    fn drop(&mut self) {
        // SAFETY: raw came from ukvp8_open and is closed once.
        unsafe { ukvp8_close(self.raw) }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn params(w: u32, h: u32) -> Params {
        Params {
            width: w,
            height: h,
            fps: 30,
            kbps: 1000,
            threads: 2,
            cpu_used: -12,
            screen_content: 1,
            kf_max_dist: 0,
            drop_frame_thresh: 0,
            psnr: 0,
            max_quantizer: 0,
        }
    }

    #[test]
    fn encodes_key_then_delta_then_forced_key() {
        let (w, h) = (320usize, 240usize);
        let mut e = Vp8Encoder::new(params(w as u32, h as u32)).unwrap();
        let mut y = vec![0u8; w * h];
        let u = vec![128u8; w * h / 4];
        let v = vec![128u8; w * h / 4];
        let mut keys = Vec::new();
        for i in 0..5 {
            for (n, p) in y.iter_mut().enumerate() {
                *p = ((n + i * 7) % 251) as u8;
            }
            let (pk, _) = e
                .encode(&y, w, &u, w / 2, &v, w / 2, i as i64 * 3000, 3000, i == 3)
                .unwrap();
            assert_eq!(pk.len(), 1);
            // VP8 frame tag: bit 0 of the first byte is 0 for a keyframe.
            assert_eq!(pk[0].data[0] & 1 == 0, pk[0].key);
            keys.push(pk[0].key);
        }
        assert_eq!(keys, [true, false, false, true, false]);
        e.set_kbps(500).unwrap();
        assert!(version().starts_with("v1."));
    }
}
