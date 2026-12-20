// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Ahmet OZER

import { describe, expect, it } from 'vitest';
import { areaFromPixels, areaProblem, FULL, presetOf, PRESETS, putPointer, type Area } from './pointer';

describe('pointer area', () => {
  it('names presets and falls back to custom', () => {
    for (const p of PRESETS) expect(presetOf(p.area)).toBe(p.id);
    expect(presetOf([50.004, 0, 50, 100])).toBe('right');
    expect(presetOf([33.33, 0, 33.34, 100])).toBe('custom');
  });
  it('checks areas like the device does', () => {
    expect(areaProblem(FULL)).toBeNull();
    expect(areaProblem([50, 0, 50, 100])).toBeNull();
    expect(areaProblem([60, 0, 50, 100])).toMatch(/at most 100/);
    expect(areaProblem([0, 0, 0.5, 100])).toMatch(/at least 1/);
    expect(areaProblem([-1, 0, 50, 100])).toMatch(/0 to 100/);
    expect(areaProblem([NaN, 0, 50, 100] as Area)).toMatch(/0 to 100/);
  });
  it('computes the area from pixel figures', () => {
    // A 1920x1080 display right of a 2560x1440 one, aligned at the top: desktop 4480x1440.
    expect(areaFromPixels({ w: 4480, h: 1440 }, { x: 2560, y: 0, w: 1920, h: 1080 })).toEqual([57.14, 0, 42.86, 75]);
    expect(areaFromPixels({ w: 3840, h: 1080 }, { x: 1920, y: 0, w: 1920, h: 1080 })).toEqual([50, 0, 50, 100]);
    // Outside the desktop, or nothing entered.
    expect(areaFromPixels({ w: 1920, h: 1080 }, { x: 1920, y: 0, w: 1920, h: 1080 })).toBeNull();
    expect(areaFromPixels({ w: 0, h: 0 }, { x: 0, y: 0, w: 1920, h: 1080 })).toBeNull();
  });
  it('puts the change and reports the answer', async () => {
    let body = '';
    const ok = await putPointer({ area: [50, 0, 50, 100] }, (async (_u: unknown, init?: RequestInit) => {
      body = String(init?.body);
      return { ok: true, status: 200, json: async () => ({ mode: 'default', area: [50, 0, 50, 100], switchable: true, absolute: true, saved: true }) };
    }) as unknown as typeof fetch);
    expect(JSON.parse(body)).toEqual({ area: [50, 0, 50, 100] });
    expect(ok).toMatchObject({ ok: true, saved: true, info: { area: [50, 0, 50, 100] } });
    const bad = await putPointer({ area: [60, 0, 50, 100] }, (async () => ({ ok: false, status: 400, json: async () => ({ error: 'area must be' }) })) as unknown as typeof fetch);
    expect(bad).toEqual({ ok: false, error: 'area must be' });
    const down = await putPointer({ mode: 'relative' }, (async () => { throw new Error('x'); }) as unknown as typeof fetch);
    expect(down.ok).toBe(false);
  });
});
