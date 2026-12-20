// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Ahmet OZER

//! libopus (vendored by `opusic-sys`, linked statically) behind two small
//! safe types.

use opusic_sys as sys;
use std::ffi::CStr;

/// Largest Opus packet we produce (the RFC's limit for one frame is 1275).
pub const MAX_PACKET: usize = 1500;

fn err(code: i32) -> String {
    // SAFETY: opus_strerror returns a static C string for any code.
    unsafe { CStr::from_ptr(sys::opus_strerror(code)) }
        .to_string_lossy()
        .into_owned()
}

pub fn version() -> String {
    // SAFETY: a static C string.
    unsafe { CStr::from_ptr(sys::opus_get_version_string()) }
        .to_string_lossy()
        .into_owned()
}

pub struct Encoder {
    st: *mut sys::OpusEncoder,
    channels: usize,
}

// SAFETY: the encoder state is only used through `&mut self`.
unsafe impl Send for Encoder {}

impl Encoder {
    /// A 48 kHz encoder for general audio in the restricted low-delay
    /// application: CELT only, 2.5 ms look-ahead, and none of the speech/music
    /// analysis the "audio" application runs on every frame (the larger part
    /// of its CPU time). Constrained VBR at `bitrate_kbps`.
    pub fn new(channels: u32, bitrate_kbps: u32, complexity: u32) -> Result<Self, String> {
        let mut e = 0;
        // SAFETY: plain constructor; the result is checked.
        let st = unsafe {
            sys::opus_encoder_create(
                48_000,
                channels as i32,
                sys::OPUS_APPLICATION_RESTRICTED_LOWDELAY,
                &mut e,
            )
        };
        if st.is_null() || e != sys::OPUS_OK {
            return Err(format!("opus_encoder_create: {}", err(e)));
        }
        let enc = Self {
            st,
            channels: channels as usize,
        };
        enc.ctl(
            sys::OPUS_SET_BITRATE_REQUEST,
            (bitrate_kbps.clamp(6, 510) * 1000) as i32,
        )?;
        enc.ctl(sys::OPUS_SET_COMPLEXITY_REQUEST, complexity.min(10) as i32)?;
        enc.ctl(sys::OPUS_SET_VBR_REQUEST, 1)?;
        enc.ctl(sys::OPUS_SET_VBR_CONSTRAINT_REQUEST, 1)?;
        enc.ctl(sys::OPUS_SET_SIGNAL_REQUEST, sys::OPUS_SIGNAL_MUSIC)?;
        Ok(enc)
    }

    fn ctl(&self, req: i32, v: i32) -> Result<(), String> {
        // SAFETY: setters taking one opus_int32.
        let r = unsafe { sys::opus_encoder_ctl(self.st, req, v) };
        if r != sys::OPUS_OK {
            return Err(format!("opus_encoder_ctl({req}): {}", err(r)));
        }
        Ok(())
    }

    /// Algorithmic delay, in 48 kHz samples.
    pub fn lookahead(&self) -> u32 {
        let mut v: i32 = 0;
        // SAFETY: the getter takes a pointer to opus_int32.
        unsafe { sys::opus_encoder_ctl(self.st, sys::OPUS_GET_LOOKAHEAD_REQUEST, &mut v) };
        v.max(0) as u32
    }

    /// Encode one frame (`pcm.len() / channels` samples per channel, a valid
    /// Opus frame size) into `out`; returns the packet length.
    pub fn encode(&mut self, pcm: &[i16], out: &mut [u8]) -> Result<usize, String> {
        let frame = pcm.len() / self.channels;
        // SAFETY: `pcm` holds `frame * channels` samples, `out` is writable for its length.
        let n = unsafe {
            sys::opus_encode(
                self.st,
                pcm.as_ptr(),
                frame as i32,
                out.as_mut_ptr(),
                out.len() as i32,
            )
        };
        if n < 0 {
            return Err(format!("opus_encode: {}", err(n)));
        }
        Ok(n as usize)
    }
}

impl Drop for Encoder {
    fn drop(&mut self) {
        // SAFETY: created by opus_encoder_create, destroyed once.
        unsafe { sys::opus_encoder_destroy(self.st) }
    }
}

/// For `audio-decode`, the microphone (`crate::mic`) and the tests.
pub struct Decoder {
    st: *mut sys::OpusDecoder,
    channels: usize,
}

// SAFETY: only used through `&mut self`.
unsafe impl Send for Decoder {}

impl Decoder {
    pub fn new(channels: u32) -> Result<Self, String> {
        let mut e = 0;
        // SAFETY: plain constructor; the result is checked.
        let st = unsafe { sys::opus_decoder_create(48_000, channels as i32, &mut e) };
        if st.is_null() || e != sys::OPUS_OK {
            return Err(format!("opus_decoder_create: {}", err(e)));
        }
        Ok(Self {
            st,
            channels: channels as usize,
        })
    }

    /// Decode one packet, appending the samples to `out`; returns samples per channel.
    pub fn decode(&mut self, packet: &[u8], out: &mut Vec<i16>) -> Result<usize, String> {
        let max = 5760; // 120 ms
        let at = out.len();
        out.resize(at + max * self.channels, 0);
        // SAFETY: `out[at..]` has room for `max` samples per channel.
        let n = unsafe {
            sys::opus_decode(
                self.st,
                packet.as_ptr(),
                packet.len() as i32,
                out[at..].as_mut_ptr(),
                max as i32,
                0,
            )
        };
        if n < 0 {
            out.truncate(at);
            return Err(format!("opus_decode: {}", err(n)));
        }
        out.truncate(at + n as usize * self.channels);
        Ok(n as usize)
    }

    /// Packet loss concealment: append `samples` (per channel, a multiple of 2.5 ms = 120)
    /// made up from the decoder's state, for packets that never came.
    pub fn conceal(&mut self, samples: usize, out: &mut Vec<i16>) -> Result<usize, String> {
        let at = out.len();
        out.resize(at + samples * self.channels, 0);
        // SAFETY: a null packet asks for concealment; `out[at..]` has room for `samples`.
        let n = unsafe {
            sys::opus_decode(
                self.st,
                std::ptr::null(),
                0,
                out[at..].as_mut_ptr(),
                samples as i32,
                0,
            )
        };
        if n < 0 {
            out.truncate(at);
            return Err(format!("opus_decode (concealment): {}", err(n)));
        }
        out.truncate(at + n as usize * self.channels);
        Ok(n as usize)
    }
}

impl Drop for Decoder {
    fn drop(&mut self) {
        // SAFETY: created by opus_decoder_create, destroyed once.
        unsafe { sys::opus_decoder_destroy(self.st) }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_tone_survives_encode_and_decode() {
        let mut enc = Encoder::new(2, 64, 5).unwrap();
        let mut dec = Decoder::new(2).unwrap();
        assert!(version().contains("libopus"), "{}", version());
        // Restricted low delay: 2.5 ms look-ahead (120 samples).
        assert_eq!(enc.lookahead(), 120);
        let rate = 48_000u64;
        let mut input = Vec::new();
        let mut output = Vec::new();
        let mut buf = [0u8; MAX_PACKET];
        let mut bytes = 0;
        for f in 0..50u64 {
            let pcm: Vec<i16> = (0..960u64)
                .flat_map(|i| {
                    let t = (f * 960 + i) as f64 / rate as f64;
                    let v = (0.3 * (std::f64::consts::TAU * 440.0 * t).sin() * 32767.0) as i16;
                    [v, v]
                })
                .collect();
            let n = enc.encode(&pcm, &mut buf).unwrap();
            bytes += n;
            assert_eq!(dec.decode(&buf[..n], &mut output).unwrap(), 960);
            input.extend(pcm);
        }
        // About 64 kbit/s over one second.
        assert!((6000..10000).contains(&bytes), "{bytes} bytes");
        // Compare after the codec delay: the decoded tone matches the input.
        let lag = 120 * 2;
        let (mut num, mut den) = (0f64, 0f64);
        for i in 9600..input.len() - lag {
            let d = f64::from(output[i + lag]) - f64::from(input[i]);
            num += d * d;
            den += f64::from(input[i]) * f64::from(input[i]);
        }
        let snr = 10.0 * (den / num).log10();
        assert!(snr > 15.0, "SNR {snr:.1} dB");
    }

    #[test]
    fn silence_costs_almost_nothing() {
        let mut enc = Encoder::new(2, 64, 5).unwrap();
        let mut buf = [0u8; MAX_PACKET];
        let pcm = vec![0i16; 1920];
        let mut last = 0;
        for _ in 0..10 {
            last = enc.encode(&pcm, &mut buf).unwrap();
        }
        assert!(last <= 10, "{last} bytes for digital silence");
    }
}
