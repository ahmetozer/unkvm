// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Ahmet OZER

import { describe, expect, it } from 'vitest';
import {
  centreOf,
  clampCentre,
  clearance,
  DEFAULT_TOOLBAR,
  DOCKS,
  isDrag,
  loadToolbar,
  nearestDock,
  nextDock,
  released,
  revealHit,
  saveToolbar,
  snapDock,
  TOOLBAR_KEY,
} from './toolbardock';

const memory = (value: string | null = null) => {
  const m = new Map(value === null ? [] : [[TOOLBAR_KEY, value]]);
  return { getItem: (k: string) => m.get(k) ?? null, setItem: (k: string, v: string) => void m.set(k, v) };
};

describe('loadToolbar / saveToolbar', () => {
  it('round-trips a dock and a free place', () => {
    const s = memory();
    saveToolbar(s, { mode: 'dock', dock: 'br', collapsed: true });
    expect(JSON.parse(s.getItem(TOOLBAR_KEY)!)).toEqual({ v: 1, mode: 'dock', dock: 'br', collapsed: true });
    expect(loadToolbar(s)).toEqual({ mode: 'dock', dock: 'br', collapsed: true });
    saveToolbar(s, { mode: 'free', x: 0.62, y: 0.81, collapsed: false });
    expect(loadToolbar(s)).toEqual({ mode: 'free', x: 0.62, y: 0.81, collapsed: false });
  });
  it('falls back to the default on anything invalid', () => {
    for (const v of [
      null,
      'x',
      '{}',
      '{"v":2,"mode":"dock","dock":"br","collapsed":false}',
      '{"v":1,"mode":"dock","dock":"mm","collapsed":false}',
      '{"v":1,"mode":"dock","dock":"br"}',
      '{"v":1,"mode":"free","x":1.5,"y":0.2,"collapsed":false}',
      '{"v":1,"mode":"free","x":"0.5","y":0.2,"collapsed":false}',
    ]) {
      expect(loadToolbar(memory(v))).toEqual(DEFAULT_TOOLBAR);
    }
    expect(loadToolbar(null)).toEqual(DEFAULT_TOOLBAR);
  });
});

const vp = { width: 1200, height: 800 };
const area = { left: 8, top: 8, right: 1192, bottom: 792 };
const bar = { width: 400, height: 50 };

describe('snap or free', () => {
  it('snaps within 32 px of a dock', () => {
    expect(snapDock({ x: 600, y: 33 }, area, bar)).toBe('tc');
    expect(snapDock({ x: 230, y: 50 }, area, bar)).toBe('tl');
    expect(released({ x: 975, y: 750 }, vp, area, bar, true)).toEqual({ mode: 'dock', dock: 'br', collapsed: true });
  });
  it('stays where dropped farther away, as fractions of the viewport', () => {
    expect(snapDock({ x: 600, y: 66 }, area, bar)).toBeNull();
    expect(released({ x: 744, y: 600 }, vp, area, bar, false)).toEqual({ mode: 'free', x: 0.62, y: 0.75, collapsed: false });
  });
  it('has the centre column for a full-width bar', () => {
    const phone = { left: 8, top: 8, right: 382, bottom: 692 };
    const full = { width: 374, height: 50 };
    expect(nearestDock({ x: 20, y: 600 }, phone, full)).toBe('bc');
    expect(snapDock({ x: 195, y: 40 }, phone, full)).toBe('tc');
  });
});

describe('clamping', () => {
  const free = { mode: 'free', x: 0.95, y: 0.9, collapsed: false } as const;
  it('keeps the whole bar on screen after a resize or rotation', () => {
    expect(centreOf(free, vp, area, bar)).toEqual({ x: 992, y: 720 });
    const small = { width: 600, height: 400 };
    expect(centreOf(free, small, { left: 8, top: 8, right: 592, bottom: 392 }, bar)).toEqual({ x: 392, y: 360 });
  });
  it('stays above the on-screen keys, and in the middle where it does not fit', () => {
    expect(centreOf(free, vp, { ...area, bottom: 600 }, bar).y).toBe(575);
    expect(clampCentre({ x: 0, y: 100 }, { left: 8, top: 8, right: 308, bottom: 392 }, bar).x).toBe(158);
  });
});

describe('clearance', () => {
  it('pushes notices away only from the side the toolbar is near', () => {
    expect(clearance({ top: 8, bottom: 58 }, 0, 800)).toEqual({ below: 64, above: 0 });
    expect(clearance({ top: 742, bottom: 792 }, 0, 800)).toEqual({ below: null, above: 56 });
    expect(clearance({ top: 400, bottom: 450 }, 0, 800)).toEqual({ below: null, above: 0 });
  });
});

describe('nextDock', () => {
  it('moves with the arrows, stays at the edges, Home resets', () => {
    expect(nextDock('tc', 'ArrowLeft')).toBe('tl');
    expect(nextDock('tl', 'ArrowLeft')).toBe('tl');
    expect(nextDock('tc', 'ArrowRight')).toBe('tr');
    expect(nextDock('tr', 'ArrowDown')).toBe('br');
    expect(nextDock('br', 'ArrowUp')).toBe('tr');
    for (const d of DOCKS) expect(nextDock(d, 'Home')).toBe('tc');
    expect(nextDock('tc', 'a')).toBeNull();
  });
});

describe('revealHit and the drag threshold', () => {
  const box = { left: 100, top: 10, right: 200, bottom: 60 };
  it('is the box grown by 24 px', () => {
    expect(revealHit({ x: 76, y: 84 }, box)).toBe(true);
    expect(revealHit({ x: 75, y: 30 }, box)).toBe(false);
    expect(revealHit({ x: 150, y: 85 }, box)).toBe(false);
  });
  it('is a drag from 6 px', () => {
    expect(isDrag(3, 4)).toBe(false);
    expect(isDrag(6, 0)).toBe(true);
  });
});
