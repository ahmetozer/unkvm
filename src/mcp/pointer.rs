// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Ahmet OZER

//! Where the target's picture is in a screenshot, and the timed report sequences of the MCP
//! mouse tools.
//!
//! A source whose shape differs from the capture mode arrives letterboxed: an iPad mirrored
//! over HDMI is a 4:3-ish picture with black bars left and right in a 1920x1080 frame. The
//! absolute pointer spans the target's own screen, which is the picture inside the bars, so a
//! screenshot pixel is mapped through that picture's rectangle. The bars are found on the
//! screenshot itself (as the web page's `bars.ts` does on its samples).
//!
//! The sequences are built as plain lists of (wait, event) so the order and timing are
//! testable, then played with [`play`].

use crate::hid::{HidEvent, MouseButton};
use std::time::Duration;

/// A rectangle of the screenshot, pixels.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Area {
    pub x: u32,
    pub y: u32,
    pub w: u32,
    pub h: u32,
}

/// The last screenshot of a session: its size and the part the pointer reaches.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Screen {
    pub width: u32,
    pub height: u32,
    pub area: Area,
}

impl Screen {
    /// No bars: the pointer spans the whole picture.
    pub fn full(width: u32, height: u32) -> Self {
        Self {
            width,
            height,
            area: Area {
                x: 0,
                y: 0,
                w: width,
                h: height,
            },
        }
    }

    pub fn has_bars(&self) -> bool {
        self.area.w < self.width || self.area.h < self.height
    }

    /// Whether the pixel is on the picture the pointer reaches.
    pub fn contains(&self, x: f64, y: f64) -> bool {
        let a = self.area;
        x >= f64::from(a.x)
            && y >= f64::from(a.y)
            && x < f64::from(a.x + a.w)
            && y < f64::from(a.y + a.h)
    }

    /// A pixel (fractions allowed) as the HID's absolute range, through the picture's area.
    /// Points outside it are pinned to its edge.
    pub fn wire(&self, x: f64, y: f64) -> (i16, i16) {
        let a = self.area;
        (
            norm_to_wire((x + 0.5 - f64::from(a.x)) / f64::from(a.w.max(1))),
            norm_to_wire((y + 0.5 - f64::from(a.y)) / f64::from(a.h.max(1))),
        )
    }

    /// Checks that a point given by the AI is inside the screenshot and on the picture.
    pub fn check(&self, x: u64, y: u64) -> Result<(u32, u32), String> {
        let (w, h) = (self.width, self.height);
        if x >= u64::from(w) || y >= u64::from(h) {
            return Err(format!("{x},{y} is outside the {w}x{h} screen"));
        }
        if !self.contains(x as f64, y as f64) {
            return Err(format!(
                "{x},{y} is on the black bars around the target's picture; the pointer reaches \
                 only {}",
                self.describe_area()
            ));
        }
        Ok((x as u32, y as u32))
    }

    /// `x 175..1744, y 0..1079` (inclusive pixel ranges).
    pub fn describe_area(&self) -> String {
        let a = self.area;
        format!("x {}..{}, y {}..{}", a.x, a.x + a.w - 1, a.y, a.y + a.h - 1)
    }
}

fn norm_to_wire(n: f64) -> i16 {
    let n = if n.is_finite() {
        n.clamp(0.0, 1.0)
    } else {
        0.5
    };
    (n * 65535.0 - 32768.0).round().clamp(-32768.0, 32767.0) as i16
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
    Found(Area),
}

/// A pixel at or below this luma is black (noisy JPEG black stays below it); as `bars.ts`.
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
    Bars::Found(Area { x, y, w: cw, h: ch })
}

/// Finds bars in a JPEG screenshot. A picture that does not decode is [`Bars::Unsure`].
pub fn find_bars_jpeg(jpeg: &[u8]) -> Bars {
    let mut out = Vec::new();
    match crate::video::jpeg::MjpegDecoder::new().decode_i420(jpeg, &mut out) {
        Ok(d) => find_bars(&out, d.width as usize, d.width, d.height),
        Err(_) => Bars::Unsure,
    }
}

/// A pixel brighter than this is not black (limited-range black is 16, a dark app's about 5).
const LIT_LUMA: u8 = 40;
/// This share of such pixels is a picture: a sleeping screen has none but noise.
const LIT_SHARE: f64 = 0.005;

/// Whether the JPEG shows anything but black.
pub fn lit_jpeg(jpeg: &[u8]) -> bool {
    let mut out = Vec::new();
    match crate::video::jpeg::MjpegDecoder::new().decode_i420(jpeg, &mut out) {
        Ok(d) => lit(&out[..d.width as usize * d.height as usize]),
        Err(_) => false,
    }
}

fn lit(luma: &[u8]) -> bool {
    let n = luma.iter().filter(|&&y| y > LIT_LUMA).count();
    n > 0 && n as f64 >= LIT_SHARE * luma.len() as f64
}

/// A bar found wider than the previous one by at most this share of the frame is dark content
/// next to the bar, not a new bar: the previous (narrower) one stays. More is a new source shape
/// (a tablet turned to portrait).
const BAR_GROWTH: f64 = 0.04;

/// One axis of [`next_screen`]: the new bar, or the previous one when the new is only a little
/// wider. `(start, length)` of the picture.
fn keep_narrower(new: (u32, u32), prev: (u32, u32), n: u32) -> (u32, u32) {
    if new.0 > prev.0 && f64::from(new.0 - prev.0) <= BAR_GROWTH * f64::from(n) {
        prev
    } else {
        new
    }
}

/// The screen of a new screenshot of `width` x `height` given what it shows and the previous
/// screen (this session's, else any session's): a picture that is black or unclear keeps the
/// previous bars of a frame of the same size (a dark moment on the target does not move the
/// mapping), and bars that only grew a little keep the previous ones (a dark app next to a bar
/// looks like bar; the narrowest seen is the real one).
pub fn next_screen(width: u32, height: u32, bars: Bars, prev: Option<Screen>) -> Screen {
    let prev = prev.filter(|p| p.width == width && p.height == height);
    match bars {
        Bars::Found(mut a) => {
            if let Some(p) = prev.filter(|p| p.has_bars()) {
                let p = p.area;
                (a.x, a.w) = keep_narrower((a.x, a.w), (p.x, p.w), width);
                (a.y, a.h) = keep_narrower((a.y, a.h), (p.y, p.h), height);
            }
            // The decoder rounds odd sizes down to even: keep the area inside the frame.
            a.w = a.w.min(width.saturating_sub(a.x)).max(1);
            a.h = a.h.min(height.saturating_sub(a.y)).max(1);
            Screen {
                width,
                height,
                area: a,
            }
        }
        Bars::None => Screen::full(width, height),
        Bars::Black | Bars::Unsure => prev.unwrap_or(Screen::full(width, height)),
    }
}

/// One report of a sequence, sent after waiting `wait`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Step {
    pub wait: Duration,
    pub ev: HidEvent,
}

fn step(wait: Duration, ev: HidEvent) -> Step {
    Step { wait, ev }
}

/// Timing of the mouse sequences. A click is what a hand does: the pointer arrives with a few
/// moves (not a single jump), rests, the button is held about a tenth of a second. iPadOS acts
/// on nothing shorter or sooner (see docs/mcp.md).
pub mod timing {
    use std::time::Duration;
    /// Moves of the arrival glide, and the time between them.
    pub const GLIDE_STEPS: u32 = 8;
    /// A browser's move rate (one per frame at 60 Hz).
    pub const GLIDE_STEP: Duration = Duration::from_millis(16);
    /// How far before the target the glide starts, pixels of the screenshot (up and left).
    pub const GLIDE_FROM: f64 = 40.0;
    /// Rest after arriving, before the press.
    pub const SETTLE: Duration = Duration::from_millis(150);
    /// Press to release.
    pub const HOLD: Duration = Duration::from_millis(120);
    /// Release to the next press of a double or triple click.
    pub const GAP: Duration = Duration::from_millis(120);
    /// A drag holds the button this long before it moves, and after the last move.
    pub const DRAG_HOLD: Duration = Duration::from_millis(80);
    /// Between the wheel steps of a scroll.
    pub const WHEEL_STEP: Duration = Duration::from_millis(25);
}

/// The arrival at `(x, y)`: a short glide from up-left (kept on the picture), ending exactly on
/// the point, then the rest before a press.
pub fn arrive(screen: &Screen, x: f64, y: f64) -> Vec<Step> {
    let a = screen.area;
    let sx = (x - timing::GLIDE_FROM).max(f64::from(a.x));
    let sy = (y - timing::GLIDE_FROM).max(f64::from(a.y));
    let n = timing::GLIDE_STEPS;
    let mut v = Vec::with_capacity(n as usize + 1);
    for k in 0..=n {
        let t = f64::from(k) / f64::from(n);
        let (px, py) = if k == n {
            (x, y)
        } else {
            (sx + (x - sx) * t, sy + (y - sy) * t)
        };
        let (wx, wy) = screen.wire(px, py);
        let wait = if k == 0 {
            Duration::ZERO
        } else {
            timing::GLIDE_STEP
        };
        v.push(step(wait, HidEvent::MouseAbs { x: wx, y: wy }));
    }
    v
}

/// A click: the arrival when `at` is given, then `count` presses of `button`.
///
/// Like the web page's press, each press at a point goes right after a report of that point
/// (the page sends the pointer's position with every press).
pub fn click_plan(
    screen: &Screen,
    at: Option<(u32, u32)>,
    button: MouseButton,
    count: u32,
    settle: Duration,
    hold: Duration,
) -> Vec<Step> {
    let mut v = Vec::new();
    let mut wait = Duration::ZERO;
    let mut here = None;
    if let Some((x, y)) = at {
        v.extend(arrive(screen, f64::from(x), f64::from(y)));
        wait = settle;
        let (wx, wy) = screen.wire(f64::from(x), f64::from(y));
        here = Some(HidEvent::MouseAbs { x: wx, y: wy });
    }
    for i in 0..count.max(1) {
        if i > 0 {
            wait = timing::GAP;
        }
        if let Some(h) = here {
            v.push(step(wait, h));
            wait = Duration::ZERO;
        }
        v.push(step(wait, HidEvent::MouseButton { button, down: true }));
        v.push(step(
            hold,
            HidEvent::MouseButton {
                button,
                down: false,
            },
        ));
    }
    v
}

/// Most points a drag may send (interpolated ones included).
pub const MAX_DRAG_REPORTS: usize = 20_000;
/// Longest a drag may take.
pub const MAX_DRAG_TIME: Duration = Duration::from_secs(60);

/// A drag along `path` (at least two points, each on the picture): arrive at the first, press,
/// move through every point with interpolated moves at most `spacing` pixels apart, `every`
/// between moves, release at the last.
pub fn drag_plan(
    screen: &Screen,
    path: &[(u32, u32)],
    button: MouseButton,
    spacing: f64,
    every: Duration,
) -> Result<Vec<Step>, String> {
    if path.len() < 2 {
        return Err("a drag needs at least two points".into());
    }
    let spacing = spacing.max(1.0);
    let mut moves = 0usize;
    for w in path.windows(2) {
        let dx = f64::from(w[1].0) - f64::from(w[0].0);
        let dy = f64::from(w[1].1) - f64::from(w[0].1);
        moves += ((dx.hypot(dy) / spacing).ceil() as usize).max(1);
    }
    if moves > MAX_DRAG_REPORTS || every * (moves as u32) > MAX_DRAG_TIME {
        return Err(format!(
            "the drag would take {moves} moves of {} ms: at most {MAX_DRAG_REPORTS} moves and {} \
             s; use fewer points, a larger spacing or a shorter step_ms",
            every.as_millis(),
            MAX_DRAG_TIME.as_secs()
        ));
    }
    let (x0, y0) = (f64::from(path[0].0), f64::from(path[0].1));
    let mut v = arrive(screen, x0, y0);
    v.push(step(
        timing::SETTLE,
        HidEvent::MouseButton { button, down: true },
    ));
    let mut first = true;
    for w in path.windows(2) {
        let (ax, ay) = (f64::from(w[0].0), f64::from(w[0].1));
        let (bx, by) = (f64::from(w[1].0), f64::from(w[1].1));
        let n = (((bx - ax).hypot(by - ay) / spacing).ceil() as u32).max(1);
        for k in 1..=n {
            let t = f64::from(k) / f64::from(n);
            let (px, py) = if k == n {
                (bx, by)
            } else {
                (ax + (bx - ax) * t, ay + (by - ay) * t)
            };
            let (wx, wy) = screen.wire(px, py);
            let wait = if first { timing::DRAG_HOLD } else { every };
            first = false;
            v.push(step(wait, HidEvent::MouseAbs { x: wx, y: wy }));
        }
    }
    v.push(step(
        timing::DRAG_HOLD,
        HidEvent::MouseButton {
            button,
            down: false,
        },
    ));
    Ok(v)
}

/// Plays a sequence. A button left down (the call was cancelled midway) is released on drop.
pub async fn play(ctrl: &crate::control::Control, plan: &[Step]) {
    struct Held<'a>(&'a crate::control::Control, Vec<MouseButton>);
    impl Drop for Held<'_> {
        fn drop(&mut self) {
            for &button in &self.1 {
                self.0.inject(HidEvent::MouseButton {
                    button,
                    down: false,
                });
            }
        }
    }
    let mut held = Held(ctrl, Vec::new());
    for s in plan {
        if !s.wait.is_zero() {
            tokio::time::sleep(s.wait).await;
        }
        if let HidEvent::MouseButton { button, down } = s.ev {
            held.1.retain(|&b| b != button);
            if down {
                held.1.push(button);
            }
        }
        ctrl.inject(s.ev);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn plane(w: u32, h: u32, area: Area, lit: u8) -> Vec<u8> {
        let mut v = vec![0u8; (w * h) as usize];
        for y in area.y..area.y + area.h {
            for x in area.x..area.x + area.w {
                // Content with some dark texture, still lit on every line.
                v[(y * w + x) as usize] = if (x + y) % 7 == 0 { 5 } else { lit };
            }
        }
        v
    }

    #[test]
    fn pillarbox_letterbox_and_none() {
        // iPad mirrored: 1920x1080 with bars 177 and 175 wide.
        let ipad = Area {
            x: 177,
            y: 0,
            w: 1568,
            h: 1080,
        };
        let p = plane(1920, 1080, ipad, 200);
        let Bars::Found(a) = find_bars(&p, 1920, 1920, 1080) else {
            panic!("bars expected");
        };
        // The smaller bar on both sides: centred.
        assert_eq!(
            a,
            Area {
                x: 175,
                y: 0,
                w: 1570,
                h: 1080
            }
        );
        // Letterbox: bars top and bottom.
        let wide = Area {
            x: 0,
            y: 60,
            w: 1280,
            h: 600,
        };
        let p = plane(1280, 720, wide, 150);
        assert_eq!(find_bars(&p, 1280, 1280, 720), Bars::Found(wide));
        // Both.
        let boxed = Area {
            x: 100,
            y: 50,
            w: 1080,
            h: 620,
        };
        let p = plane(1280, 720, boxed, 150);
        assert_eq!(find_bars(&p, 1280, 1280, 720), Bars::Found(boxed));
        // None.
        let full = Area {
            x: 0,
            y: 0,
            w: 1280,
            h: 720,
        };
        let p = plane(1280, 720, full, 90);
        assert_eq!(find_bars(&p, 1280, 1280, 720), Bars::None);
        // Black, one-sided, and a stride wider than the picture.
        assert_eq!(
            find_bars(&vec![0; 1280 * 720], 1280, 1280, 720),
            Bars::Black
        );
        let one = Area {
            x: 200,
            y: 0,
            w: 1080,
            h: 720,
        };
        assert_eq!(
            find_bars(&plane(1280, 720, one, 90), 1280, 1280, 720),
            Bars::None
        );
        let mut wide_stride = vec![0u8; 1300 * 720];
        let src = plane(1280, 720, boxed, 150);
        for y in 0..720 {
            wide_stride[y * 1300..y * 1300 + 1280].copy_from_slice(&src[y * 1280..y * 1280 + 1280]);
        }
        assert_eq!(find_bars(&wide_stride, 1300, 1280, 720), Bars::Found(boxed));
    }

    /// The frame of the field test: an iPad in dark mode mirrored at 1920x1080, bars 177 and
    /// 175 wide at level 0, the picture's background #050505, a status bar line at the top,
    /// a bright picture-in-picture video at the bottom left (inset from the edge), and nothing
    /// lit near the right edge.
    fn dark_ipad(background: u8) -> Vec<u8> {
        let (w, h) = (1920usize, 1080usize);
        let mut v = vec![0u8; w * h];
        let mut fill = |x0: usize, x1: usize, y0: usize, y1: usize, l: u8| {
            for y in y0..y1 {
                v[y * w + x0..y * w + x1].fill(l);
            }
        };
        fill(177, 1745, 0, 1080, background);
        fill(205, 300, 12, 30, 230);
        fill(1500, 1560, 12, 30, 230);
        fill(700, 1200, 200, 260, 220);
        fill(200, 620, 700, 1000, 170);
        v
    }

    #[test]
    fn a_dark_app_next_to_the_bars() {
        let p = dark_ipad(5);
        let Bars::Found(a) = find_bars(&p, 1920, 1920, 1080) else {
            panic!("bars expected");
        };
        assert_eq!((a.x, a.w, a.y, a.h), (175, 1570, 0, 1080));
        // Through a JPEG.
        let mut i420 = p.clone();
        i420.resize(1920 * 1080 * 3 / 2, 128);
        let jpeg = crate::video::jpeg_enc::JpegEncoder::new(80)
            .encode_i420(&i420, 1920, 1080)
            .unwrap();
        let Bars::Found(a) = find_bars_jpeg(&jpeg) else {
            panic!("bars expected");
        };
        assert!(a.x.abs_diff(175) <= 3 && a.w.abs_diff(1570) <= 6, "{a:?}");
        assert_eq!((a.y, a.h), (0, 1080));
        // Content as black as the bars: the narrower side (the video, 23 px in) is the bar for
        // this picture alone, and the session's earlier, narrower bars stay.
        let Bars::Found(dark) = find_bars(&dark_ipad(0), 1920, 1920, 1080) else {
            panic!("bars expected");
        };
        assert_eq!(dark.x, 200);
        let before = Screen {
            width: 1920,
            height: 1080,
            area: Area {
                x: 175,
                y: 0,
                w: 1570,
                h: 1080,
            },
        };
        assert_eq!(
            next_screen(1920, 1080, Bars::Found(dark), Some(before)),
            before
        );
    }

    #[test]
    fn bars_from_a_jpeg() {
        let (w, h) = (640u32, 360u32);
        let area = Area {
            x: 80,
            y: 0,
            w: 480,
            h: 360,
        };
        let mut i420 = plane(w, h, area, 180);
        i420.resize((w * h * 3 / 2) as usize, 128);
        let jpeg = crate::video::jpeg_enc::JpegEncoder::new(80)
            .encode_i420(&i420, w, h)
            .expect("encoded");
        let Bars::Found(a) = find_bars_jpeg(&jpeg) else {
            panic!("bars expected");
        };
        // JPEG blocks blur the edge by a pixel or two.
        assert!(a.x.abs_diff(80) <= 2 && a.w.abs_diff(480) <= 4, "{a:?}");
        assert_eq!((a.y, a.h), (0, 360));
        assert_eq!(find_bars_jpeg(b"not a jpeg"), Bars::Unsure);
    }

    #[test]
    fn mapping_through_the_area() {
        // The iPad case of the field test: 1305 must be 1305 on the target, not 1243.
        let s = Screen {
            width: 1920,
            height: 1080,
            area: Area {
                x: 177,
                y: 0,
                w: 1568,
                h: 1080,
            },
        };
        let (x, _) = s.wire(1305.0, 0.0);
        let n = (f64::from(x) + 32768.0) / 65535.0;
        let landed = 177.0 + n * 1568.0;
        assert!((landed - 1305.5).abs() < 0.1, "{landed}");
        // The picture's edges are the range's ends.
        assert!(s.wire(177.0, 0.0).0 < -32700);
        assert!(s.wire(1744.0, 1079.0).0 > 32700 && s.wire(1744.0, 1079.0).1 > 32700);
        assert!(s
            .check(176, 10)
            .unwrap_err()
            .contains("x 177..1744, y 0..1079"));
        assert!(s.check(1745, 10).is_err());
        assert_eq!(s.check(177, 10), Ok((177, 10)));
        assert!(s.check(1920, 0).unwrap_err().contains("outside"));
        // Letterbox (vertical).
        let l = Screen {
            width: 1280,
            height: 720,
            area: Area {
                x: 0,
                y: 60,
                w: 1280,
                h: 600,
            },
        };
        assert!(l.check(10, 59).is_err());
        assert!(
            (l.wire(0.0, 359.5).1).abs() <= 1,
            "the middle of the picture"
        );
        // No bars: exactly the old full-frame mapping.
        let f = Screen::full(1920, 1080);
        assert!(!f.has_bars());
        for x in [0u32, 1, 959, 1305, 1919] {
            let old = ((f64::from(x) + 0.5) / 1920.0 * 65535.0 - 32768.0).round() as i16;
            assert_eq!(f.wire(f64::from(x), 0.0).0, old);
        }
    }

    #[test]
    fn a_dark_moment_keeps_the_bars() {
        let bars = Area {
            x: 177,
            y: 0,
            w: 1566,
            h: 1080,
        };
        let s = next_screen(1920, 1080, Bars::Found(bars), None);
        assert_eq!(s.area, bars);
        assert_eq!(next_screen(1920, 1080, Bars::Black, Some(s)), s);
        assert_eq!(next_screen(1920, 1080, Bars::Unsure, Some(s)), s);
        assert_eq!(
            next_screen(1280, 720, Bars::Unsure, Some(s)),
            Screen::full(1280, 720)
        );
        assert_eq!(
            next_screen(1920, 1080, Bars::None, Some(s)),
            Screen::full(1920, 1080)
        );
        // Narrower bars are taken at once; much wider ones are a new shape (portrait).
        let narrower = Area {
            x: 170,
            y: 0,
            w: 1580,
            h: 1080,
        };
        assert_eq!(
            next_screen(1920, 1080, Bars::Found(narrower), Some(s)).area,
            narrower
        );
        let portrait = Area {
            x: 586,
            y: 0,
            w: 748,
            h: 1080,
        };
        assert_eq!(
            next_screen(1920, 1080, Bars::Found(portrait), Some(s)).area,
            portrait
        );
        // An odd frame: the decoder's even size never leaves the area outside it.
        let odd = next_screen(
            1919,
            1079,
            Bars::Found(Area {
                x: 0,
                y: 100,
                w: 1920,
                h: 880,
            }),
            None,
        );
        assert_eq!(odd.area.w, 1919);
    }

    fn btn(down: bool) -> HidEvent {
        HidEvent::MouseButton {
            button: MouseButton::Left,
            down,
        }
    }

    #[test]
    fn a_click_arrives_rests_and_holds() {
        let s = Screen::full(1000, 1000);
        let p = click_plan(
            &s,
            Some((500, 400)),
            MouseButton::Left,
            1,
            timing::SETTLE,
            timing::HOLD,
        );
        let n = timing::GLIDE_STEPS as usize + 1;
        assert_eq!(p.len(), n + 3);
        // Several moves, ending exactly on the point, none of them after the press.
        assert!(p[..n]
            .iter()
            .all(|s| matches!(s.ev, HidEvent::MouseAbs { .. })));
        let (wx, wy) = s.wire(500.0, 400.0);
        assert_eq!(p[n - 1].ev, HidEvent::MouseAbs { x: wx, y: wy });
        assert_ne!(p[0].ev, p[n - 1].ev, "a glide, not a jump");
        assert!(p[1..n].iter().all(|s| s.wait == timing::GLIDE_STEP));
        // The point again right before the press, as the page sends it.
        assert_eq!(
            p[n],
            step(timing::SETTLE, HidEvent::MouseAbs { x: wx, y: wy })
        );
        assert_eq!(p[n + 1], step(Duration::ZERO, btn(true)));
        assert_eq!(p[n + 2], step(timing::HOLD, btn(false)));
        assert!(timing::SETTLE >= Duration::from_millis(100));
        assert!(
            timing::HOLD >= Duration::from_millis(50) && timing::HOLD <= Duration::from_millis(150)
        );

        // Double click where the pointer is: no move, presses apart by the gap.
        let p = click_plan(&s, None, MouseButton::Left, 2, timing::SETTLE, timing::HOLD);
        assert_eq!(
            p,
            vec![
                step(Duration::ZERO, btn(true)),
                step(timing::HOLD, btn(false)),
                step(timing::GAP, btn(true)),
                step(timing::HOLD, btn(false)),
            ]
        );
        // The glide stays on the picture: near its top-left corner it starts on the corner.
        let ipad = Screen {
            width: 1920,
            height: 1080,
            area: Area {
                x: 177,
                y: 0,
                w: 1568,
                h: 1080,
            },
        };
        let p = click_plan(
            &ipad,
            Some((180, 2)),
            MouseButton::Left,
            1,
            timing::SETTLE,
            Duration::from_millis(800),
        );
        assert_eq!(
            p.last().unwrap().wait,
            Duration::from_millis(800),
            "hold_ms"
        );
        let (cx, cy) = ipad.wire(177.0, 0.0);
        assert_eq!(p[0].ev, HidEvent::MouseAbs { x: cx, y: cy });
    }

    #[test]
    fn a_drag_holds_the_button_along_the_path() {
        let s = Screen::full(1000, 1000);
        let path = [(100, 100), (160, 100), (160, 130)];
        let p = drag_plan(&s, &path, MouseButton::Left, 10.0, Duration::from_millis(8)).unwrap();
        let down = p.iter().position(|s| s.ev == btn(true)).unwrap();
        let up = p.iter().position(|s| s.ev == btn(false)).unwrap();
        assert_eq!(up, p.len() - 1);
        // Arrive at the first point before the press.
        let (fx, fy) = s.wire(100.0, 100.0);
        assert_eq!(p[down - 1].ev, HidEvent::MouseAbs { x: fx, y: fy });
        assert_eq!(p[down].wait, timing::SETTLE);
        // 60 px in 6 moves, 30 px in 3, ending on each corner.
        let moves: Vec<_> = p[down + 1..up].iter().collect();
        assert_eq!(moves.len(), 9);
        assert_eq!(moves[0].wait, timing::DRAG_HOLD);
        assert!(moves[1..]
            .iter()
            .all(|s| s.wait == Duration::from_millis(8)));
        let (cx, cy) = s.wire(160.0, 100.0);
        assert_eq!(moves[5].ev, HidEvent::MouseAbs { x: cx, y: cy });
        let (ex, ey) = s.wire(160.0, 130.0);
        assert_eq!(moves[8].ev, HidEvent::MouseAbs { x: ex, y: ey });
        // No step is longer than the spacing.
        let xs: Vec<i32> = moves
            .iter()
            .map(|s| match s.ev {
                HidEvent::MouseAbs { x, .. } => i32::from(x),
                _ => unreachable!(),
            })
            .collect();
        let px = 65535.0 / 1000.0;
        assert!(xs
            .windows(2)
            .all(|w| f64::from((w[1] - w[0]).abs()) <= 10.0 * px + 1.0));
        assert_eq!(p[up].wait, timing::DRAG_HOLD);

        assert!(drag_plan(&s, &path[..1], MouseButton::Left, 5.0, Duration::ZERO).is_err());
        // Too long: refused before anything is sent.
        let far = [(0, 0), (999, 999), (0, 0), (999, 999)];
        assert!(drag_plan(&s, &far, MouseButton::Left, 1.0, Duration::from_millis(20)).is_err());
    }
}
