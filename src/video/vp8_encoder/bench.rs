// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Ahmet OZER

//! Encoder benchmark (ignored test). Two synthetic scenes, generated frame by
//! frame (generation is not timed):
//!
//! - `desktop`: a desktop with an editor window full of anti-aliased text,
//!   a file window with icons, a taskbar clock; one character typed per
//!   frame, blinking cursor, a moving mouse pointer, the text scrolling up
//!   one line whenever the cursor reaches the bottom (a burst).
//! - `motion`: every pixel changes every frame: moving plasma, a panning
//!   checkerboard and fine noise (a video or a game, the worst case).
//!
//! Environment (all optional):
//! `VP8BENCH_FRAMES` (150), `VP8BENCH_RES` ("1280x720,1920x1080"),
//! `VP8BENCH_SCENES` ("desktop,motion"), `VP8BENCH_CPU` ("-8"),
//! `VP8BENCH_THREADS` (all cores), `VP8BENCH_KBPS` (2500 at 720p, 4000 above),
//! `VP8BENCH_SCREEN` (1),
//! `VP8BENCH_PSNR` (0; 1 = also measure PSNR, in a separate untimed pass),
//! `VP8BENCH_LABEL` (a host name for the result lines), `VP8BENCH_REPEAT` (1; best
//! of N runs by mean), `VP8BENCH_MAXQ` (63), `VP8BENCH_DROP` (0: frame-drop threshold).

use super::*;
use std::time::Instant;

struct Lcg(u64);
impl Lcg {
    fn next(&mut self) -> u32 {
        self.0 = self
            .0
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        (self.0 >> 33) as u32
    }
    fn below(&mut self, n: u32) -> u32 {
        self.next() % n.max(1)
    }
}

const GW: usize = 8;
const GH: usize = 16;

/// 0 = background, 1 = anti-aliased edge, 2 = ink.
fn glyphs(rng: &mut Lcg) -> Vec<[u8; GW * GH]> {
    (0..96)
        .map(|_| {
            let mut g = [0u8; GW * GH];
            let strokes = 2 + rng.below(3);
            for _ in 0..strokes {
                let (x0, y0) = (1 + rng.below(5) as i32, 3 + rng.below(9) as i32);
                let (dx, dy) = match rng.below(4) {
                    0 => (1, 0),
                    1 => (0, 1),
                    2 => (1, 1),
                    _ => (1, -1),
                };
                let len = 3 + rng.below(6) as i32;
                for i in 0..len {
                    let (x, y) = (x0 + dx * i, y0 + dy * i);
                    if (1..7).contains(&x) && (2..14).contains(&y) {
                        g[y as usize * GW + x as usize] = 2;
                    }
                }
            }
            for y in 0..GH {
                for x in 0..GW {
                    if g[y * GW + x] == 0
                        && ((x > 0 && g[y * GW + x - 1] == 2)
                            || (x + 1 < GW && g[y * GW + x + 1] == 2))
                    {
                        g[y * GW + x] = 1;
                    }
                }
            }
            g
        })
        .collect()
}

struct Planes<'a> {
    w: usize,
    h: usize,
    buf: &'a mut [u8],
}
impl Planes<'_> {
    fn rect(&mut self, x0: usize, y0: usize, x1: usize, y1: usize, yuv: (u8, u8, u8)) {
        let (w, h) = (self.w, self.h);
        let (x1, y1) = (x1.min(w), y1.min(h));
        for y in y0..y1 {
            self.buf[y * w + x0..y * w + x1].fill(yuv.0);
        }
        let (u, v) = self.buf[w * h..].split_at_mut(w * h / 4);
        for y in y0 / 2..y1 / 2 {
            u[y * w / 2 + x0 / 2..y * w / 2 + x1 / 2].fill(yuv.1);
            v[y * w / 2 + x0 / 2..y * w / 2 + x1 / 2].fill(yuv.2);
        }
    }
    fn glyph(&mut self, g: &[u8; GW * GH], x0: usize, y0: usize, bg: u8, ink: u8) {
        let aa = ((bg as u16 + ink as u16) / 2) as u8;
        for y in 0..GH {
            if y0 + y >= self.h {
                break;
            }
            for x in 0..GW {
                if x0 + x >= self.w {
                    break;
                }
                self.buf[(y0 + y) * self.w + x0 + x] = match g[y * GW + x] {
                    0 => bg,
                    1 => aa,
                    _ => ink,
                };
            }
        }
    }
}

struct Desktop {
    w: usize,
    h: usize,
    base: Vec<u8>,
    glyphs: Vec<[u8; GW * GH]>,
    rng: Lcg,
    /// Text area of the editor: origin, columns, rows.
    tx: usize,
    ty: usize,
    cols: usize,
    rows: usize,
    col: usize,
    row: usize,
    line_len: usize,
    t: u64,
}

impl Desktop {
    fn new(w: usize, h: usize) -> Self {
        let mut rng = Lcg(0x5eed);
        let glyphs = glyphs(&mut rng);
        let mut base = vec![0u8; w * h * 3 / 2];
        {
            let mut p = Planes {
                w,
                h,
                buf: &mut base,
            };
            for y in 0..h {
                let l = (40 + 50 * y / h) as u8;
                p.rect(0, y, w, y + 1, (l, 150, 110));
            }
            let tb = (h * 96 / 100) & !1;
            p.rect(0, tb, w, h, (50, 128, 128));
            for i in 0..8 {
                let c = (
                    rng.below(200) as u8 + 30,
                    rng.below(200) as u8 + 30,
                    rng.below(200) as u8 + 30,
                );
                p.rect(8 + i * 40, tb + 6, 8 + i * 40 + 28, h - 6, c);
            }
            // Editor window.
            let (ex0, ey0, ex1, ey1) = (
                (w * 6 / 100) & !1,
                (h * 5 / 100) & !1,
                (w * 66 / 100) & !1,
                (h * 88 / 100) & !1,
            );
            p.rect(ex0, ey0, ex1, ey0 + 28, (90, 160, 110));
            p.rect(ex0, ey0 + 28, ex1, ey1, (235, 128, 128));
            // File window with icons and labels.
            let (fx0, fy0, fx1, fy1) = (
                (w * 70 / 100) & !1,
                (h * 10 / 100) & !1,
                (w * 96 / 100) & !1,
                (h * 70 / 100) & !1,
            );
            p.rect(fx0, fy0, fx1, fy0 + 28, (110, 140, 120));
            p.rect(fx0, fy0 + 28, fx1, fy1, (220, 128, 128));
            let mut y = fy0 + 40;
            while y + 72 < fy1 {
                let mut x = fx0 + 12;
                while x + 64 < fx1 {
                    let c = (
                        rng.below(180) as u8 + 40,
                        rng.below(200) as u8 + 30,
                        rng.below(200) as u8 + 30,
                    );
                    p.rect(x + 8, y, x + 56, y + 48, c);
                    for k in 0..6 {
                        let g = glyphs[rng.below(96) as usize];
                        p.glyph(&g, x + 8 + k * GW, y + 52, 220, 30);
                    }
                    x += 72;
                }
                y += 80;
            }
        }
        let (tx, ty) = (w * 6 / 100 + 8, h * 5 / 100 + 36);
        let cols = (w * 60 / 100 - 16) / GW;
        let rows = (h * 83 / 100 - 44) / GH;
        let mut d = Self {
            w,
            h,
            base,
            glyphs,
            rng,
            tx,
            ty,
            cols,
            rows,
            col: 0,
            row: 0,
            line_len: 0,
            t: 0,
        };
        // Pre-filled text, leaving the last few lines empty.
        for r in 0..rows.saturating_sub(4) {
            let n = d.rng.below(cols as u32) as usize;
            for c in 0..n {
                d.put(c, r);
            }
        }
        d.row = rows.saturating_sub(4);
        d.line_len = 10 + d.rng.below((cols - 10) as u32) as usize;
        d
    }

    fn put(&mut self, c: usize, r: usize) {
        let g = self.glyphs[self.rng.below(96) as usize];
        let (w, h) = (self.w, self.h);
        let mut p = Planes {
            w,
            h,
            buf: &mut self.base,
        };
        if self.rng.below(6) == 0 {
            return; // a space
        }
        p.glyph(&g, self.tx + c * GW, self.ty + r * GH, 235, 30);
    }

    fn scroll(&mut self) {
        let w = self.w;
        let (x0, x1) = (self.tx, self.tx + self.cols * GW);
        for r in 0..(self.rows - 1) * GH {
            let (dst, src) = ((self.ty + r) * w, (self.ty + r + GH) * w);
            self.base.copy_within(src + x0..src + x1, dst + x0);
        }
        let last = self.ty + (self.rows - 1) * GH;
        for y in last..last + GH {
            self.base[y * w + x0..y * w + x1].fill(235);
        }
    }

    fn next(&mut self, out: &mut Vec<u8>) {
        self.t += 1;
        let (col, row) = (self.col, self.row);
        self.put(col, row);
        self.col += 1;
        if self.col >= self.line_len {
            self.col = 0;
            self.row += 1;
            self.line_len = 1 + self.rng.below(self.cols as u32) as usize;
            if self.row >= self.rows {
                self.scroll();
                self.row = self.rows - 1;
            }
        }
        if self.t.is_multiple_of(30) {
            let (w, h) = (self.w, self.h);
            let tb = (h * 96 / 100) & !1;
            for k in 0..5 {
                let g = self.glyphs[self.rng.below(96) as usize];
                let mut p = Planes {
                    w,
                    h,
                    buf: &mut self.base,
                };
                p.glyph(&g, w - 60 + k * GW, tb + 8, 50, 220);
            }
        }
        out.clear();
        out.extend_from_slice(&self.base);
        let (w, h) = (self.w, self.h);
        let mut p = Planes { w, h, buf: out };
        if (self.t / 15).is_multiple_of(2) {
            let (x, y) = (self.tx + self.col * GW, self.ty + self.row * GH);
            p.rect(x, y, x + 2, y + GH, (30, 128, 128));
        }
        // Mouse pointer on a Lissajous path, about 6-10 px per frame.
        let t = self.t as f32;
        let px = ((0.5 + 0.4 * (t * 0.013).sin()) * w as f32) as usize;
        let py = ((0.5 + 0.4 * (t * 0.017).cos()) * h as f32) as usize;
        for r in 0..19usize {
            for c in 0..=r.min(11) {
                let (x, y) = (px + c, py + r);
                if x < w && y < h {
                    let edge = c == 0 || c == r.min(11) || r == 18;
                    out[y * w + x] = if edge { 0 } else { 255 };
                }
            }
        }
    }
}

struct Motion {
    w: usize,
    h: usize,
    t: u64,
}

impl Motion {
    fn next(&mut self, out: &mut Vec<u8>) {
        self.t += 1;
        let (w, h, t) = (self.w, self.h, self.t as f32);
        out.resize(w * h * 3 / 2, 0);
        let colx: Vec<f32> = (0..w)
            .map(|x| (x as f32 * 0.021 + t * 0.11).sin())
            .collect();
        let rowy: Vec<f32> = (0..h)
            .map(|y| (y as f32 * 0.033 - t * 0.07).cos())
            .collect();
        let diag: Vec<i32> = (0..w + h)
            .map(|k| (25.0 * (k as f32 * 0.011 + t * 0.05).sin()) as i32)
            .collect();
        let (ox, oy) = (self.t as usize * 3, self.t as usize * 2);
        for y in 0..h {
            let ry = 45.0 * rowy[y];
            let cy = ((y + oy) / 32) & 1;
            let row = &mut out[y * w..(y + 1) * w];
            for (x, px) in row.iter_mut().enumerate() {
                let checker = if (((x + ox) / 32) & 1) ^ cy == 1 {
                    20
                } else {
                    -20
                };
                let n = ((x + ox).wrapping_mul(73856093) ^ (y + oy).wrapping_mul(19349663)) as u32;
                let noise = ((n >> 7) & 7) as i32 - 4;
                let v = 110 + (ry * colx[x]) as i32 + diag[x + y] + checker + noise;
                *px = v.clamp(0, 255) as u8;
            }
        }
        let (u, v) = out[w * h..].split_at_mut(w * h / 4);
        for y in 0..h / 2 {
            let vy = (40.0 * (y as f32 * 0.034 - t * 0.06).cos()) as i32;
            for x in 0..w / 2 {
                u[y * w / 2 + x] =
                    (128 + (40.0 * (x as f32 * 0.026 + t * 0.08).sin()) as i32) as u8;
                v[y * w / 2 + x] = (128 + vy) as u8;
            }
        }
    }
}

enum Scene {
    Desktop(Box<Desktop>),
    Motion(Motion),
}
impl Scene {
    fn new(name: &str, w: usize, h: usize) -> Self {
        match name {
            "desktop" => Scene::Desktop(Box::new(Desktop::new(w, h))),
            _ => Scene::Motion(Motion { w, h, t: 0 }),
        }
    }
    fn next(&mut self, out: &mut Vec<u8>) {
        match self {
            Scene::Desktop(d) => d.next(out),
            Scene::Motion(m) => m.next(out),
        }
    }
}

fn cpu_s() -> f64 {
    // SAFETY: getrusage writes into the zeroed struct.
    let mut ru: libc::rusage = unsafe { std::mem::zeroed() };
    unsafe { libc::getrusage(libc::RUSAGE_SELF, &mut ru) };
    let tv = |t: libc::timeval| t.tv_sec as f64 + t.tv_usec as f64 / 1e6;
    tv(ru.ru_utime) + tv(ru.ru_stime)
}

fn env_or(k: &str, d: &str) -> String {
    std::env::var(k).unwrap_or_else(|_| d.to_string())
}

struct Run {
    times_ms: Vec<f64>,
    cpu_s: f64,
    wall_s: f64,
    bytes: usize,
    keys: usize,
    dropped: usize,
    first_ms: f64,
    psnr: Option<f64>,
}

fn report(
    label: &str,
    enc: &str,
    res: (usize, usize),
    scene: &str,
    kbps: u32,
    frames: usize,
    r: &Run,
) {
    let mut t = r.times_ms.clone();
    t.sort_by(|a, b| a.partial_cmp(b).unwrap());
    let mean = t.iter().sum::<f64>() / t.len() as f64;
    let p95 = t[(t.len() * 95 / 100).min(t.len() - 1)];
    let max = t[t.len() - 1];
    let cpu_ms = r.cpu_s * 1000.0 / t.len() as f64;
    let got_kbps = r.bytes as f64 * 8.0 * 30.0 / frames as f64 / 1000.0;
    println!(
        "RESULT host={label} enc={enc} res={}x{} scene={scene} target_kbps={kbps} \
         mean_ms={mean:.2} p95_ms={p95:.2} max_ms={max:.2} first_ms={:.1} cpu_ms_per_frame={cpu_ms:.2} \
         cpu_pct_at_30fps={:.0} cores_busy={:.2} kbps={got_kbps:.0} keys={} dropped={} psnr={}",
        res.0,
        res.1,
        r.first_ms,
        cpu_ms * 30.0 / 10.0,
        r.cpu_s / r.wall_s,
        r.keys,
        r.dropped,
        r.psnr.map(|p| format!("{p:.2}")).unwrap_or("-".into())
    );
}

#[allow(clippy::too_many_arguments)]
fn run_vp8(
    scene: &str,
    w: usize,
    h: usize,
    frames: usize,
    kbps: u32,
    cpu: i32,
    threads: u32,
    screen: u32,
    psnr: bool,
) -> Run {
    let maxq: u32 = env_or("VP8BENCH_MAXQ", "63").parse().unwrap();
    let drop: u32 = env_or("VP8BENCH_DROP", "0").parse().unwrap();
    let mut e = Raw::new(Params {
        width: w as u32,
        height: h as u32,
        fps: 30,
        kbps,
        threads,
        cpu_used: cpu,
        screen_content: screen,
        kf_max_dist: 0,
        drop_frame_thresh: drop,
        psnr: psnr as u32,
        max_quantizer: maxq,
    })
    .unwrap();
    let mut s = Scene::new(scene, w, h);
    let mut buf = Vec::new();
    let mut r = Run {
        times_ms: vec![],
        cpu_s: 0.0,
        wall_s: 0.0,
        bytes: 0,
        keys: 0,
        dropped: 0,
        first_ms: 0.0,
        psnr: None,
    };
    let mut psum = 0.0;
    let mut pn = 0;
    for i in 0..frames {
        s.next(&mut buf);
        let (y, rest) = buf.split_at(w * h);
        let (u, v) = rest.split_at(w * h / 4);
        let (c0, t0) = (cpu_s(), Instant::now());
        let (pk, p) = e
            .encode(y, w, u, w / 2, v, w / 2, i as i64 * 3000, 3000, false)
            .unwrap();
        let ms = t0.elapsed().as_secs_f64() * 1000.0;
        let c = cpu_s() - c0;
        if let Some(p) = p {
            psum += p;
            pn += 1;
        }
        if pk.is_empty() {
            r.dropped += 1;
        }
        for p in &pk {
            r.bytes += p.data.len();
            r.keys += p.key as usize;
        }
        if i == 0 {
            r.first_ms = ms;
        } else {
            r.times_ms.push(ms);
            r.cpu_s += c;
            r.wall_s += ms / 1000.0;
        }
    }
    if pn > 0 {
        r.psnr = Some(psum / pn as f64);
    }
    r
}

/// The run with the lowest mean encode time (other load on the host only
/// ever makes a run slower).
fn best(runs: impl Iterator<Item = Run>) -> Run {
    let mean = |r: &Run| r.times_ms.iter().sum::<f64>() / r.times_ms.len() as f64;
    runs.min_by(|a, b| mean(a).partial_cmp(&mean(b)).unwrap())
        .unwrap()
}

#[test]
#[ignore = "benchmark; run with --ignored --nocapture"]
fn vp8bench() {
    let frames: usize = env_or("VP8BENCH_FRAMES", "150").parse().unwrap();
    let label = env_or("VP8BENCH_LABEL", "host");
    let cores = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(1);
    let threads: u32 = env_or("VP8BENCH_THREADS", &cores.to_string())
        .parse()
        .unwrap();
    let screen: u32 = env_or("VP8BENCH_SCREEN", "1").parse().unwrap();
    let psnr = env_or("VP8BENCH_PSNR", "0") == "1";
    let kbps_env = std::env::var("VP8BENCH_KBPS").ok();
    let repeat: usize = env_or("VP8BENCH_REPEAT", "1").parse().unwrap();
    println!(
        "libvpx {} build config: {}\ncores {cores}, vp8 threads {threads}, screen_content {screen}, {frames} frames per run",
        vpx_sys::version(),
        vpx_sys::build_config()
    );
    for res in env_or("VP8BENCH_RES", "1280x720,1920x1080").split(',') {
        let (w, h) = res.split_once('x').unwrap();
        let (w, h): (usize, usize) = (w.parse().unwrap(), h.parse().unwrap());
        let kbps: u32 = kbps_env
            .as_deref()
            .map(|k| k.parse().unwrap())
            .unwrap_or(if h <= 720 { 2500 } else { 4000 });
        for scene in env_or("VP8BENCH_SCENES", "desktop,motion").split(',') {
            for cpu in env_or("VP8BENCH_CPU", "-8").split(',') {
                let cpu: i32 = cpu.parse().unwrap();
                let mut r = best(
                    (0..repeat)
                        .map(|_| run_vp8(scene, w, h, frames, kbps, cpu, threads, screen, false)),
                );
                let enc = format!("vp8/cpu{cpu}/t{threads}");
                if psnr {
                    r.psnr = run_vp8(scene, w, h, frames, kbps, cpu, threads, screen, true).psnr;
                }
                report(&label, &enc, (w, h), scene, kbps, frames, &r);
            }
        }
    }
}

/// Writes the first frames of each scene as I420 files (for eyeballing the
/// patterns): `VP8BENCH_DUMP=<dir>`.
#[test]
#[ignore = "debug helper"]
fn vp8bench_dump_scenes() {
    let Ok(dir) = std::env::var("VP8BENCH_DUMP") else {
        return;
    };
    for scene in ["desktop", "motion"] {
        let mut s = Scene::new(scene, 1280, 720);
        let mut buf = Vec::new();
        for i in 0..45 {
            s.next(&mut buf);
            if i == 44 {
                std::fs::write(format!("{dir}/{scene}_1280x720.i420"), &buf).unwrap();
            }
        }
    }
}
