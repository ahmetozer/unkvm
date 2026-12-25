// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Ahmet OZER

//! Pointer settings (`[hid] pointer`, `pointer_area`, `PUT /api/hid/pointer`): which pointer the
//! page drives, and which part of the target's absolute range the captured picture covers.
//!
//! A host with several displays maps an absolute pointer (logical 0..32767) onto one rectangle:
//! Linux usually onto the bounding box of all displays, Windows and macOS (field reports) onto the
//! primary or main display. When the captured display is only part of that rectangle, positions
//! of the picture (0..1) are mapped into the area here, on the server, so every viewer and every
//! kind of client (mouse, touch, wake) agrees. When the host maps absolute to a display that is
//! not the captured one, no area helps: the relative pointer is the answer (`mode`).
//!
//! Before that, a picture with black bars around it (a tablet mirrored into a wider capture
//! mode) is mapped through the picture inside the bars (`bars = "auto"`, found on the server by
//! [`crate::video::bars`]): the target's absolute range spans its own screen, which is only
//! that part of the frame. A position on the bars goes to the nearest edge.

use serde::{Deserialize, Serialize};

/// Which pointer the page drives. `Default` follows the backend (`hid.otg.relative_mouse`, or
/// what the MCU firmware reports). The others apply only when the backend takes both.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PointerMode {
    #[default]
    Default,
    Absolute,
    Relative,
}

impl PointerMode {
    pub fn name(self) -> &'static str {
        match self {
            Self::Default => "default",
            Self::Absolute => "absolute",
            Self::Relative => "relative",
        }
    }
}

/// Whether the pointer is mapped through the picture inside black bars (`[hid] pointer_bars`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum BarsMode {
    /// Through the bars found on the picture, when there are any.
    #[default]
    Auto,
    /// The whole frame is the target's screen.
    Off,
}

impl BarsMode {
    pub fn name(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Off => "off",
        }
    }
}

/// Units per side of the absolute range: hundredths of a percent.
pub const AREA_FULL: u16 = 10_000;
/// Smallest width or height of an area (1 %).
pub const AREA_MIN_SIDE: u16 = 100;

/// A rectangle of the host's absolute range, in hundredths of a percent (0..=10000).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Area {
    pub x: u16,
    pub y: u16,
    pub w: u16,
    pub h: u16,
}

impl Default for Area {
    fn default() -> Self {
        Self::FULL
    }
}

impl Area {
    pub const FULL: Area = Area {
        x: 0,
        y: 0,
        w: AREA_FULL,
        h: AREA_FULL,
    };

    /// From `[x, y, w, h]` in percent; `None` when out of range or smaller than 1 % a side.
    pub fn from_percent(p: [f64; 4]) -> Option<Area> {
        if p.iter().any(|v| !v.is_finite() || *v < 0.0 || *v > 100.0) {
            return None;
        }
        let u = |v: f64| (v * 100.0).round() as u16;
        let a = Area {
            x: u(p[0]),
            y: u(p[1]),
            w: u(p[2]),
            h: u(p[3]),
        };
        let fits = |s: u16, l: u16| l >= AREA_MIN_SIDE && u32::from(s) + u32::from(l) <= 10_000;
        (fits(a.x, a.w) && fits(a.y, a.h)).then_some(a)
    }

    pub fn percent(&self) -> [f64; 4] {
        [self.x, self.y, self.w, self.h].map(|v| f64::from(v) / 100.0)
    }

    pub fn is_full(&self) -> bool {
        *self == Self::FULL
    }

    /// Map a wire position of the picture (-32768..=32767 per axis, as the page sends it) into
    /// this area. `picture` is the captured picture's size in pixels (0 = unknown).
    pub fn map(&self, x: i16, y: i16, picture: (u32, u32)) -> (i16, i16) {
        (
            map_axis(x, self.x, self.w, picture.0),
            map_axis(y, self.y, self.h, picture.1),
        )
    }
}

/// One axis of [`Area::map`]. A full axis is left exactly as it is. Otherwise the position is
/// kept a little inside the captured display, so that its first and last pixel stay on it
/// whether the host truncates or rounds when it turns the absolute value into a pixel: at least
/// a quarter of a pixel inside the start and three quarters inside the end (pixel `i` covers
/// `[i, i + 1)`), and at least two units of the host's 0..32767 range (its own rounding).
fn map_axis(v: i16, start: u16, len: u16, pixels: u32) -> i16 {
    if start == 0 && len == AREA_FULL {
        return v;
    }
    let frac = f64::from(len) / f64::from(AREA_FULL);
    let px = f64::from(if pixels > 0 { pixels } else { 1920 });
    let unit = 2.0 / 32767.0 / frac;
    let lo = (0.25 / px).max(unit);
    let hi = 1.0 - (0.75 / px).max(unit);
    let t = ((f64::from(v) + 32768.0) / 65535.0).clamp(lo, hi);
    let u = (f64::from(start) + t * f64::from(len)) / f64::from(AREA_FULL);
    (u * 65535.0 - 32768.0).round().clamp(-32768.0, 32767.0) as i16
}

/// One axis of [`PointerSettings::through_content`]: the frame position `v` (wire units over
/// `total` pixels) as a position of the picture `start..start + len`, pinned to its edges.
fn content_axis(v: i16, start: u32, len: u32, total: u32) -> i16 {
    if total == 0 || len == 0 || (start == 0 && len >= total) {
        return v;
    }
    let p = (f64::from(v) + 32768.0) / 65535.0 * f64::from(total);
    let t = ((p - f64::from(start)) / f64::from(len)).clamp(0.0, 1.0);
    (t * 65535.0 - 32768.0).round().clamp(-32768.0, 32767.0) as i16
}

/// The pointer settings in effect, and the bars found on the picture now.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PointerSettings {
    pub mode: PointerMode,
    pub area: Area,
    pub bars: BarsMode,
    /// The picture inside the black bars, as found now ([`crate::video::bars::Tracker`]); not
    /// a setting, never saved. `None`: no bars (or not looked yet).
    pub content: Option<crate::video::bars::Content>,
}

impl PointerSettings {
    /// The picture inside the bars, when the pointer is mapped through it on a frame of this
    /// size (`bars = "auto"`, bars found on a frame of the same size).
    pub fn content_for(&self, frame: (u32, u32)) -> Option<crate::video::bars::Rect> {
        self.content
            .filter(|c| self.bars == BarsMode::Auto && (c.width, c.height) == frame)
            .map(|c| c.area)
    }

    /// A wire position of the frame as a position of the picture inside the bars (unchanged
    /// without bars).
    pub fn through_content(&self, x: i16, y: i16, frame: (u32, u32)) -> (i16, i16) {
        match self.content_for(frame) {
            Some(a) => (
                content_axis(x, a.x, a.w, frame.0),
                content_axis(y, a.y, a.h, frame.1),
            ),
            None => (x, y),
        }
    }

    /// The page drives the absolute pointer: the chosen mode when the backend takes both kinds
    /// of pointer message, else the backend's own.
    pub fn absolute(&self, backend_absolute: bool, switchable: bool) -> bool {
        match (switchable, self.mode) {
            (true, PointerMode::Absolute) => true,
            (true, PointerMode::Relative) => false,
            _ => backend_absolute,
        }
    }

    /// The HID state as the page sees it: `mouse_absolute` (and the USB mouse output) after the
    /// chosen mode.
    pub fn view(&self, s: &super::HidState) -> super::HidState {
        let mut v = s.clone();
        v.mouse_absolute = self.absolute(s.mouse_absolute, s.mouse_switchable);
        use super::MouseOutput::{Usb, UsbRel};
        if s.mouse_switchable && matches!(s.mouse_output, Some(Usb | UsbRel)) {
            v.mouse_output = Some(if v.mouse_absolute { Usb } else { UsbRel });
        }
        v
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The OTG backend's remap onto the host's 0..=32767 (kvmd's `MouseRange.remap`).
    fn host(v: i16) -> u32 {
        ((v as i32 + 32768) * 32767 / 65535) as u32
    }
    /// Host pixel of a 0..=32767 value on a desktop `total` pixels wide: truncating and rounding.
    fn px_floor(v: u32, total: u32) -> u32 {
        (f64::from(v) / 32767.0 * f64::from(total)).floor() as u32
    }
    fn px_round(v: u32, total: u32) -> u32 {
        ((f64::from(v) / 32767.0 * f64::from(total)).round() as u32).min(total - 1)
    }
    /// The page's encoding of a picture position 0..1.
    fn wire(n: f64) -> i16 {
        (n.clamp(0.0, 1.0) * 65535.0 - 32768.0).round() as i16
    }

    #[test]
    fn full_area_is_the_identity() {
        let a = Area::FULL;
        for v in [-32768, -1, 0, 1, 12345, 32767] {
            assert_eq!(a.map(v, v, (1920, 1080)), (v, v));
        }
    }

    #[test]
    fn presets_from_percent() {
        assert_eq!(
            Area::from_percent([0.0, 0.0, 100.0, 100.0]),
            Some(Area::FULL)
        );
        let right = Area::from_percent([50.0, 0.0, 50.0, 100.0]).unwrap();
        assert_eq!((right.x, right.w), (5000, 5000));
        assert_eq!(right.percent(), [50.0, 0.0, 50.0, 100.0]);
        // Hundredths of a percent are kept.
        assert_eq!(
            Area::from_percent([33.33, 0.0, 33.34, 100.0]).unwrap().w,
            3334
        );
    }

    #[test]
    fn bad_areas_are_refused() {
        for p in [
            [60.0, 0.0, 50.0, 100.0],       // past the right end
            [0.0, 0.0, 0.5, 100.0],         // narrower than 1 %
            [-1.0, 0.0, 50.0, 100.0],       // negative
            [0.0, 0.0, 100.0, 101.0],       // over 100
            [f64::NAN, 0.0, 50.0, 100.0],   // not a number
            [0.0, 0.0, f64::INFINITY, 1.0], // infinite
        ] {
            assert_eq!(Area::from_percent(p), None, "{p:?}");
        }
    }

    #[test]
    fn halves_cover_their_display_edge_pixels_included() {
        // Two 1920 px displays side by side, the captured one on the right (or left).
        for (preset, first) in [
            ([50.0, 0.0, 50.0, 100.0], 1920u32),
            ([0.0, 0.0, 50.0, 100.0], 0),
        ] {
            let a = Area::from_percent(preset).unwrap();
            for (i, n) in [(0u32, 0.0), (1919, 1.0), (960, 0.5)] {
                let (x, _) = a.map(wire(n), 0, (1920, 1080));
                let v = host(x);
                for px in [px_floor(v, 3840), px_round(v, 3840)] {
                    assert!(
                        px == first + i || (i == 960 && px.abs_diff(first + i) <= 1),
                        "{preset:?} n={n}: host pixel {px}, want {}",
                        first + i
                    );
                }
            }
        }
    }

    #[test]
    fn every_pixel_of_the_captured_display_stays_on_it() {
        // Right third of three 1920 px displays, and the bottom half of two stacked 1080 px ones.
        let cases = [
            (
                Area::from_percent([66.67, 0.0, 33.33, 100.0]).unwrap(),
                1920u32,
                5760u32,
                true,
            ),
            (
                Area::from_percent([0.0, 50.0, 100.0, 50.0]).unwrap(),
                1080,
                2160,
                false,
            ),
        ];
        for (a, size, total, horizontal) in cases {
            let first = ((if horizontal { a.x } else { a.y }) as f64 / 10_000.0 * total as f64)
                .round() as u32;
            for i in 0..size {
                let n = (f64::from(i) + 0.5) / f64::from(size);
                let (x, y) = if horizontal {
                    a.map(wire(n), 0, (size, 1080))
                } else {
                    a.map(0, wire(n), (1920, size))
                };
                let v = host(if horizontal { x } else { y });
                for px in [px_floor(v, total), px_round(v, total)] {
                    assert!((first..first + size).contains(&px), "pixel {i}: host {px}");
                }
            }
            // The picture's very edges (0 and 1) too.
            for n in [0.0, 1.0] {
                let (x, y) = if horizontal {
                    a.map(wire(n), 0, (size, 1080))
                } else {
                    a.map(0, wire(n), (1920, size))
                };
                let px = px_floor(host(if horizontal { x } else { y }), total);
                assert!((first..first + size).contains(&px), "edge {n}: host {px}");
            }
        }
    }

    #[test]
    fn unknown_picture_size_still_maps_inside() {
        let a = Area::from_percent([50.0, 0.0, 50.0, 100.0]).unwrap();
        let (lo, _) = a.map(-32768, 0, (0, 0));
        let (hi, _) = a.map(32767, 0, (0, 0));
        assert!(host(lo) > 16383 && host(hi) < 32767, "{lo} {hi}");
        // A full axis next to a partial one is untouched.
        assert_eq!(a.map(0, -32768, (0, 0)).1, -32768);
    }

    #[test]
    fn mode_applies_only_to_a_switchable_backend() {
        let s = |mode| PointerSettings {
            mode,
            ..Default::default()
        };
        assert!(s(PointerMode::Absolute).absolute(false, true));
        assert!(!s(PointerMode::Relative).absolute(true, true));
        assert!(s(PointerMode::Relative).absolute(true, false));
        assert!(!s(PointerMode::Default).absolute(false, true));
        let mut st = super::super::HidState::offline();
        st.mouse_switchable = true;
        st.mouse_output = Some(super::super::MouseOutput::Usb);
        let v = s(PointerMode::Relative).view(&st);
        assert!(!v.mouse_absolute);
        assert_eq!(v.mouse_output, Some(super::super::MouseOutput::UsbRel));
    }

    #[test]
    fn through_the_picture_inside_the_bars() {
        use crate::video::bars::{Content, Rect};
        let mut s = PointerSettings {
            content: Some(Content {
                width: 1920,
                height: 1080,
                area: Rect {
                    x: 177,
                    y: 0,
                    w: 1568,
                    h: 1080,
                },
            }),
            ..Default::default()
        };
        let f = (1920, 1080);
        // The pixel 1305 of the frame lands on 1305 of the picture, not near the centre's scale.
        let (x, y) = s.through_content(wire((1305.0 + 0.5) / 1920.0), wire(0.5), f);
        let landed = 177.0 + (f64::from(x) + 32768.0) / 65535.0 * 1568.0;
        assert!((landed - 1305.5).abs() < 0.1, "{landed}");
        assert!(y.abs() <= 1);
        // The bars pin to the edges.
        assert_eq!(s.through_content(wire(0.02), 0, f).0, -32768);
        assert_eq!(s.through_content(wire(0.98), 0, f).0, 32767);
        // Another frame size, or Off: unchanged.
        assert_eq!(s.through_content(1234, 5, (1280, 720)), (1234, 5));
        s.bars = BarsMode::Off;
        assert_eq!(s.through_content(1234, 5, f), (1234, 5));
    }
}
