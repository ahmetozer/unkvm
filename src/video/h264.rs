// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Ahmet OZER

//! H.264 level choice and the sequence parameter set (SPS) of a stream.
//!
//! The level in the SPS (`level_idc`) tells a decoder the largest frame size,
//! macroblock rate and bitrate to expect. Browsers offer
//! `profile-level-id=42e01f` (Constrained Baseline, level 3.1); a stream above
//! the offered level is outside the negotiated format, which some decoders
//! (iOS VideoToolbox among the suspects) may treat more strictly than others.
//! So the encoder aims for the lowest level that fits the stream:
//! [`choose_level`] from frame size, frame rate and bitrate (ITU-T H.264
//! Table A-1). The hardware encoder is by default asked for ustreamer's 4.0
//! (asking the Pi's for 3.1 at 720p stopped it from streaming; see
//! [`super::m2m`]) and the label is fixed up afterwards.
//!
//! [`LevelGuard`] then reads the level the encoder actually wrote. When it is
//! higher than aimed at and the SPS shows the stream fits the lower level, it
//! rewrites `level_idc` in every SPS. That is safe because of where the byte
//! sits: the SPS starts with `profile_idc` u(8), six constraint flags and two
//! reserved bits u(8), then `level_idc` u(8), all fixed-length and before the
//! first Exp-Golomb field, so `level_idc` is always the third byte after the
//! NAL header. An emulation prevention byte (0x03) is only inserted after two
//! zero bytes; `profile_idc` is never zero, so none can come before
//! `level_idc`, and since neither the old nor the new value is zero or below 4
//! the rewrite can neither need one nor remove the reason for one. The decoding
//! process does not depend on `level_idc` itself, only on what it permits
//! (frame size, DPB size, rates, HRD buffer sizes), which the guard checks
//! first; it refuses when the SPS carries HRD parameters.

use std::fmt;

/// Lowest level ever chosen (avoids level 1b, which Baseline encodes as
/// `level_idc` 11 with `constraint_set3_flag`).
const MIN_LEVEL: u8 = 20;

/// One row of ITU-T H.264 Table A-1.
#[derive(Debug, Clone, Copy)]
pub struct Limits {
    pub level_idc: u8,
    /// Macroblocks per second.
    pub max_mbps: u64,
    /// Macroblocks per frame.
    pub max_fs: u64,
    /// Video bit rate, kbit/s (VCL, `cpbBrVclFactor` 1000 for Baseline).
    pub max_br_kbps: u64,
    /// Decoded picture buffer, macroblocks.
    pub max_dpb_mbs: u64,
}

const fn l(
    level_idc: u8,
    max_mbps: u64,
    max_fs: u64,
    max_br_kbps: u64,
    max_dpb_mbs: u64,
) -> Limits {
    Limits {
        level_idc,
        max_mbps,
        max_fs,
        max_br_kbps,
        max_dpb_mbs,
    }
}

/// Table A-1 (level 1b left out).
pub const LEVELS: [Limits; 16] = [
    l(10, 1_485, 99, 64, 396),
    l(11, 3_000, 396, 192, 900),
    l(12, 6_000, 396, 384, 2_376),
    l(13, 11_880, 396, 768, 2_376),
    l(20, 11_880, 396, 2_000, 2_376),
    l(21, 19_800, 792, 4_000, 4_752),
    l(22, 20_250, 1_620, 4_000, 8_100),
    l(30, 40_500, 1_620, 10_000, 8_100),
    l(31, 108_000, 3_600, 14_000, 18_000),
    l(32, 216_000, 5_120, 20_000, 20_480),
    l(40, 245_760, 8_192, 20_000, 32_768),
    l(41, 245_760, 8_192, 50_000, 32_768),
    l(42, 522_240, 8_704, 50_000, 34_816),
    l(50, 589_824, 22_080, 135_000, 110_400),
    l(51, 983_040, 36_864, 240_000, 184_320),
    l(52, 2_073_600, 36_864, 240_000, 184_320),
];

pub fn limits(level_idc: u8) -> Option<&'static Limits> {
    LEVELS.iter().find(|l| l.level_idc == level_idc)
}

/// "3.1" for 31.
pub struct Name(pub u8);
impl fmt::Display for Name {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}.{}", self.0 / 10, self.0 % 10)
    }
}

/// `"3.1"` or `"31"` to 31; `None` for anything not in Table A-1.
pub fn parse_level(s: &str) -> Option<u8> {
    let s = s.trim();
    let idc = match s.split_once('.') {
        Some((a, b)) => a
            .parse::<u8>()
            .ok()?
            .checked_mul(10)?
            .checked_add(b.parse().ok()?)?,
        None => s.parse().ok()?,
    };
    limits(idc).map(|l| l.level_idc)
}

/// Whether a stream of `w_mbs` x `h_mbs` macroblocks at `fps` and `kbps`
/// with `refs` reference frames stays within `lim`.
pub fn fits(lim: &Limits, w_mbs: u64, h_mbs: u64, fps: u32, kbps: u32, refs: u64) -> bool {
    let fs = w_mbs * h_mbs;
    fs <= lim.max_fs
        // Neither side may exceed sqrt(8 * MaxFS) (A.3.1 f, g).
        && w_mbs * w_mbs <= 8 * lim.max_fs
        && h_mbs * h_mbs <= 8 * lim.max_fs
        && fs * u64::from(fps.max(1)) <= lim.max_mbps
        && u64::from(kbps) <= lim.max_br_kbps
        && refs <= (lim.max_dpb_mbs / fs.max(1)).min(16)
}

/// Lowest level (2.0 or above) for `width` x `height` at `fps` and `kbps`
/// with one reference frame; 5.2 when nothing fits.
pub fn choose_level(width: u32, height: u32, fps: u32, kbps: u32) -> u8 {
    let (w, h) = (
        u64::from(width.div_ceil(16)),
        u64::from(height.div_ceil(16)),
    );
    LEVELS
        .iter()
        .filter(|l| l.level_idc >= MIN_LEVEL)
        .find(|l| fits(l, w, h, fps, kbps, 1))
        .map_or(52, |l| l.level_idc)
}

/// `enum v4l2_mpeg_video_h264_level` value for a `level_idc`.
pub fn v4l2_level(level_idc: u8) -> Option<i32> {
    Some(match level_idc {
        10 => 0,
        11 => 2,
        12 => 3,
        13 => 4,
        20 => 5,
        21 => 6,
        22 => 7,
        30 => 8,
        31 => 9,
        32 => 10,
        40 => 11,
        41 => 12,
        42 => 13,
        50 => 14,
        51 => 15,
        52 => 16,
        _ => return None,
    })
}

/// What the configuration asks for (`video.h264_level`).
///
/// The software encoder is always asked for the level aimed at. The hardware
/// encoder (`bcm2835-codec`) refused to start streaming on a Pi Zero 2 W when
/// asked for 3.1 at 720p, so it is asked for less by default; see
/// [`super::m2m`] for what each choice requests from it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LevelChoice {
    /// Aim for [`choose_level`] (size, frame rate, bitrate). The hardware
    /// encoder is asked for ustreamer's level (4.0 up to 1080p) and the SPS
    /// is relabelled to the aimed-for level when the stream fits it.
    Auto,
    /// Like `Auto`, but the hardware encoder is asked for the computed level
    /// too (for the frame rate it is told), with a fallback to `Auto`'s
    /// request when it refuses to start.
    Lowest,
    /// Leave the encoder's own choice (the hardware encoder's default is 4.0)
    /// and do not touch the SPS.
    Encoder,
    /// This level, asked from either encoder (the hardware one falls back to
    /// `Auto`'s request when it refuses to start).
    Fixed(u8),
}

impl fmt::Display for LevelChoice {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Auto => f.write_str("auto"),
            Self::Lowest => f.write_str("lowest"),
            Self::Encoder => f.write_str("encoder"),
            Self::Fixed(l) => Name(*l).fmt(f),
        }
    }
}

impl LevelChoice {
    /// `"auto"`, `"lowest"`, `"encoder"` or a level such as `"3.1"`.
    pub fn parse(s: &str) -> anyhow::Result<Self> {
        match s.trim() {
            "" | "auto" => Ok(Self::Auto),
            "lowest" => Ok(Self::Lowest),
            "encoder" => Ok(Self::Encoder),
            v => parse_level(v).map(Self::Fixed).ok_or_else(|| {
                anyhow::anyhow!(
                    "video.h264_level: {v:?} is not auto, lowest, encoder or an H.264 level such as 3.1"
                )
            }),
        }
    }

    /// The level to aim for (and to label the stream with when it fits),
    /// `None` for [`LevelChoice::Encoder`].
    pub fn wanted(self, width: u32, height: u32, fps: u32, kbps: u32) -> Option<u8> {
        match self {
            Self::Auto | Self::Lowest => Some(choose_level(width, height, fps, kbps)),
            Self::Encoder => None,
            Self::Fixed(l) => Some(l),
        }
    }
}

/// The fields of an SPS that the level depends on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Sps {
    pub profile_idc: u8,
    pub constraint_flags: u8,
    pub level_idc: u8,
    /// `None` when the profile has fields this parser does not read (High
    /// profiles) or the SPS is cut short.
    pub detail: Option<SpsDetail>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpsDetail {
    pub max_num_ref_frames: u64,
    pub width_mbs: u64,
    pub height_mbs: u64,
    pub vui: bool,
    /// NAL or VCL HRD parameters (buffer sizes that depend on the level).
    pub hrd: bool,
    /// `max_dec_frame_buffering` of the VUI bitstream restriction, if any.
    pub max_dec_frame_buffering: Option<u64>,
    /// The frame rate the VUI timing info declares when it sets
    /// `fixed_frame_rate_flag` (`time_scale / (2 * num_units_in_tick)`,
    /// rounded up); `None` without timing info or without that flag.
    pub vui_fps: Option<u32>,
}

/// NAL units of an Annex-B access unit: (start of the NAL header, end).
fn nals(au: &[u8]) -> Vec<(usize, usize)> {
    let mut starts = Vec::new();
    let mut i = 0;
    while i + 3 <= au.len() {
        if au[i] == 0 && au[i + 1] == 0 && au[i + 2] == 1 {
            starts.push(i + 3);
            i += 3;
        } else {
            i += 1;
        }
    }
    let mut out = Vec::with_capacity(starts.len());
    for (k, &s) in starts.iter().enumerate() {
        let mut e = starts.get(k + 1).map_or(au.len(), |n| n - 3);
        // A four-byte start code leaves a zero byte behind the previous NAL.
        while e > s && au[e - 1] == 0 && k + 1 < starts.len() {
            e -= 1;
        }
        out.push((s, e));
    }
    out
}

/// Offsets of the NAL headers of every SPS in `au`.
fn sps_offsets(au: &[u8]) -> Vec<(usize, usize)> {
    nals(au)
        .into_iter()
        .filter(|&(s, e)| e > s && au[s] & 0x1f == 7)
        .collect()
}

/// Remove emulation prevention bytes.
fn rbsp(nal: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(nal.len());
    let mut zeros = 0;
    for &b in nal {
        if zeros >= 2 && b == 3 {
            zeros = 0;
            continue;
        }
        zeros = if b == 0 { zeros + 1 } else { 0 };
        out.push(b);
    }
    out
}

struct Bits<'a> {
    d: &'a [u8],
    pos: usize,
}

impl Bits<'_> {
    fn bit(&mut self) -> Option<u64> {
        let b = *self.d.get(self.pos / 8)?;
        let v = (b >> (7 - self.pos % 8)) & 1;
        self.pos += 1;
        Some(u64::from(v))
    }
    fn bits(&mut self, n: u32) -> Option<u64> {
        let mut v = 0;
        for _ in 0..n {
            v = (v << 1) | self.bit()?;
        }
        Some(v)
    }
    fn ue(&mut self) -> Option<u64> {
        let mut zeros = 0;
        while self.bit()? == 0 {
            zeros += 1;
            if zeros > 31 {
                return None;
            }
        }
        Some((1u64 << zeros) - 1 + self.bits(zeros)?)
    }
    fn se(&mut self) -> Option<i64> {
        let k = self.ue()? as i64;
        Some(if k % 2 == 1 { (k + 1) / 2 } else { -(k / 2) })
    }
}

/// HRD parameters (E.1.2), skipped.
fn skip_hrd(b: &mut Bits) -> Option<()> {
    let cpb_cnt = b.ue()? + 1;
    b.bits(8)?; // bit_rate_scale, cpb_size_scale
    for _ in 0..cpb_cnt.min(32) {
        b.ue()?;
        b.ue()?;
        b.bit()?;
    }
    b.bits(20)?;
    Some(())
}

/// What [`vui`] reads.
struct Vui {
    hrd: bool,
    max_dec_frame_buffering: Option<u64>,
    fixed_fps: Option<u32>,
}

/// VUI (E.1.1): whether HRD parameters are present, `max_dec_frame_buffering`
/// and a fixed frame rate.
fn vui(b: &mut Bits) -> Option<Vui> {
    // aspect_ratio_info_present, aspect_ratio_idc 255 = Extended_SAR
    if b.bit()? == 1 && b.bits(8)? == 255 {
        b.bits(32)?; // sar width, height
    }
    if b.bit()? == 1 {
        b.bit()?; // overscan_appropriate
    }
    if b.bit()? == 1 {
        b.bits(4)?; // video_format, full_range
        if b.bit()? == 1 {
            b.bits(24)?;
        }
    }
    if b.bit()? == 1 {
        b.ue()?;
        b.ue()?;
    }
    let mut fixed_fps = None;
    if b.bit()? == 1 {
        let units = b.bits(32)?;
        let scale = b.bits(32)?;
        if b.bit()? == 1 && units > 0 {
            fixed_fps = u32::try_from(scale.div_ceil(2 * units)).ok();
        }
    }
    let nal_hrd = b.bit()? == 1;
    if nal_hrd {
        skip_hrd(b)?;
    }
    let vcl_hrd = b.bit()? == 1;
    if vcl_hrd {
        skip_hrd(b)?;
    }
    if nal_hrd || vcl_hrd {
        b.bit()?; // low_delay_hrd
    }
    b.bit()?; // pic_struct_present
    let mut max_dec = None;
    if b.bit()? == 1 {
        b.bit()?;
        for _ in 0..4 {
            b.ue()?;
        }
        b.ue()?; // max_num_reorder_frames
        max_dec = Some(b.ue()?);
    }
    Some(Vui {
        hrd: nal_hrd || vcl_hrd,
        max_dec_frame_buffering: max_dec,
        fixed_fps,
    })
}

fn detail(r: &[u8]) -> Option<SpsDetail> {
    let mut b = Bits { d: r, pos: 32 };
    b.ue()?; // seq_parameter_set_id
    b.ue()?; // log2_max_frame_num_minus4
    match b.ue()? {
        0 => {
            b.ue()?;
        }
        1 => {
            b.bit()?;
            b.se()?;
            b.se()?;
            let n = b.ue()?;
            for _ in 0..n.min(256) {
                b.se()?;
            }
        }
        _ => {}
    }
    let max_num_ref_frames = b.ue()?;
    b.bit()?; // gaps_in_frame_num_value_allowed
    let width_mbs = b.ue()? + 1;
    let map_units = b.ue()? + 1;
    let frame_mbs_only = b.bit()?;
    if frame_mbs_only == 0 {
        b.bit()?;
    }
    b.bit()?; // direct_8x8_inference
    if b.bit()? == 1 {
        for _ in 0..4 {
            b.ue()?;
        }
    }
    let has_vui = b.bit()? == 1;
    let v = if has_vui {
        vui(&mut b)?
    } else {
        Vui {
            hrd: false,
            max_dec_frame_buffering: None,
            fixed_fps: None,
        }
    };
    Some(SpsDetail {
        max_num_ref_frames,
        width_mbs,
        height_mbs: map_units * (2 - frame_mbs_only),
        vui: has_vui,
        hrd: v.hrd,
        max_dec_frame_buffering: v.max_dec_frame_buffering,
        vui_fps: v.fixed_fps,
    })
}

/// Parse one SPS NAL unit (header byte included).
pub fn parse_sps(nal: &[u8]) -> Option<Sps> {
    if nal.len() < 4 || nal[0] & 0x1f != 7 {
        return None;
    }
    let r = rbsp(nal);
    let profile_idc = r[1];
    // Profiles whose SPS has chroma and scaling fields this parser does not read.
    let simple = matches!(profile_idc, 66 | 77 | 88);
    Some(Sps {
        profile_idc,
        constraint_flags: r[2],
        level_idc: r[3],
        detail: if simple { detail(&r) } else { None },
    })
}

/// The first SPS of an Annex-B access unit.
pub fn find_sps(au: &[u8]) -> Option<Sps> {
    sps_offsets(au)
        .into_iter()
        .find_map(|(s, e)| parse_sps(&au[s..e]))
}

/// Why the SPS's `level_idc` may not be lowered to `to` at `fps` / `kbps`;
/// `None` = it may. `fps` is the rate the stream really has (the caller's
/// highest estimate); a fixed frame rate declared in the SPS's VUI counts
/// too when it is higher, so the label never contradicts the stream's own
/// timing info.
pub fn rewrite_refusal(sps: &Sps, to: u8, fps: u32, kbps: u32) -> Option<String> {
    let lim = limits(to)?;
    if sps.profile_idc == 0 {
        return Some("profile_idc 0".into());
    }
    let Some(d) = &sps.detail else {
        return Some(format!("profile {} not parsed", sps.profile_idc));
    };
    if d.hrd {
        return Some("the SPS has HRD parameters".into());
    }
    let refs = d
        .max_dec_frame_buffering
        .unwrap_or(0)
        .max(d.max_num_ref_frames);
    let fps = fps.max(d.vui_fps.unwrap_or(0));
    if !fits(lim, d.width_mbs, d.height_mbs, fps, kbps, refs) {
        return Some(format!(
            "{}x{} macroblocks at {fps} fps, {kbps} kbit/s, {refs} reference frame(s) do not fit level {}",
            d.width_mbs,
            d.height_mbs,
            Name(to)
        ));
    }
    None
}

/// Set `level_idc` of every SPS in `au` to `to` (see the module comment for
/// why the byte can be replaced in place). Returns how many were changed.
pub fn rewrite_level(au: &mut [u8], to: u8) -> usize {
    assert!(
        to >= 4,
        "a level_idc below 4 could create an emulation prevention need"
    );
    let mut n = 0;
    for (s, e) in sps_offsets(au) {
        // Header, profile_idc (never 0), constraint byte, level_idc.
        if e - s >= 4 && au[s + 1] != 0 && au[s + 3] != to {
            au[s + 3] = to;
            n += 1;
        }
    }
    n
}

/// Watches an encoder's keyframes: logs the level it wrote, and lowers
/// `level_idc` to the wanted level when that is safe. One per encoder
/// configuration; call [`LevelGuard::reset`] when it is reconfigured.
#[derive(Debug)]
pub struct LevelGuard {
    who: &'static str,
    wanted: Option<u8>,
    fps: u32,
    kbps: u32,
    /// Stream level and decision last logged.
    logged: Option<(u8, bool)>,
    /// SPS rewritten so far.
    pub rewritten: u64,
}

impl LevelGuard {
    pub fn new(who: &'static str) -> Self {
        Self {
            who,
            wanted: None,
            fps: 30,
            kbps: 0,
            logged: None,
            rewritten: 0,
        }
    }

    /// The encoder was (re)configured for this level, frame rate and bitrate.
    pub fn reset(&mut self, wanted: Option<u8>, fps: u32, kbps: u32) {
        self.wanted = wanted;
        self.fps = fps;
        self.kbps = kbps;
        self.logged = None;
    }

    /// The stream turned out faster than the rate given to [`Self::reset`]
    /// (measured): check the next keyframes against this rate.
    pub fn set_fps(&mut self, fps: u32) {
        self.fps = fps;
    }

    pub fn fps(&self) -> u32 {
        self.fps
    }

    /// Look at one encoded access unit; may change `level_idc` in place.
    pub fn apply(&mut self, au: &mut [u8]) {
        let Some(sps) = find_sps(au) else {
            return;
        };
        let level = sps.level_idc;
        let Some(want) = self.wanted.filter(|w| level > *w) else {
            if self.logged != Some((level, false)) {
                self.logged = Some((level, false));
                tracing::info!(
                    "{}: H.264 stream level {} (profile_idc {}, constraint flags {:#04x}{}){}",
                    self.who,
                    Name(level),
                    sps.profile_idc,
                    sps.constraint_flags,
                    vui_rate(&sps),
                    self.wanted
                        .map(|w| format!(", aimed at {}", Name(w)))
                        .unwrap_or_default()
                );
            }
            return;
        };
        match rewrite_refusal(&sps, want, self.fps, self.kbps) {
            None => {
                self.rewritten += rewrite_level(au, want) as u64;
                if self.logged != Some((level, true)) {
                    self.logged = Some((level, true));
                    tracing::info!(
                        "{}: encoder wrote H.264 level {}, aimed at {}; SPS rewritten to {} \
                         (the stream fits it at {} fps{})",
                        self.who,
                        Name(level),
                        Name(want),
                        Name(want),
                        self.fps,
                        vui_rate(&sps)
                    );
                }
            }
            Some(why) => {
                if self.logged != Some((level, false)) {
                    self.logged = Some((level, false));
                    tracing::info!(
                        "{}: encoder wrote H.264 level {}, aimed at {}; SPS left as is: {why}",
                        self.who,
                        Name(level),
                        Name(want)
                    );
                }
            }
        }
    }
}

/// ", VUI fixed rate 60 fps" when the SPS declares one.
fn vui_rate(sps: &Sps) -> String {
    match sps.detail.as_ref().and_then(|d| d.vui_fps) {
        Some(f) => format!(", VUI fixed rate {f} fps"),
        None => String::new(),
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// Bit writer for building SPS fixtures.
    #[derive(Default)]
    struct W {
        out: Vec<u8>,
        cur: u8,
        n: u32,
    }
    impl W {
        fn bit(&mut self, b: u64) {
            self.cur = (self.cur << 1) | (b as u8 & 1);
            self.n += 1;
            if self.n == 8 {
                self.out.push(self.cur);
                self.cur = 0;
                self.n = 0;
            }
        }
        fn bits(&mut self, v: u64, n: u32) {
            for i in (0..n).rev() {
                self.bit((v >> i) & 1);
            }
        }
        fn ue(&mut self, v: u64) {
            let x = v + 1;
            let len = 64 - x.leading_zeros();
            self.bits(0, len - 1);
            self.bits(x, len);
        }
        fn finish(mut self) -> Vec<u8> {
            self.bit(1); // rbsp_stop_one_bit
            while self.n != 0 {
                self.bit(0);
            }
            self.out
        }
    }

    /// Add emulation prevention bytes.
    fn ebsp(r: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        let mut zeros = 0;
        for &b in r {
            if zeros >= 2 && b <= 3 {
                out.push(3);
                zeros = 0;
            }
            zeros = if b == 0 { zeros + 1 } else { 0 };
            out.push(b);
        }
        out
    }

    /// A Constrained Baseline SPS like an encoder's, as an Annex-B NAL.
    pub(crate) fn sps(
        level: u8,
        w_mbs: u64,
        h_mbs: u64,
        refs: u64,
        vui: Option<(bool, Option<u64>)>,
    ) -> Vec<u8> {
        sps_timed(level, w_mbs, h_mbs, refs, vui, 30)
    }

    /// [`sps`] whose VUI (if any) declares a fixed `fps`, as the Pi's
    /// firmware does with `MMAL_PARAMETER_VIDEO_ENCODE_SPS_TIMING`.
    pub(crate) fn sps_timed(
        level: u8,
        w_mbs: u64,
        h_mbs: u64,
        refs: u64,
        vui: Option<(bool, Option<u64>)>,
        fps: u64,
    ) -> Vec<u8> {
        let mut w = W::default();
        w.bits(0x67, 8);
        w.bits(66, 8);
        w.bits(0xc0, 8);
        w.bits(u64::from(level), 8);
        w.ue(0); // sps id
        w.ue(0); // log2_max_frame_num_minus4
        w.ue(2); // poc type 2
        w.ue(refs);
        w.bit(0);
        w.ue(w_mbs - 1);
        w.ue(h_mbs - 1);
        w.bit(1); // frame_mbs_only
        w.bit(1); // direct_8x8
        w.bit(1); // cropping
        w.ue(0);
        w.ue(0);
        w.ue(0);
        w.ue(4); // 1088 -> 1080
        match vui {
            None => w.bit(0),
            Some((hrd, max_dec)) => {
                w.bit(1);
                w.bit(0); // aspect
                w.bit(0); // overscan
                w.bit(1); // video signal
                w.bits(5, 3);
                w.bit(0);
                w.bit(0); // colour description
                w.bit(0); // chroma loc
                w.bit(1); // timing
                w.bits(1, 32);
                w.bits(2 * fps, 32);
                w.bit(1);
                w.bit(u64::from(hrd)); // nal hrd
                if hrd {
                    w.ue(0);
                    w.bits(0, 8);
                    w.ue(1000);
                    w.ue(1000);
                    w.bit(0);
                    w.bits(0, 20);
                }
                w.bit(0); // vcl hrd
                if hrd {
                    w.bit(0);
                }
                w.bit(0); // pic_struct
                match max_dec {
                    None => w.bit(0),
                    Some(m) => {
                        w.bit(1);
                        w.bit(1);
                        w.ue(2);
                        w.ue(1);
                        w.ue(16);
                        w.ue(16);
                        w.ue(0);
                        w.ue(m);
                    }
                }
            }
        }
        let mut nal = vec![0, 0, 0, 1];
        nal.extend(ebsp(&w.finish()));
        nal
    }

    fn au(sps_nal: &[u8]) -> Vec<u8> {
        let mut v = sps_nal.to_vec();
        v.extend_from_slice(&[0, 0, 0, 1, 0x68, 0xce, 0x3c, 0x80]); // PPS
        v.extend_from_slice(&[0, 0, 0, 1, 0x65, 0x88, 0x84, 0x00, 0x00, 0x03, 0x01]); // IDR
        v
    }

    #[test]
    fn level_choice_follows_table_a1() {
        assert_eq!(choose_level(1280, 720, 30, 4000), 31);
        assert_eq!(choose_level(1280, 720, 60, 4000), 32);
        assert_eq!(choose_level(1280, 720, 30, 15000), 32);
        assert_eq!(choose_level(1920, 1080, 30, 8000), 40);
        assert_eq!(choose_level(1920, 1080, 60, 8000), 42);
        assert_eq!(choose_level(1024, 768, 30, 4000), 31);
        assert_eq!(choose_level(640, 480, 30, 2000), 30);
        assert_eq!(choose_level(320, 240, 30, 500), 20);
        assert_eq!(choose_level(2560, 1440, 30, 8000), 50);
        assert_eq!(choose_level(7680, 4320, 60, 8000), 52);
        assert_eq!(
            (parse_level("3.1"), parse_level("40"), parse_level("3.3")),
            (Some(31), Some(40), None)
        );
        assert_eq!(LevelChoice::parse("auto").unwrap(), LevelChoice::Auto);
        assert_eq!(LevelChoice::parse("4.0").unwrap(), LevelChoice::Fixed(40));
        assert_eq!(LevelChoice::parse("encoder").unwrap(), LevelChoice::Encoder);
        assert!(LevelChoice::parse("high").is_err());
        assert_eq!(LevelChoice::Auto.wanted(1920, 1080, 30, 4000), Some(40));
        assert_eq!(LevelChoice::Encoder.wanted(1920, 1080, 30, 4000), None);
        // linux/v4l2-controls.h: LEVEL_1_0 = 0, LEVEL_1B = 1, ..., 3_1 = 9, 4_0 = 11, 5_1 = 15.
        assert_eq!(
            (
                v4l2_level(10),
                v4l2_level(31),
                v4l2_level(40),
                v4l2_level(51)
            ),
            (Some(0), Some(9), Some(11), Some(15))
        );
        assert_eq!(v4l2_level(9), None);
    }

    #[test]
    fn parses_an_sps_with_and_without_vui() {
        let s = find_sps(&au(&sps(40, 80, 45, 1, None))).unwrap();
        assert_eq!(
            (s.profile_idc, s.constraint_flags, s.level_idc),
            (66, 0xc0, 40)
        );
        let d = s.detail.unwrap();
        assert_eq!(
            (
                d.width_mbs,
                d.height_mbs,
                d.max_num_ref_frames,
                d.vui,
                d.hrd
            ),
            (80, 45, 1, false, false)
        );
        let s = find_sps(&au(&sps(40, 120, 68, 1, Some((false, Some(1)))))).unwrap();
        let d = s.detail.unwrap();
        assert_eq!(
            (
                d.width_mbs,
                d.height_mbs,
                d.vui,
                d.hrd,
                d.max_dec_frame_buffering
            ),
            (120, 68, true, false, Some(1))
        );
        let s = find_sps(&au(&sps(40, 120, 68, 1, Some((true, None))))).unwrap();
        assert!(s.detail.unwrap().hrd);
    }

    #[test]
    fn rewrite_changes_only_the_level_byte() {
        let orig = au(&sps(40, 80, 45, 1, None));
        let mut a = orig.clone();
        assert_eq!(rewrite_level(&mut a, 31), 1);
        let diff: Vec<usize> = (0..a.len()).filter(|&i| a[i] != orig[i]).collect();
        assert_eq!(diff, vec![4 + 3]);
        let s = find_sps(&a).unwrap();
        assert_eq!(s.level_idc, 31);
        // Everything after level_idc parses the same.
        assert_eq!(s.detail, find_sps(&orig).unwrap().detail);
        // Already at the level: nothing changes.
        assert_eq!(rewrite_level(&mut a, 31), 0);
    }

    #[test]
    fn rewrite_only_when_the_stream_fits() {
        let fps = 30;
        let ok = find_sps(&au(&sps(40, 80, 45, 1, None))).unwrap();
        assert_eq!(rewrite_refusal(&ok, 31, fps, 4000), None);
        // 720p60 does not fit 3.1.
        assert!(rewrite_refusal(&ok, 31, 60, 4000).is_some());
        // 1080p never fits 3.1.
        let big = find_sps(&au(&sps(40, 120, 68, 1, None))).unwrap();
        assert!(rewrite_refusal(&big, 31, fps, 4000)
            .unwrap()
            .contains("120x68"));
        // Too many reference frames for 3.1's DPB at 720p (18000 / 3600 = 5).
        let refs = find_sps(&au(&sps(40, 80, 45, 6, None))).unwrap();
        assert!(rewrite_refusal(&refs, 31, fps, 4000).is_some());
        // HRD buffer sizes depend on the level.
        let hrd = find_sps(&au(&sps(40, 80, 45, 1, Some((true, None))))).unwrap();
        assert!(rewrite_refusal(&hrd, 31, fps, 4000)
            .unwrap()
            .contains("HRD"));
        // Bitrate above 3.1's 14 Mbit/s.
        assert!(rewrite_refusal(&ok, 31, fps, 15000).is_some());
    }

    #[test]
    fn guard_rewrites_every_keyframe_when_safe_and_leaves_1080p() {
        let mut g = LevelGuard::new("test");
        g.reset(Some(31), 30, 4000);
        let mut a = au(&sps(40, 80, 45, 1, None));
        g.apply(&mut a);
        assert_eq!(find_sps(&a).unwrap().level_idc, 31);
        let mut b = au(&sps(40, 80, 45, 1, None));
        g.apply(&mut b);
        assert_eq!(g.rewritten, 2);
        // 1080p at 4.0 asked for 4.0: untouched.
        g.reset(Some(40), 30, 4000);
        let mut c = au(&sps(40, 120, 68, 1, None));
        let before = c.clone();
        g.apply(&mut c);
        assert_eq!(c, before);
        // Wanted 3.1 but the frame is 1080p: left as is.
        g.reset(Some(31), 30, 4000);
        g.apply(&mut c);
        assert_eq!(c, before);
        // No wish (video.h264_level = "encoder"): untouched.
        g.reset(None, 30, 4000);
        let mut d = au(&sps(40, 80, 45, 1, None));
        let before = d.clone();
        g.apply(&mut d);
        assert_eq!(d, before);
        // A P-frame has no SPS: nothing happens.
        let mut p = vec![0, 0, 0, 1, 0x41, 0x9a, 0x00];
        g.apply(&mut p);
        assert_eq!(p, vec![0, 0, 0, 1, 0x41, 0x9a, 0x00]);
    }

    #[test]
    fn a_fixed_vui_frame_rate_counts_in_the_fit_check() {
        let s30 = find_sps(&au(&sps_timed(40, 80, 45, 1, Some((false, None)), 30))).unwrap();
        assert_eq!(s30.detail.as_ref().unwrap().vui_fps, Some(30));
        assert_eq!(rewrite_refusal(&s30, 31, 30, 4000), None);
        // The encoder was told 1/60 (and says so in the SPS): 3.1 would be a
        // false label even though frames arrive at 30 fps.
        let s60 = find_sps(&au(&sps_timed(40, 80, 45, 1, Some((false, None)), 60))).unwrap();
        assert_eq!(s60.detail.as_ref().unwrap().vui_fps, Some(60));
        assert!(rewrite_refusal(&s60, 31, 30, 4000)
            .unwrap()
            .contains("60 fps"));
        assert_eq!(rewrite_refusal(&s60, 32, 30, 4000), None);
        // No VUI: only the given rate counts.
        let none = find_sps(&au(&sps(40, 80, 45, 1, None))).unwrap();
        assert_eq!(none.detail.unwrap().vui_fps, None);
        // The guard follows a measured rate.
        let mut g = LevelGuard::new("test");
        g.reset(Some(31), 30, 4000);
        g.set_fps(60);
        let mut a = au(&sps(40, 80, 45, 1, None));
        g.apply(&mut a);
        assert_eq!(find_sps(&a).unwrap().level_idc, 40);
        assert_eq!(LevelChoice::parse("lowest").unwrap(), LevelChoice::Lowest);
        assert_eq!(LevelChoice::Lowest.wanted(1280, 720, 30, 4000), Some(31));
    }

    #[test]
    fn emulation_prevention_bytes_are_removed_before_parsing() {
        assert_eq!(
            rbsp(&[0x67, 0, 0, 3, 1, 0, 0, 3, 0]),
            vec![0x67, 0, 0, 1, 0, 0, 0]
        );
        // A NAL with an escaped field still parses: the writer escapes where needed.
        let n = sps(31, 1, 1, 0, Some((false, Some(0))));
        let d = find_sps(&n).unwrap().detail.unwrap();
        assert_eq!((d.width_mbs, d.height_mbs, d.max_num_ref_frames), (1, 1, 0));
    }
}
