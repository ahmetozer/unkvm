// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Ahmet OZER

import { describe, expect, it } from 'vitest';
import { barsOn, barsText, contentAspect, snapAspect } from './bars';
import { loadMeasured, resolveShape, saveMeasured, type ShapePref } from './shape';
import type { Content } from './pointer';

const ipad: Content = { width: 1920, height: 1080, x: 175, y: 0, w: 1570, h: 1080 };

describe('snap', () => {
  it('snaps to a common shape within 4 %, else keeps the value', () => {
    expect(snapAspect(1.78)).toBeCloseTo(16 / 9);
    expect(snapAspect(1.62)).toBeCloseTo(1.6);
    expect(snapAspect(1.33)).toBeCloseTo(4 / 3);
    expect(snapAspect(1.43)).toBe(1.43);
  });
});

describe('bars from the device', () => {
  it('count only on the frame size they were found on', () => {
    expect(barsOn(ipad, { width: 1920, height: 1080 })).toBe(ipad);
    expect(barsOn(ipad, { width: 1280, height: 720 })).toBeNull();
    expect(barsOn(null, { width: 1920, height: 1080 })).toBeNull();
    expect(barsOn(ipad, null)).toBeNull();
  });
  it('give the source shape and a short text', () => {
    expect(contentAspect(ipad)).toBeCloseTo(3 / 2);
    expect(contentAspect({ ...ipad, x: 240, w: 1440 })).toBeCloseTo(4 / 3);
    expect(barsText(ipad)).toBe('1570×1080 inside black bars');
    expect(barsText(null)).toBe('no black bars found');
  });
});

describe('measured, remembered, reused', () => {
  it('bars seen in a 16:9 mode (source 16:10) are used later in a 4:3 mode that has none', () => {
    const store = new Map<string, string>();
    const st = { getItem: (k: string) => store.get(k) ?? null, setItem: (k: string, v: string) => void store.set(k, v) };
    const auto: ShapePref = { mode: 'auto', manual: '16:9' };
    const modes = [{ width: 1280, height: 720 }, { width: 640, height: 480 }];
    // 1280x720 frame, a 16:10 picture inside: 1152x720 -> bars of 64.
    const c = barsOn({ width: 1280, height: 720, x: 64, y: 0, w: 1152, h: 720 }, modes[0]);
    expect(c).not.toBeNull();
    saveMeasured(st, contentAspect(c!));
    // In that mode: bars are showing, the frame is shown as captured.
    const here = resolveShape(auto, { modes, current: modes[0], measured: loadMeasured(st), bars: true });
    expect(here.aspect).toBeNull();
    // Later (a new page load, 640x480, no bars): the remembered shape is used.
    const later = resolveShape(auto, { modes, current: modes[1], measured: loadMeasured(st), bars: false });
    expect(later).toMatchObject({ aspect: 1.6, source: 'measured' });
  });
});
