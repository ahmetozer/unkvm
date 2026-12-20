// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Ahmet OZER

import { describe, expect, it } from 'vitest';
import {
  KBPS_CHOICES, LIMITS_KEY, MIN_KBPS, clampLimits, fpsLabel, kbpsLabel, limitsMessage, loadLimits, noLimits, saveLimits, withCurrent,
  type StorageLike,
} from './mjpegcap';

function mem(init: Record<string, string> = {}): StorageLike & { m: Record<string, string> } {
  const m = { ...init };
  return { m, getItem: (k) => m[k] ?? null, setItem: (k, v) => void (m[k] = v) };
}

describe('MJPEG limits', () => {
  it('default to none and survive a round trip', () => {
    const s = mem();
    expect(loadLimits(s)).toEqual(noLimits);
    saveLimits(s, { maxKbps: 1000, maxFps: 15 });
    expect(loadLimits(s)).toEqual({ maxKbps: 1000, maxFps: 15 });
  });
  it('ignore garbage and clamp values', () => {
    expect(loadLimits(mem({ [LIMITS_KEY]: 'nope' }))).toEqual(noLimits);
    expect(loadLimits(mem({ [LIMITS_KEY]: '[1]' }))).toEqual({ maxKbps: 0, maxFps: 0 });
    expect(loadLimits(null)).toEqual(noLimits);
    expect(clampLimits({ maxKbps: 3, maxFps: 9999 })).toEqual({ maxKbps: MIN_KBPS, maxFps: 240 });
    expect(clampLimits({ maxKbps: -5, maxFps: Number.NaN })).toEqual(noLimits);
  });
  it('send only what changed', () => {
    expect(limitsMessage(noLimits, noLimits)).toBeNull();
    expect(JSON.parse(limitsMessage({ maxKbps: 500, maxFps: 0 }, noLimits)!)).toEqual({ max_kbps: 500 });
    expect(JSON.parse(limitsMessage({ maxKbps: 500, maxFps: 10 }, { maxKbps: 500, maxFps: 0 })!)).toEqual({ max_fps: 10 });
    // Removing a cap is sending 0, not nothing.
    expect(JSON.parse(limitsMessage(noLimits, { maxKbps: 500, maxFps: 0 })!)).toEqual({ max_kbps: 0 });
  });
  it('label the choices in plain words', () => {
    expect(kbpsLabel(0)).toBe('none');
    expect(kbpsLabel(500)).toBe('500 kbit/s');
    expect(kbpsLabel(2000)).toBe('2 Mbit/s');
    expect(fpsLabel(0)).toBe('none');
    expect(fpsLabel(15)).toBe('15 fps');
  });
  it('keep a saved value that is not a standard choice', () => {
    expect(withCurrent(KBPS_CHOICES, 1000)).toEqual(KBPS_CHOICES);
    expect(withCurrent(KBPS_CHOICES, 750)).toEqual([0, 300, 500, 750, 1000, 2000, 4000]);
  });
});
