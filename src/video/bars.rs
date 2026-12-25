// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Ahmet OZER

//! Black bars around the target's picture, found on the server for every consumer: the web
//! pointer (mapped through the picture inside the bars, [`crate::hid::pointer`]), the MCP
//! mouse tools ([`crate::mcp::pointer`]) and the page's picture shape (the `pointer` message).
//!
//! A source whose shape differs from the capture mode arrives letterboxed or pillarboxed: an
//! iPad mirrored over HDMI is a 3:2-ish picture with black bars left and right in a 1920x1080
//! frame. The target's absolute pointer spans its own screen, which is the picture inside the
//! bars, so a position on the frame is only right at the centre line unless it is mapped
//! through that rectangle.
//!
//! [`find_bars`] looks at one picture; [`Tracker`] turns samples into a conclusion that does
//! not flip on a dark moment or a dark app next to a bar; [`watch`] samples the picture every
//! [`EVERY`] while someone streams and hands each sample to the control
//! ([`crate::control::Control::observe_bars`]).

use serde::Serialize;
use std::time::Duration;

/// A rectangle of the picture, pixels.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct Rect {
    pub x: u32,
    pub y: u32,
    pub w: u32,
    pub h: u32,
}

/// What one picture shows about bars.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Bars {
    /// (Nearly) all black: a sleeping screen tells nothing.
    Black,
    /// No bars: the picture fills the frame.
    None,
    /// Something that is not clearly bars (dark edges on one side, uneven).
    Unsure,
    /// The picture inside the bars.
    Found(Rect),
}

/// A pixel at or below this luma is black (noisy JPEG black stays below it); as the web page's former `bars.ts`.
const BLACK: u8 = 20;
/// Below this share of lit pixels the whole picture counts as black.
const ALL_BLACK_SHARE: f64 = 0.002;
/// A column or row is part of a bar when at most this share of its pixels is lit.
const LINE_LIT_SHARE: f64 = 0.01;
/// Least bar, as a share of the frame along the axis (`bars.ts`: 2 samples of 160).
const MIN_BAR_SHARE: f64 = 0.01;
/// The picture inside the bars is at least this share of the frame in each direction.
const MIN_CONTENT: f64 = 0.25;

/// How much brighter than the bars' own level a pixel may be and still be bar.
const LEVEL_SLACK: u8 = 3;

/// Leading and trailing runs of bar lines (at most `limit` lit pixels) of one axis.
fn runs(lit: &[u32], limit: f64) -> (usize, usize) {
    let a = lit.iter().take_while(|&&c| f64::from(c) <= limit).count();
    let b = lit[a..]
        .iter()
        .rev()
        .take_while(|&&c| f64::from(c) <= limit)
        .count();
    (a, b)
}

/// The bars of one axis as the start and length of the picture, from the lines' lit counts.
///
/// The bar is the smaller of the two sides on both: the source is centred, and dark content at
/// its edge can only make one side look wider, so the sides need not be even. A side without
/// a bar means no bars on this axis.
fn axis(lit: &[u32], limit: f64) -> (u32, u32) {
    let n = lit.len();
    let min_bar = ((n as f64 * MIN_BAR_SHARE).round() as usize).max(2);
    let (a, b) = runs(lit, limit);
    let bar = a.min(b);
    if bar < min_bar {
        return (0, n as u32);
    }
    (bar as u32, (n - 2 * bar) as u32)
}

/// Pixels brighter than `t` per column and per row, and in all.
fn lit_lines(luma: &[u8], stride: usize, w: usize, h: usize, t: u8) -> (Vec<u32>, Vec<u32>, u64) {
    let mut col = vec![0u32; w];
    let mut row = vec![0u32; h];
    let mut lit = 0u64;
    for (j, r) in row.iter_mut().enumerate() {
        let line = &luma[j * stride..j * stride + w];
        for (c, &p) in col.iter_mut().zip(line) {
            if p > t {
                *c += 1;
                *r += 1;
            }
        }
        lit += u64::from(*r);
    }
    (col, row, lit)
}

fn median(mut v: Vec<u8>) -> u8 {
    let mid = v.len() / 2;
    *v.select_nth_unstable(mid).1
}

/// Finds bars in a luma plane (`stride` bytes per row).
pub fn find_bars(luma: &[u8], stride: usize, width: u32, height: u32) -> Bars {
    let (w, h) = (width as usize, height as usize);
    if w < 16 || h < 9 || stride < w || luma.len() < stride * (h - 1) + w {
        return Bars::Unsure;
    }
    let (col, row, lit) = lit_lines(luma, stride, w, h, BLACK);
    if lit as f64 <= ALL_BLACK_SHARE * (w * h) as f64 {
        return Bars::Black;
    }
    // Bars first at their own level, taken from the frame's corners (bar in a letterbox, a
    // pillarbox or both): a dark app next to a bar (iPadOS dark mode, #050505) is dark too, but
    // brighter than the bars the source's output draws. Without bars found that way (noisy
    // bars, or none), every dark line counts, as in the web page's bars.ts.
    let px = |x: usize, y: usize| luma[y * stride + x];
    let c = 8.min(w / 2).min(h / 2);
    let mut corners = Vec::with_capacity(4 * c * c);
    for (x0, y0) in [(0, 0), (w - c, 0), (0, h - c), (w - c, h - c)] {
        for y in y0..y0 + c {
            corners.extend((x0..x0 + c).map(|x| px(x, y)));
        }
    }
    let level = median(corners).saturating_add(LEVEL_SLACK);
    let (lx, ly) = (LINE_LIT_SHARE * h as f64, LINE_LIT_SHARE * w as f64);
    let mut found = None;
    if level < BLACK {
        let (lc, lr, _) = lit_lines(luma, stride, w, h, level);
        let (x, cw) = axis(&lc, lx);
        let (y, ch) = axis(&lr, ly);
        if x > 0 || y > 0 {
            found = Some((x, cw, y, ch));
        }
    }
    let (x, cw, y, ch) = found.unwrap_or_else(|| {
        let (x, cw) = axis(&col, lx);
        let (y, ch) = axis(&row, ly);
        (x, cw, y, ch)
    });
    if x == 0 && y == 0 {
        return Bars::None;
    }
    if f64::from(cw) < MIN_CONTENT * w as f64 || f64::from(ch) < MIN_CONTENT * h as f64 {
        return Bars::Unsure;
    }
    Bars::Found(Rect { x, y, w: cw, h: ch })
}

/// Finds bars in a JPEG screenshot. A picture that does not decode is [`Bars::Unsure`].
#[cfg(test)]
pub fn find_bars_jpeg(jpeg: &[u8]) -> Bars {
    let mut out = Vec::new();
    match crate::video::jpeg::MjpegDecoder::new().decode_i420(jpeg, &mut out) {
        Ok(d) => find_bars(&out, d.width as usize, d.width, d.height),
        Err(_) => Bars::Unsure,
    }
}

/// A bar found wider than the previous one by at most this share of the frame is dark content
/// next to the bar, not a new bar: the previous (narrower) one stays. More is a new source shape
/// (a tablet turned to portrait).
const BAR_GROWTH: f64 = 0.04;

/// One axis of a new conclusion: the new bar, or the previous one when the new is only a little
/// wider. `(start, length)` of the picture.
pub fn keep_narrower(new: (u32, u32), prev: (u32, u32), n: u32) -> (u32, u32) {
    if new.0 > prev.0 && f64::from(new.0 - prev.0) <= BAR_GROWTH * f64::from(n) {
        prev
    } else {
        new
    }
}

/// One look at a picture: its size (as captured), its bars, and a coarse signature of the
/// picture inside them (to see that it changes).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Sample {
    pub width: u32,
    pub height: u32,
    pub bars: Bars,
    pub sig: u64,
}

/// A hash of an 8x6 grid of the picture inside `a` (luma / 16), to tell a changing picture
/// from a still one.
fn signature(luma: &[u8], stride: usize, a: Rect) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for gy in 0..6u32 {
        for gx in 0..8u32 {
            let x = a.x + ((2 * gx + 1) * a.w / 16).min(a.w.saturating_sub(1));
            let y = a.y + ((2 * gy + 1) * a.h / 12).min(a.h.saturating_sub(1));
            let v = luma
                .get(y as usize * stride + x as usize)
                .copied()
                .unwrap_or(0)
                >> 4;
            h = (h ^ u64::from(v)).wrapping_mul(0x0100_0000_01b3);
        }
    }
    h
}

/// Looks at a JPEG of `width` x `height` (the capture's size). `None` when it does not decode.
pub fn analyse_jpeg(jpeg: &[u8], width: u32, height: u32) -> Option<Sample> {
    let mut out = Vec::new();
    let d = crate::video::jpeg::MjpegDecoder::new()
        .decode_i420(jpeg, &mut out)
        .ok()?;
    let bars = find_bars(&out, d.width as usize, d.width, d.height);
    let inside = match bars {
        Bars::Found(a) => a,
        _ => Rect {
            x: 0,
            y: 0,
            w: d.width,
            h: d.height,
        },
    };
    Some(Sample {
        width,
        height,
        bars,
        sig: signature(&out, d.width as usize, inside),
    })
}

/// The picture inside the bars of a frame: what the pointer is mapped through. Sent to the
/// page in the `pointer` message as `{width, height, x, y, w, h}`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct Content {
    /// The frame (capture) size this was found on.
    pub width: u32,
    pub height: u32,
    #[serde(flatten)]
    pub area: Rect,
}

/// Same bars in this many samples in a row, while the picture changes, before new bars count
/// (about 6 s at [`EVERY`]): a dark terminal with black margins on a PC must not be taken for
/// bars on one look.
const CONFIRM: u32 = 3;
/// Samples without any bar before the bars are dropped.
const RELEASE: u32 = 2;
/// Two samples whose bars differ by at most this many pixels a side agree (JPEG blur).
const NEAR: u32 = 2;

fn near(a: Rect, b: Rect) -> bool {
    a.x.abs_diff(b.x) <= NEAR
        && a.y.abs_diff(b.y) <= NEAR
        && a.w.abs_diff(b.w) <= 2 * NEAR
        && a.h.abs_diff(b.h) <= 2 * NEAR
}

/// Bars being confirmed.
#[derive(Debug, Clone, Copy)]
struct Candidate {
    area: Rect,
    count: u32,
    changed: bool,
    sig: u64,
}

/// Turns samples into the bars in force.
///
/// - A new frame size (another capture mode, a source that changed resolution) forgets the
///   bars at once: nothing is known about the new frame.
/// - A black or unclear picture changes nothing (a sleeping screen, a dark moment).
/// - No bars in [`RELEASE`] samples in a row: no bars.
/// - Bars that are only a little wider than those in force are dark content next to a bar
///   (iPadOS dark mode): those in force stay. Narrower ones are taken at once (the narrowest
///   seen is the real bar). Others (none before, or a tablet turned to portrait) count after
///   [`CONFIRM`] agreeing samples during which the picture changed.
#[derive(Debug, Default)]
pub struct Tracker {
    current: Option<Content>,
    cand: Option<Candidate>,
    nones: u32,
}

impl Tracker {
    /// The bars in force: the picture inside them, or `None` (the picture fills the frame).
    pub fn current(&self) -> Option<Content> {
        self.current
    }

    /// Takes a sample; returns the bars in force after it.
    pub fn push(&mut self, s: Sample) -> Option<Content> {
        let (width, height) = (s.width, s.height);
        if self
            .current
            .is_some_and(|c| (c.width, c.height) != (width, height))
        {
            self.current = None;
            self.cand = None;
            self.nones = 0;
        }
        match s.bars {
            Bars::Black => {}
            Bars::Unsure => self.cand = None,
            Bars::None => {
                self.cand = None;
                self.nones += 1;
                if self.nones >= RELEASE {
                    self.current = None;
                }
            }
            Bars::Found(mut a) => {
                self.nones = 0;
                // The decoder rounds odd sizes down to even: keep the area inside the frame.
                a.w = a.w.min(width.saturating_sub(a.x)).max(1);
                a.h = a.h.min(height.saturating_sub(a.y)).max(1);
                if let Some(c) = self
                    .current
                    .filter(|c| c.width == width && c.height == height)
                {
                    let p = c.area;
                    let mut k = a;
                    (k.x, k.w) = keep_narrower((a.x, a.w), (p.x, p.w), width);
                    (k.y, k.h) = keep_narrower((a.y, a.h), (p.y, p.h), height);
                    if k == p || (k.x <= p.x && k.y <= p.y) {
                        self.current = Some(Content { area: k, ..c });
                        self.cand = None;
                        return self.current;
                    }
                }
                let c = match self.cand {
                    Some(c) if near(c.area, a) => Candidate {
                        area: a,
                        count: c.count + 1,
                        changed: c.changed || c.sig != s.sig,
                        sig: s.sig,
                    },
                    _ => Candidate {
                        area: a,
                        count: 1,
                        changed: false,
                        sig: s.sig,
                    },
                };
                if c.count >= CONFIRM && c.changed {
                    self.current = Some(Content {
                        width,
                        height,
                        area: a,
                    });
                    self.cand = None;
                } else {
                    self.cand = Some(c);
                }
            }
        }
        self.current
    }
}

/// How often the picture is sampled while someone streams.
pub const EVERY: Duration = Duration::from_secs(2);
/// How long one sample may wait for a picture.
const GRAB_WITHIN: Duration = Duration::from_secs(1);

/// Samples the picture every [`EVERY`] while a viewer streams it (the capture runs then; this
/// never starts it) and hands each sample to the control. A JPEG decode of one frame each
/// time (a few tens of ms on the device's CPU).
pub async fn watch(pipeline: crate::video::Pipeline, ctrl: crate::control::Control) {
    let mut tick = tokio::time::interval(EVERY);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tick.tick().await;
        let st = pipeline.handle().stats();
        if st.h264_viewers + st.mjpeg_viewers == 0 || !st.running {
            continue;
        }
        let Ok(f) = pipeline.grab(GRAB_WITHIN).await else {
            continue;
        };
        let (w, h) = (f.width, f.height);
        let s = tokio::task::spawn_blocking(move || analyse_jpeg(&f.data, w, h))
            .await
            .ok()
            .flatten();
        if let Some(s) = s {
            ctrl.observe_bars(s);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn found(x: u32, w: u32) -> Bars {
        Bars::Found(Rect {
            x,
            y: 0,
            w,
            h: 1080,
        })
    }
    fn s(bars: Bars, sig: u64) -> Sample {
        Sample {
            width: 1920,
            height: 1080,
            bars,
            sig,
        }
    }

    #[test]
    fn bars_count_after_agreeing_samples_of_a_changing_picture() {
        let mut t = Tracker::default();
        // A still picture never confirms (a dark terminal with black margins).
        for _ in 0..5 {
            assert_eq!(t.push(s(found(175, 1570), 1)), None);
        }
        let mut t = Tracker::default();
        assert_eq!(t.push(s(found(175, 1570), 1)), None);
        assert_eq!(t.push(s(found(176, 1568), 2)), None);
        let c = t.push(s(found(175, 1570), 3)).expect("confirmed");
        assert_eq!((c.area.x, c.area.w), (175, 1570));
        // Dark moments and a dark app next to the bar keep it; one sample without bars too.
        assert_eq!(t.push(s(Bars::Black, 4)), Some(c));
        assert_eq!(t.push(s(Bars::Unsure, 4)), Some(c));
        assert_eq!(t.push(s(found(230, 1460), 5)), Some(c));
        assert_eq!(t.push(s(Bars::None, 6)), Some(c));
        // Narrower bars at once.
        assert_eq!(t.push(s(found(170, 1580), 7)).unwrap().area.x, 170);
        // Portrait: a new shape, confirmed like the first.
        assert_eq!(t.push(s(found(586, 748), 8)).unwrap().area.x, 170);
        t.push(s(found(586, 748), 9));
        assert_eq!(t.push(s(found(586, 748), 10)).unwrap().area.x, 586);
        // Two samples without bars drop them; a new frame size forgets them at once.
        t.push(s(Bars::None, 11));
        assert_eq!(t.push(s(Bars::None, 12)), None);
        for i in 0..3 {
            t.push(s(found(175, 1570), i));
        }
        assert!(t.current().is_some());
        let other = Sample {
            width: 1280,
            height: 720,
            bars: Bars::Black,
            sig: 0,
        };
        assert_eq!(t.push(other), None);
    }
}
