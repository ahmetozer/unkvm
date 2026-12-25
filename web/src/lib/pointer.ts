// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Ahmet OZER

// Pointer settings (Settings > Input), shared by every viewer and kept on the device
// (`GET`/`PUT /api/hid/pointer`, the `pointer` control message):
//   mode: which pointer the page drives (absolute or relative), when the device has both;
//   area: the part of the target's absolute range the captured display covers, [x, y, w, h] in %;
//   bars: 'auto' maps the pointer through the picture inside black bars the device finds around it
//         (`content`, a tablet mirrored into a wider capture mode), 'off' over the whole frame.
// The device maps positions itself, so the page sends 0..1 of the picture as always.

import { request } from './link';

export type PointerMode = 'default' | 'absolute' | 'relative';
export type Area = [number, number, number, number];
export type BarsMode = 'auto' | 'off';

/** The picture inside black bars, pixels of a `width` x `height` frame. */
export interface Content {
  width: number;
  height: number;
  x: number;
  y: number;
  w: number;
  h: number;
}

export interface PointerInfo {
  mode: PointerMode;
  area: Area;
  /** The device takes both pointers, so `mode` applies. */
  switchable: boolean;
  /** The page drives the absolute pointer now. */
  absolute: boolean;
  /** Older devices leave it out (as 'off'). */
  bars?: BarsMode;
  /** The picture inside the black bars found now, or null. */
  content?: Content | null;
}

export const FULL: Area = [0, 0, 100, 100];

export interface Preset { id: string; label: string; area: Area }

/** Common layouts: the captured display among equal displays. */
export const PRESETS: Preset[] = [
  { id: 'full', label: 'Whole range', area: FULL },
  { id: 'left', label: 'Left of two', area: [0, 0, 50, 100] },
  { id: 'right', label: 'Right of two', area: [50, 0, 50, 100] },
  { id: 'top', label: 'Top of two', area: [0, 0, 100, 50] },
  { id: 'bottom', label: 'Bottom of two', area: [0, 50, 100, 50] },
];

const same = (a: Area, b: Area) => a.every((v, i) => Math.abs(v - b[i]) < 0.005);

/** The preset an area is, or 'custom'. */
export function presetOf(a: Area): string {
  return PRESETS.find((p) => same(p.area, a))?.id ?? 'custom';
}

/** Rounded to hundredths of a percent (the device's unit). */
export function round2(v: number): number {
  return Math.round(v * 100) / 100;
}

/** Why an area would be refused, or null when the device takes it. Same rule as the server. */
export function areaProblem(a: Area): string | null {
  if (a.some((v) => !Number.isFinite(v) || v < 0 || v > 100)) return 'Each value is 0 to 100 %.';
  if (a[2] < 1 || a[3] < 1) return 'Width and height are at least 1 %.';
  if (round2(a[0] + a[2]) > 100 || round2(a[1] + a[3]) > 100) return 'X + width and Y + height are at most 100 %.';
  return null;
}

/**
 * The area from pixel figures the target's display settings show: the desktop (all displays
 * together) and the captured display's position and size in it.
 */
export function areaFromPixels(desk: { w: number; h: number }, disp: { x: number; y: number; w: number; h: number }): Area | null {
  if (!(desk.w > 0 && desk.h > 0 && disp.w > 0 && disp.h > 0)) return null;
  const a: Area = [disp.x / desk.w, disp.y / desk.h, disp.w / desk.w, disp.h / desk.h].map((v) => round2(v * 100)) as Area;
  return areaProblem(a) ? null : a;
}

export interface PutResult { ok: boolean; info?: PointerInfo; error?: string }

export async function putPointer(
  patch: { mode?: PointerMode; area?: Area; bars?: BarsMode },
  f: typeof fetch = (input, init) => request(String(input), init),
): Promise<PutResult> {
  try {
    const r = await f('/api/hid/pointer', {
      method: 'PUT',
      credentials: 'same-origin',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify(patch),
    });
    const v = (await r.json().catch(() => ({}))) as PointerInfo & { error?: string };
    if (!r.ok) return { ok: false, error: v.error ?? `HTTP ${r.status}` };
    return { ok: true, info: v };
  } catch {
    return { ok: false, error: 'The device did not answer.' };
  }
}
