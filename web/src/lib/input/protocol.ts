// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Ahmet OZER

// Binary message encoders for /api/control. Pure; nothing here sends.

import { Tuning } from './config';

export type Bytes = Uint8Array<ArrayBuffer>;

/** Message type ids; identical to `Msg` in ../control.ts (kept separate so this file has no imports from the app). */
export const T = { key: 1, button: 2, absolute: 3, relative: 4, wheel: 5, releaseAll: 6 } as const;

export function encKey(id: number, down: boolean): Bytes {
  return Uint8Array.of(T.key, id & 0xff, down ? 1 : 0);
}

/** Wire button: 0 left, 1 right, 2 middle, 3 back, 4 forward. */
export function encButton(button: number, down: boolean): Bytes {
  return Uint8Array.of(T.button, button & 0xff, down ? 1 : 0);
}

export function encAbsolute(x: number, y: number): Bytes {
  const v = new DataView(new ArrayBuffer(5));
  v.setUint8(0, T.absolute);
  v.setInt16(1, clampI16(x));
  v.setInt16(3, clampI16(y));
  return new Uint8Array(v.buffer);
}

export function encWheel(dy: number): Bytes {
  return Uint8Array.of(T.wheel, clampStep(dy) & 0xff);
}

export function encReleaseAll(): Bytes {
  return Uint8Array.of(T.releaseAll);
}

/** One or more relative messages for an integer delta, split into i8 steps (at most 64 pairs per message). */
export function encRelative(dx: number, dy: number): Bytes[] {
  const out: Bytes[] = [];
  let pairs: number[] = [];
  const flush = () => {
    if (!pairs.length) return;
    const b = new Uint8Array(new ArrayBuffer(1 + pairs.length));
    b[0] = T.relative;
    pairs.forEach((v, i) => (b[1 + i] = v & 0xff));
    out.push(b);
    pairs = [];
  };
  let rx = Math.trunc(dx);
  let ry = Math.trunc(dy);
  const max = Tuning.REL_MAX_STEP;
  while (rx !== 0 || ry !== 0) {
    const sx = Math.max(-max, Math.min(max, rx));
    const sy = Math.max(-max, Math.min(max, ry));
    pairs.push(sx, sy);
    rx -= sx;
    ry -= sy;
    if (pairs.length >= Tuning.REL_MAX_PAIRS * 2) flush();
  }
  flush();
  return out;
}

/** Normalised 0..1 position to the wire range. */
export function normToWire(n: number): number {
  const c = Math.max(0, Math.min(1, n));
  return Math.round(c * 65535 - 32768) || 0;
}

function clampI16(v: number): number {
  return Math.max(-32768, Math.min(32767, Math.round(v)));
}
function clampStep(v: number): number {
  return Math.max(-Tuning.REL_MAX_STEP, Math.min(Tuning.REL_MAX_STEP, Math.round(v)));
}
