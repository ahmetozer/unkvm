// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Ahmet OZER

import { describe, expect, it } from 'vitest';
import { fitBox, stageBox } from './stagebox';

describe('stageBox', () => {
  it('uses the whole viewport when nothing is open', () => {
    expect(stageBox({ viewport: { width: 1194, height: 834, offsetLeft: 0, offsetTop: 0 }, barHeight: 0, keyboardOpen: false, topReserve: 60 }))
      .toEqual({ left: 0, top: 0, width: 1194, height: 834 });
  });
  it('key bar without system keyboard only takes the bottom', () => {
    expect(stageBox({ viewport: { width: 390, height: 844, offsetLeft: 0, offsetTop: 0 }, barHeight: 56, keyboardOpen: false, topReserve: 60 }).height).toBe(788);
  });
  it('iPad landscape with the keyboard covering about half: video fits above the key bar, below the toolbar', () => {
    // layout viewport stays 834 high, the visual one shrinks to 410; bar 76 high; toolbar 60
    const area = stageBox({ viewport: { width: 1194, height: 410, offsetLeft: 0, offsetTop: 0 }, barHeight: 76, keyboardOpen: true, topReserve: 60 });
    expect(area).toEqual({ left: 0, top: 60, width: 1194, height: 274 });
    const v = fitBox(area, 1280 / 720);
    expect(v.height).toBeCloseTo(274);
    expect(v.width).toBeCloseTo(487.1, 0);
    expect(v.top).toBeGreaterThanOrEqual(60);
    expect(v.top + v.height).toBeLessThanOrEqual(334 + 1e-9);
    expect(v.left).toBeCloseTo((1194 - v.width) / 2);
  });
  it('follows a panned visual viewport', () => {
    const a = stageBox({ viewport: { width: 1000, height: 400, offsetLeft: 0, offsetTop: 100 }, barHeight: 50, keyboardOpen: true, topReserve: 60 });
    expect(a.top).toBe(160);
    expect(a.top + a.height).toBe(450);
  });
  it('never goes negative', () => {
    expect(stageBox({ viewport: { width: 300, height: 100, offsetLeft: 0, offsetTop: 0 }, barHeight: 90, keyboardOpen: true, topReserve: 60 }).height).toBe(0);
  });
});

describe('fitBox', () => {
  it('pillarboxes in a tall area and letterboxes in a wide one', () => {
    expect(fitBox({ left: 0, top: 0, width: 100, height: 400 }, 2)).toEqual({ left: 0, top: 175, width: 100, height: 50 });
    expect(fitBox({ left: 10, top: 0, width: 400, height: 100 }, 2)).toEqual({ left: 110, top: 0, width: 200, height: 100 });
  });
  it('returns the area for a degenerate aspect', () => {
    expect(fitBox({ left: 1, top: 2, width: 3, height: 4 }, 0)).toEqual({ left: 1, top: 2, width: 3, height: 4 });
  });
});
