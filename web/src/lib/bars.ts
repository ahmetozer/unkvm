// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Ahmet OZER

// Black-bar detection on a small copy of the shown frame, to measure the source's real aspect.
//
// When the capture dongle letterboxes a source whose shape differs from the capture mode, the frame
// holds the picture plus uniform black bars (pillarbox: left and right; letterbox: top and bottom).
// The picture inside then has the source's aspect, with square pixels. This module finds such bars
// on a downscaled frame (about 160 px wide, once a second, in the browser) and says nothing when it
// is not sure: all-black pictures, bars on one side only, bars that are not near-black along their
// whole length, or a picture too small. A tracker (below) demands the same bars in several
// consecutive samples while the content moves, and does not flap. Pure: no DOM here.

export interface Pixels {
  width: number;
  height: number;
  /** RGBA, as from ImageData. */
  data: ArrayLike<number>;
}

export type Sample =
  | { kind: 'black' }
  | { kind: 'none' }
  | { kind: 'unsure' }
  | { kind: 'bars'; w: number; h: number; l: number; r: number; t: number; b: number; sig: string };

/** A pixel at or below this luma is "black" (noisy JPEG black stays below it). */
export const BLACK = 20;
/** Below this share of lit pixels the whole picture counts as black (a sleeping target). */
const ALL_BLACK_SHARE = 0.002;
/** A column or row is part of a bar when at most this share of its pixels is lit. */
const LINE_LIT_SHARE = 0.01;
/** Least bar width, in samples, on each side of an axis that has bars. */
const MIN_BAR = 2;
/** The picture inside the bars must be at least this share of the frame in each direction. */
const MIN_CONTENT = 0.25;

function luma(img: Pixels): Uint8Array {
  const n = img.width * img.height;
  const y = new Uint8Array(n);
  const d = img.data;
  for (let i = 0; i < n; i++) y[i] = (299 * d[i * 4] + 587 * d[i * 4 + 1] + 114 * d[i * 4 + 2]) / 1000;
  return y;
}

/** Leading and trailing bar lines of one axis; bars on only one side, or uneven, are not bars. */
function axis(lit: number[], limit: number): { a: number; b: number; ok: boolean } {
  const n = lit.length;
  let a = 0;
  while (a < n && lit[a] <= limit) a++;
  let b = 0;
  while (b < n - a && lit[n - 1 - b] <= limit) b++;
  if (a < MIN_BAR && b < MIN_BAR) return { a: 0, b: 0, ok: true };
  const tolerance = Math.max(1, Math.round(0.12 * Math.max(a, b)));
  return { a, b, ok: a >= MIN_BAR && b >= MIN_BAR && Math.abs(a - b) <= tolerance };
}

export function analyse(img: Pixels): Sample {
  const { width: w, height: h } = img;
  if (!(w >= 16 && h >= 9)) return { kind: 'unsure' };
  const y = luma(img);
  const col = new Array<number>(w).fill(0);
  const row = new Array<number>(h).fill(0);
  let lit = 0;
  for (let j = 0; j < h; j++) {
    for (let i = 0; i < w; i++) {
      if (y[j * w + i] > BLACK) {
        col[i]++;
        row[j]++;
        lit++;
      }
    }
  }
  if (lit <= ALL_BLACK_SHARE * w * h) return { kind: 'black' };
  const x = axis(col, LINE_LIT_SHARE * h);
  const v = axis(row, LINE_LIT_SHARE * w);
  if (!x.ok || !v.ok) return { kind: 'unsure' };
  if (x.a === 0 && v.a === 0) return { kind: 'none' };
  const cw = w - x.a - x.b;
  const ch = h - v.a - v.b;
  if (cw < MIN_CONTENT * w || ch < MIN_CONTENT * h) return { kind: 'unsure' };
  // A coarse signature of the picture inside the bars, to see that it changes.
  let sig = '';
  for (let gy = 0; gy < 6; gy++) {
    for (let gx = 0; gx < 8; gx++) {
      const px = x.a + Math.min(cw - 1, Math.floor(((gx + 0.5) * cw) / 8));
      const py = v.a + Math.min(ch - 1, Math.floor(((gy + 0.5) * ch) / 6));
      sig += String.fromCharCode(97 + (y[py * w + px] >> 4));
    }
  }
  return { kind: 'bars', w, h, l: x.a, r: x.b, t: v.a, b: v.b, sig };
}

/** The aspect of the picture inside the bars, in square pixels. */
export function contentAspect(s: Extract<Sample, { kind: 'bars' }>): number {
  return (s.w - s.l - s.r) / (s.h - s.t - s.b);
}

const COMMON: [string, number][] = [
  ['16:9', 16 / 9],
  ['16:10', 16 / 10],
  ['4:3', 4 / 3],
  ['5:4', 5 / 4],
  ['3:2', 3 / 2],
  ['21:9', 21 / 9],
];

/** The nearest common shape when within 4 %, else the raw value rounded to 0.01. */
export function snapAspect(a: number): number {
  const hit = COMMON.find(([, v]) => Math.abs(a / v - 1) < 0.04);
  return hit ? hit[1] : Math.round(a * 100) / 100;
}

export interface Measured {
  /** The source's aspect, snapped. */
  aspect: number;
}

/**
 * Collects samples: concludes "bars" after `need` equal samples in a row during which the picture
 * changed, and "no bars" only after `release` samples without any, so it does not flap.
 * Black pictures change nothing; an unsure sample restarts the count but keeps the conclusion.
 */
export class BarTracker {
  private streak: Extract<Sample, { kind: 'bars' }> | null = null;
  private count = 0;
  private changed = false;
  private nones = 0;
  /** What is concluded now: the bars' picture aspect, or null (no bars known). */
  current: Measured | null = null;

  constructor(
    private need = 5,
    private release = 10,
  ) {}

  reset(): void {
    this.streak = null;
    this.count = 0;
    this.changed = false;
    this.nones = 0;
    this.current = null;
  }

  /** Returns a new measurement when this sample completed one. */
  push(s: Sample): Measured | null {
    if (s.kind === 'black') return null;
    if (s.kind === 'unsure') {
      this.streak = null;
      this.count = 0;
      return null;
    }
    if (s.kind === 'none') {
      this.streak = null;
      this.count = 0;
      if (++this.nones >= this.release) this.current = null;
      return null;
    }
    this.nones = 0;
    const same = (a: typeof s) =>
      a.w === s.w && a.h === s.h && Math.abs(a.l - s.l) <= 1 && Math.abs(a.r - s.r) <= 1 && Math.abs(a.t - s.t) <= 1 && Math.abs(a.b - s.b) <= 1;
    if (this.streak && same(this.streak)) {
      this.count++;
      if (this.streak.sig !== s.sig) this.changed = true;
    } else {
      this.count = 1;
      this.changed = false;
    }
    this.streak = s;
    if (this.count >= this.need && this.changed) {
      const m = { aspect: snapAspect(contentAspect(s)) };
      this.current = m;
      return m;
    }
    return null;
  }
}
