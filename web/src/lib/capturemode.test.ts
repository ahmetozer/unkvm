// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Ahmet OZER

import { describe, expect, it } from 'vitest';
import {
  captureSummary, modeForSize, modeLabel, parseCapture, pickFps, rateOptions, shownMode, sizeLabel, sizeOptions, type CaptureInfo,
} from './capturemode';

const info = (over: Partial<CaptureInfo> = {}): CaptureInfo => ({
  modes: [
    { width: 1920, height: 1080, fps: [30, 25] },
    { width: 1280, height: 720, fps: [60, 30, 15] },
    { width: 640, height: 480, fps: [30, 10] },
  ],
  current: { width: 1280, height: 720, fps: 30 },
  wanted: { width: 1280, height: 720, fps: 30 },
  active: true,
  error: null,
  ...over,
});

describe('capture mode', () => {
  it('keeps the frame rate when the new size offers it, else the nearest below, else the lowest', () => {
    const s = { width: 640, height: 480, fps: [30, 10] };
    expect(pickFps(s, 30)).toBe(30);
    expect(pickFps(s, 25)).toBe(10);
    expect(pickFps(s, 5)).toBe(10);
    expect(pickFps(s, 60)).toBe(30);
  });
  it('asks for the mode a size select picks', () => {
    expect(modeForSize(info(), '640x480', 15)).toEqual({ width: 640, height: 480, fps: 10 });
    expect(modeForSize(info(), '1920x1080', 30)).toEqual({ width: 1920, height: 1080, fps: 30 });
    expect(modeForSize(info(), '123x45', 30)).toBeNull();
  });
  it('shows what runs, else what is wanted', () => {
    expect(captureSummary(info())).toBe('Capturing 1280×720 · 30 fps');
    const idle = info({ current: null, wanted: { width: 640, height: 480, fps: 10 } });
    expect(shownMode(idle)).toEqual(idle.wanted);
    expect(captureSummary(idle)).toContain('used when video starts');
    expect(sizeLabel({ width: 1, height: 2 })).toBe('1×2');
    expect(modeLabel({ width: 1, height: 2, fps: 3 })).toContain('3 fps');
  });
  it('lists the running size and rate even when the device does not offer them', () => {
    const odd = info({ current: { width: 800, height: 600, fps: 20 } });
    expect(sizeOptions(odd)[0]).toEqual({ width: 800, height: 600, fps: [20] });
    expect(sizeOptions(odd)).toHaveLength(4);
    expect(rateOptions(odd)).toEqual([20]);
    expect(rateOptions(info())).toEqual([60, 30, 15]);
    expect(rateOptions(info({ current: { width: 1280, height: 720, fps: 20 } }))).toEqual([20, 60, 30, 15]);
  });
  it('reads the settings reply and tolerates a source without modes', () => {
    const c = parseCapture({ capture: { ...info(), error: 'x' } })!;
    expect(c.modes).toHaveLength(3);
    expect(c.error).toBe('x');
    expect(parseCapture({ capture: null })).toBeNull();
    expect(parseCapture({})).toBeNull();
    expect(parseCapture({ capture: { modes: [], wanted: { width: 1, height: 1 } } })).toBeNull();
    const none = parseCapture({ capture: { modes: [{ width: 1, height: 1, fps: [] }], wanted: { width: 1, height: 1, fps: 1 } } })!;
    expect(none.modes).toEqual([]);
  });
});
