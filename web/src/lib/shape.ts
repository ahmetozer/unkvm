// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Ahmet OZER

// Picture shape: how the browser lays out the remote picture (non-square pixels), per browser.
//
// A USB capture dongle may scale the HDMI source into whatever capture size is requested without
// keeping the aspect ratio (it is not known whether this one letterboxes or stretches: docs/web-ui.md).
// Asking for 640x480 then gives a 4:3 frame with a squeezed 16:9 picture, and showing it with square
// pixels keeps the squeeze. This setting only changes the layout of the <video> / <canvas> element; the
// pointer mapping uses the displayed rectangle normalised to 0..1 (lib/input/geometry.ts), so clicks
// stay exact under any shape.
//
//   Off     : as captured (square pixels), today's behaviour.
//   Manual  : one of 16:9, 16:10, 4:3, 5:4.
//   Auto    : the source's shape measured from the black bars the device finds around the picture (lib/bars.ts) and remembered;
//             until something was measured, an assumption: a device that offers 16:9 and other shapes
//             captures a 16:9 screen, so when the mode in use is not 16:9 the picture is shown 16:9.

export type ShapeMode = 'auto' | 'manual' | 'off';
export type Ratio = '16:9' | '16:10' | '4:3' | '5:4';

export interface ShapePref {
  mode: ShapeMode;
  /** Used when `mode` is manual. */
  manual: Ratio;
}

export const defaultShape: ShapePref = { mode: 'auto', manual: '16:9' };

export const MODES: { value: ShapeMode; label: string }[] = [
  { value: 'auto', label: 'Auto' },
  { value: 'manual', label: 'Manual' },
  { value: 'off', label: 'Off' },
];
export const RATIOS: { value: Ratio; label: string }[] = [
  { value: '16:9', label: '16:9' },
  { value: '16:10', label: '16:10' },
  { value: '4:3', label: '4:3' },
  { value: '5:4', label: '5:4' },
];
const RATIO: Record<Ratio, number> = { '16:9': 16 / 9, '16:10': 16 / 10, '4:3': 4 / 3, '5:4': 5 / 4 };

export const SHAPE_KEY = 'unkvm.pictureShape';
export const MEASURED_KEY = 'unkvm.measuredAspect';

export interface StorageLike {
  getItem(k: string): string | null;
  setItem(k: string, v: string): void;
}

export interface Dim {
  width: number;
  height: number;
}

const isRatio = (v: unknown): v is Ratio => v === '16:9' || v === '16:10' || v === '4:3' || v === '5:4';

/** The saved choice. Plain values of the first version ("16:9", "captured", "auto") still read. */
export function parseShape(v: unknown): ShapePref {
  if (typeof v === 'string') {
    if (isRatio(v)) return { mode: 'manual', manual: v };
    if (v === 'captured') return { mode: 'off', manual: '16:9' };
    return { ...defaultShape };
  }
  const o = v as Partial<ShapePref> | null;
  if (o && typeof o === 'object') {
    const mode: ShapeMode = o.mode === 'manual' || o.mode === 'off' ? o.mode : 'auto';
    return { mode, manual: isRatio(o.manual) ? o.manual : '16:9' };
  }
  return { ...defaultShape };
}

export function loadShape(s: StorageLike | null): ShapePref {
  try {
    const raw = s?.getItem(SHAPE_KEY);
    if (!raw) return { ...defaultShape };
    try {
      return parseShape(JSON.parse(raw));
    } catch {
      return parseShape(raw);
    }
  } catch {
    return { ...defaultShape };
  }
}

export function saveShape(s: StorageLike | null, v: ShapePref): void {
  try {
    s?.setItem(SHAPE_KEY, JSON.stringify(v));
  } catch {
    /* not remembered */
  }
}

/** The measured source aspect, or null. A plain number; nothing about the device. */
export function loadMeasured(s: StorageLike | null): number | null {
  try {
    const n = Number(s?.getItem(MEASURED_KEY));
    return Number.isFinite(n) && n > 0.5 && n < 4 ? n : null;
  } catch {
    return null;
  }
}

export function saveMeasured(s: StorageLike | null, a: number): void {
  try {
    s?.setItem(MEASURED_KEY, String(a));
  } catch {
    /* not remembered */
  }
}

const near = (a: number, b: number, tol = 0.015) => Math.abs(a / b - 1) < tol;

/** The names of the common shapes (1360x768 counts as 16:9, as every dongle's "16:9" mode does). */
const NAMED: [string, number][] = [
  ['16:9', 16 / 9],
  ['16:10', 16 / 10],
  ['4:3', 4 / 3],
  ['5:4', 5 / 4],
  ['3:2', 3 / 2],
  ['21:9', 21 / 9],
];

/** "16:9", "4:3"... for a frame size; the plain ratio ("1.43") when it is none of these. */
export function shapeName(width: number, height: number): string {
  if (!(width > 0 && height > 0)) return '';
  const r = width / height;
  const hit = NAMED.find(([, v]) => near(r, v));
  return hit ? hit[0] : r.toFixed(2);
}

/** "640×480 (4:3)": the label of a capture size in the select. */
export function sizeShapeLabel(s: Dim): string {
  return `${s.width}×${s.height} (${shapeName(s.width, s.height)})`;
}

/** "16:9" for a displayed aspect. */
export function aspectName(aspect: number): string {
  return shapeName(aspect * 1000, 1000);
}

const is169 = (d: Dim) => near(d.width / d.height, 16 / 9);

/**
 * The assumption: the dongle stretches the (16:9) source to fill the frame. When the device offers 16:9
 * modes next to others, and the mode in use is not 16:9, show 16:9. It does not guess the source, only
 * that a device which offers 16:9 and 4:3 is capturing a 16:9 screen.
 */
export function assumedAspect(modes: Dim[], current: Dim | null): number | null {
  if (!current || !(current.width > 0 && current.height > 0)) return null;
  const valid = modes.filter((m) => m.width > 0 && m.height > 0);
  return valid.some(is169) && valid.some((m) => !is169(m)) && !is169(current) ? 16 / 9 : null;
}

export interface Resolved {
  /** The aspect (w/h) to draw the picture with, or null: as captured. */
  aspect: number | null;
  /** Where it comes from. */
  source: 'off' | 'manual' | 'measured' | 'assumed' | 'none';
  /** Auto knows the source's shape from a measurement (shown even when this mode needs no change). */
  measured: number | null;
}

export interface AutoInput {
  modes: Dim[];
  current: Dim | null;
  /** Remembered measurement: the source's aspect, or null. */
  measured: number | null;
  /** The frame in use shows bars now (the picture is letterboxed inside it): show it as captured. */
  bars: boolean;
}

/** Choose the display aspect from the saved choice and what is known. */
export function resolveShape(p: ShapePref, a: AutoInput): Resolved {
  if (p.mode === 'off') return { aspect: null, source: 'off', measured: a.measured };
  if (p.mode === 'manual') return { aspect: RATIO[p.manual], source: 'manual', measured: a.measured };
  if (a.measured !== null) {
    const frame = a.current && a.current.width > 0 && a.current.height > 0 ? a.current.width / a.current.height : null;
    // With bars the picture inside has the right shape already; a frame of the source's own shape needs no change.
    const asIs = a.bars || frame === null || near(frame, a.measured, 0.03);
    return { aspect: asIs ? null : a.measured, source: 'measured', measured: a.measured };
  }
  const assumed = assumedAspect(a.modes, a.current);
  return { aspect: assumed, source: assumed === null ? 'none' : 'assumed', measured: null };
}

/** The line under the setting: what is in force and where it comes from. */
export function shapeStatus(r: Resolved): string {
  switch (r.source) {
    case 'off':
      return 'as captured';
    case 'manual':
      return `${aspectName(r.aspect!)}`;
    case 'measured':
      return r.aspect === null ? `as captured (source ${aspectName(r.measured!)}, measured)` : `${aspectName(r.aspect)} (measured)`;
    case 'assumed':
      return `${aspectName(r.aspect!)} (assumed)`;
    default:
      return 'as captured (nothing measured yet)';
  }
}

/**
 * The size the input layer should treat the picture as having: the frame's height and the displayed
 * aspect. Only the ratio matters to it (letterbox, normalised coordinates).
 */
export function shapedSize(frame: Dim, aspect: number | null): Dim {
  if (aspect === null || !(frame.width > 0 && frame.height > 0)) return frame;
  return { width: frame.height * aspect, height: frame.height };
}

/** The element's box inside a surface (surface-local px) for object-fit: fill, or null to let CSS letterbox. */
export function shapedBox(surface: Dim, aspect: number | null): { left: number; top: number; width: number; height: number } | null {
  if (aspect === null || !(surface.width > 0 && surface.height > 0)) return null;
  const w = Math.min(surface.width, surface.height * aspect);
  const h = w / aspect;
  return { left: (surface.width - w) / 2, top: (surface.height - h) / 2, width: w, height: h };
}
