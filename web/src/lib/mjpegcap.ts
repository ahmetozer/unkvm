// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Ahmet OZER

// Per-viewer limits of the "Lowest latency" mode: a bandwidth cap and a frame-rate cap.
// The server enforces them ; this module holds the
// choices, remembers them in localStorage, and builds the message that tells the server.

export interface MjpegLimits {
  /** kbit/s, 0 = none. */
  maxKbps: number;
  /** pictures per second, 0 = none. */
  maxFps: number;
}

export const noLimits: MjpegLimits = { maxKbps: 0, maxFps: 0 };

/** Offered in the panel; 0 means none. A value saved earlier that is not here is still shown. */
export const KBPS_CHOICES = [0, 300, 500, 1000, 2000, 4000];
export const FPS_CHOICES = [0, 5, 10, 15, 20, 30];

/** The server clamps to this range (50 kbit/s to 1 Gbit/s). */
export const MIN_KBPS = 50;
export const MAX_KBPS = 1_000_000;
export const MAX_FPS = 240;

export const LIMITS_KEY = 'unkvm.mjpegLimits';

export interface StorageLike {
  getItem(k: string): string | null;
  setItem(k: string, v: string): void;
}

const whole = (v: unknown, max: number): number => (typeof v === 'number' && Number.isFinite(v) ? Math.min(max, Math.max(0, Math.round(v))) : 0);

/** A cap in range: 0 stays 0, anything else is raised to the minimum. */
export function clampLimits(l: Partial<MjpegLimits>): MjpegLimits {
  const k = whole(l.maxKbps, MAX_KBPS);
  return { maxKbps: k === 0 ? 0 : Math.max(MIN_KBPS, k), maxFps: whole(l.maxFps, MAX_FPS) };
}

export function loadLimits(s: StorageLike | null): MjpegLimits {
  try {
    const j = JSON.parse(s?.getItem(LIMITS_KEY) ?? 'null');
    return j && typeof j === 'object' ? clampLimits(j) : { ...noLimits };
  } catch {
    return { ...noLimits };
  }
}

export function saveLimits(s: StorageLike | null, l: MjpegLimits): void {
  try {
    s?.setItem(LIMITS_KEY, JSON.stringify(l));
  } catch {
    /* not remembered */
  }
}

/**
 * The text message that brings the server from `sent` to `want`, or null when they are the same.
 * Only changed fields are sent.
 */
export function limitsMessage(want: MjpegLimits, sent: MjpegLimits): string | null {
  const m: Record<string, number> = {};
  if (want.maxKbps !== sent.maxKbps) m.max_kbps = want.maxKbps;
  if (want.maxFps !== sent.maxFps) m.max_fps = want.maxFps;
  return Object.keys(m).length ? JSON.stringify(m) : null;
}

export const kbpsLabel = (k: number): string => (k === 0 ? 'none' : k >= 1000 ? `${k / 1000} Mbit/s` : `${k} kbit/s`);
export const fpsLabel = (f: number): string => (f === 0 ? 'none' : `${f} fps`);

/** The choices with the current value included, in order. */
export function withCurrent(choices: number[], current: number): number[] {
  return choices.includes(current) ? choices : [...choices, current].sort((a, b) => (a === 0 ? -1 : b === 0 ? 1 : a - b));
}
