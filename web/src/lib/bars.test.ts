// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Ahmet OZER

import { describe, expect, it } from 'vitest';
import { BarTracker, analyse, contentAspect, snapAspect, type Pixels, type Sample } from './bars';
import { loadMeasured, resolveShape, saveMeasured, type ShapePref } from './shape';

type Rgb = [number, number, number];
interface Spec {
  w?: number;
  h?: number;
  l?: number;
  r?: number;
  t?: number;
  b?: number;
  /** The picture's pixel at (x, y) inside the whole frame. */
  content?: (x: number, y: number, seed: number) => Rgb;
  /** Noise amplitude in the bars (JPEG). */
  noise?: number;
  seed?: number;
}
const lit = (x: number, y: number, seed: number): Rgb => {
  const v = 60 + ((x * 7 + y * 13 + seed * 29) % 180);
  return [v, 255 - v, (v * 3) % 255];
};
function frame(o: Spec = {}): Pixels {
  const w = o.w ?? 160;
  const h = o.h ?? 90;
  const { l = 0, r = 0, t = 0, b = 0, noise = 0, seed = 0 } = o;
  const content = o.content ?? lit;
  const d = new Uint8ClampedArray(w * h * 4);
  for (let y = 0; y < h; y++) {
    for (let x = 0; x < w; x++) {
      const bar = x < l || x >= w - r || y < t || y >= h - b;
      const n = noise ? ((x * 31 + y * 17) % (noise + 1)) : 0;
      const c: Rgb = bar ? [n, n, n] : content(x, y, seed);
      const i = (y * w + x) * 4;
      d[i] = c[0];
      d[i + 1] = c[1];
      d[i + 2] = c[2];
      d[i + 3] = 255;
    }
  }
  return { width: w, height: h, data: d };
}
const kind = (o: Spec) => analyse(frame(o)).kind;

describe('analyse', () => {
  it('finds a pillarbox and a letterbox, and the shape of the picture inside', () => {
    // 4:3 picture inside a 16:9 frame: 160x90, picture 120x90 -> bars of 20.
    const p = analyse(frame({ l: 20, r: 20 })) as Extract<Sample, { kind: 'bars' }>;
    expect(p).toMatchObject({ kind: 'bars', l: 20, r: 20, t: 0, b: 0 });
    expect(contentAspect(p)).toBeCloseTo(4 / 3);
    // 16:9 picture inside a 4:3 frame (160x120): bars of 15 top and bottom.
    const l = analyse(frame({ h: 120, t: 15, b: 15 })) as Extract<Sample, { kind: 'bars' }>;
    expect(l).toMatchObject({ kind: 'bars', t: 15, b: 15 });
    expect(contentAspect(l)).toBeCloseTo(16 / 9);
  });
  it('no bars: none', () => {
    expect(kind({})).toBe('none');
  });
  it('an all-black picture (sleeping target) says nothing, also with noise', () => {
    expect(kind({ content: () => [0, 0, 0] })).toBe('black');
    expect(kind({ content: () => [4, 5, 6], l: 20, r: 20 })).toBe('black');
  });
  it('near-black JPEG noise in the bars still counts as bars', () => {
    expect(kind({ l: 20, r: 20, noise: 14 })).toBe('bars');
  });
  it('bars that are not dark enough are not bars', () => {
    expect(kind({ l: 20, r: 20, noise: 60 })).toBe('none');
  });
  it('asymmetric or one-sided bars: no conclusion', () => {
    expect(kind({ l: 40, r: 0 })).toBe('unsure');
    expect(kind({ l: 40, r: 10 })).toBe('unsure');
    expect(kind({ t: 20, b: 0 })).toBe('unsure');
  });
  it('a dark desktop whose content touches the edges is not mistaken for bars', () => {
    // Black wallpaper, but icons down the left edge and a taskbar across the bottom.
    const desk = (x: number, y: number): Rgb => (x < 6 && y % 10 < 6) || y > 82 ? [90, 90, 120] : [0, 0, 0];
    expect(['none', 'unsure']).toContain(kind({ content: desk }));
    // Dark theme: a lit window in the middle of black, nothing touching the edges: symmetric by chance,
    // but it is a picture whose "bars" are far wider than any capture bars and it is too small.
    const win = (x: number, y: number): Rgb => (x > 60 && x < 100 && y > 30 && y < 60 ? [200, 200, 200] : [0, 0, 0]);
    expect(kind({ content: win })).toBe('unsure');
  });
  it('a lit line inside the bar breaks it', () => {
    const f = frame({ l: 20, r: 20 });
    const d = f.data as Uint8ClampedArray;
    for (let y = 0; y < f.height; y++) d.fill(255, (y * f.width + 3) * 4, (y * f.width + 3) * 4 + 3);
    expect(analyse(f).kind).not.toBe('bars');
  });
});

describe('snap', () => {
  it('snaps to a common shape within 4 %, else keeps the value', () => {
    expect(snapAspect(1.78)).toBeCloseTo(16 / 9);
    expect(snapAspect(1.62)).toBeCloseTo(1.6);
    expect(snapAspect(1.33)).toBeCloseTo(4 / 3);
    expect(snapAspect(1.43)).toBe(1.43);
  });
});

describe('BarTracker', () => {
  const bars = (seed: number, o: Spec = { l: 20, r: 20 }) => analyse(frame({ ...o, seed }));
  it('concludes after five equal samples during which the picture changed', () => {
    const t = new BarTracker();
    const got = [1, 2, 3, 4].map((i) => t.push(bars(i)));
    expect(got).toEqual([null, null, null, null]);
    expect(t.push(bars(5))).toEqual({ aspect: snapAspect(4 / 3) });
    expect(t.current).toEqual({ aspect: snapAspect(4 / 3) });
  });
  it('does not conclude from a static picture, or from fewer samples', () => {
    const t = new BarTracker();
    for (let i = 0; i < 12; i++) expect(t.push(bars(0))).toBeNull();
    expect(t.current).toBeNull();
  });
  it('an unsure or different sample restarts the count; black does not disturb it', () => {
    const t = new BarTracker();
    [1, 2, 3, 4].forEach((i) => t.push(bars(i)));
    t.push({ kind: 'black' });
    expect(t.push(bars(5))).not.toBeNull();
    const u = new BarTracker();
    [1, 2, 3, 4].forEach((i) => u.push(bars(i)));
    u.push({ kind: 'unsure' });
    expect(u.push(bars(5))).toBeNull();
    const d = new BarTracker();
    [1, 2, 3, 4].forEach((i) => d.push(bars(i)));
    expect(d.push(bars(5, { l: 30, r: 30 }))).toBeNull();
  });
  it('keeps the conclusion through odd samples and drops it only after ten without bars', () => {
    const t = new BarTracker();
    [1, 2, 3, 4, 5].forEach((i) => t.push(bars(i)));
    expect(t.current).not.toBeNull();
    t.push({ kind: 'unsure' });
    for (let i = 0; i < 9; i++) t.push({ kind: 'none' });
    expect(t.current).not.toBeNull();
    t.push({ kind: 'none' });
    expect(t.current).toBeNull();
  });
  it('a sleeping target (black) after a measurement keeps it', () => {
    const t = new BarTracker();
    [1, 2, 3, 4, 5].forEach((i) => t.push(bars(i)));
    for (let i = 0; i < 30; i++) t.push({ kind: 'black' });
    expect(t.current).not.toBeNull();
  });
});

describe('measured, remembered, reused', () => {
  it('bars seen in a 16:9 mode (source 16:10) are used later in a 4:3 mode that has none', () => {
    const store = new Map<string, string>();
    const st = { getItem: (k: string) => store.get(k) ?? null, setItem: (k: string, v: string) => void store.set(k, v) };
    const auto: ShapePref = { mode: 'auto', manual: '16:9' };
    const modes = [{ width: 1280, height: 720 }, { width: 640, height: 480 }];
    // 1280x720 frame, a 16:10 picture inside: 160x90 grid, picture 144x90 -> bars of 8.
    const t = new BarTracker();
    let m = null;
    for (let i = 1; i <= 5; i++) m = t.push(analyse(frame({ l: 8, r: 8, seed: i })));
    expect(m).toEqual({ aspect: 1.6 });
    saveMeasured(st, m!.aspect);
    // In that mode: bars are showing, the frame is shown as captured.
    const here = resolveShape(auto, { modes, current: modes[0], measured: loadMeasured(st), bars: t.current !== null });
    expect(here.aspect).toBeNull();
    // Later (a new page load, 640x480, no bars): the remembered shape is used.
    const later = resolveShape(auto, { modes, current: modes[1], measured: loadMeasured(st), bars: false });
    expect(later).toMatchObject({ aspect: 1.6, source: 'measured' });
  });
});
