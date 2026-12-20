// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Ahmet OZER

import { describe, expect, it } from 'vitest';
import { MouseModel, MouseSender, gainFor, wheelTicks, wireButton, wireButtons, type Frame } from './mouse';
import { identityView } from './geometry';
import { Tuning } from './config';

function rig(absolute = true, video = { width: 1920, height: 1080 }, view = identityView) {
  const sent: number[][] = [];
  let pending: (() => void) | null = null;
  const frame: Frame = {
    schedule: (fn) => { pending = fn; return 1; },
    cancel: () => { pending = null; },
  };
  const out = new MouseSender((m) => sent.push([...m]), frame);
  const surface = { left: 10, top: 20, width: 960, height: 540 };
  const model = new MouseModel(out, () => ({ surface, video, view }));
  model.absolute = absolute;
  return { sent, out, model, frame: () => { const f = pending; pending = null; f?.(); }, surface };
}

describe('MouseSender', () => {
  it('sends at most one absolute message per frame, the last position', () => {
    const r = rig();
    r.out.moveAbs(0.1, 0.1); r.out.moveAbs(0.2, 0.2); r.out.moveAbs(0.5, 0.5);
    expect(r.sent).toEqual([]);
    r.frame();
    expect(r.sent).toEqual([[3, 0, 0, 0, 0]]);
    r.frame();
    expect(r.sent.length).toBe(1);
  });
  it('sums relative motion and carries fractions', () => {
    const r = rig(false);
    r.out.moveRel(0.4, 0); r.frame();
    expect(r.sent).toEqual([]);
    r.out.moveRel(0.4, 0); r.out.moveRel(0.4, 0); r.frame();
    expect(r.sent).toEqual([[4, 1, 0]]);
  });
  it('a button flushes pending motion first so order holds', () => {
    const r = rig();
    r.out.moveAbs(0.5, 0.5);
    r.out.button(0, true);
    expect(r.sent).toEqual([[3, 0, 0, 0, 0], [2, 0, 1]]);
    r.frame();
    expect(r.sent.length).toBe(2);
  });
  it('wheel ticks accumulate to whole steps', () => {
    const r = rig();
    r.out.wheel(0.6); r.frame(); expect(r.sent).toEqual([]);
    r.out.wheel(0.6); r.frame(); expect(r.sent).toEqual([[5, 1]]);
    r.out.wheel(-3); r.frame(); expect(r.sent.at(-1)).toEqual([5, 0xfe]); // -2.8 -> -2, the rest carries
  });
  it('reset drops pending motion', () => {
    const r = rig();
    r.out.moveAbs(0.9, 0.9); r.out.reset(); r.frame();
    expect(r.sent).toEqual([]);
  });
});

describe('MouseModel, absolute backend', () => {
  it('pointAt maps through letterbox to the wire range', () => {
    const r = rig(true);
    r.model.pointAt({ x: 10 + 480, y: 20 + 270 });
    r.out.flush();
    expect(r.sent).toEqual([[3, 0, 0, 0, 0]]);
    r.model.pointAt({ x: 10, y: 20 });
    r.out.flush();
    expect(r.sent.at(-1)).toEqual([3, 0x80, 0, 0x80, 0]);
    r.model.pointAt({ x: 5000, y: 5000 });
    r.out.flush();
    expect(r.sent.at(-1)).toEqual([3, 0x7f, 0xff, 0x7f, 0xff]);
  });
  it('moveBy moves the virtual cursor in picture fractions and clamps at the edge', () => {
    const r = rig(true);
    r.model.moveBy(96, 0);
    expect(r.model.cursor.x).toBeCloseTo(0.6, 6);
    r.model.moveBy(10000, -10000);
    expect(r.model.cursor).toEqual({ x: 1, y: 0 });
  });
  it('zoom makes the same finger travel move the cursor less', () => {
    const a = rig(true); a.model.moveBy(96, 0);
    const b = rig(true, undefined, { scale: 2, tx: 0, ty: 0 }); b.model.moveBy(96, 0);
    expect(b.model.cursor.x - 0.5).toBeCloseTo((a.model.cursor.x - 0.5) / 2, 6);
  });
  it('moveRemote does nothing', () => {
    const r = rig(true);
    r.model.moveRemote(50, 50); r.out.flush();
    expect(r.sent).toEqual([]);
  });
});

describe('MouseModel, relative backend', () => {
  it('moveBy sends remote pixels (picture is drawn at half size here)', () => {
    const r = rig(false);
    r.model.moveBy(100, -50); r.out.flush();
    expect(r.sent).toEqual([[4, 127, 0x9c, 73, 0]]); // 200 split in i8 steps
  });
  it('never sends absolute', () => {
    const r = rig(false);
    r.model.pointAt({ x: 100, y: 100 }); r.model.pointAt({ x: 130, y: 100 }); r.out.flush();
    expect(r.sent.every((m) => m[0] !== 3)).toBe(true);
  });
  it('pointAt without lock moves by the pointer travel 1:1 in remote pixels', () => {
    const r = rig(false);
    r.model.pointAt({ x: 100, y: 100 });
    r.model.pointAt({ x: 130, y: 90 });
    r.out.flush();
    expect(r.sent).toEqual([[4, 30, 0xf6]]);
  });
  it('breakTrack avoids a jump after the pointer re-enters', () => {
    const r = rig(false);
    r.model.pointAt({ x: 100, y: 100 });
    r.model.breakTrack();
    r.model.pointAt({ x: 700, y: 400 });
    r.out.flush();
    expect(r.sent).toEqual([]);
  });
  it('moveRemote sends the raw delta and tracks the estimate', () => {
    const r = rig(false);
    r.model.moveRemote(192, 0); r.out.flush();
    expect(r.sent).toEqual([[4, 127, 0, 65, 0]]);
    expect(r.model.cursor.x).toBeCloseTo(0.6, 6);
  });
  it('switching backend mid-session continues from the virtual cursor', () => {
    const r = rig(true);
    r.model.moveBy(96, 0);
    r.model.absolute = false;
    r.model.absolute = true;
    r.model.moveBy(0, 54);
    expect(r.model.cursor.x).toBeCloseTo(0.6, 6);
    expect(r.model.cursor.y).toBeCloseTo(0.6, 6);
  });
});

describe('helpers', () => {
  it('gain is bounded', () => {
    expect(gainFor(0)).toBe(Tuning.GAIN_MIN);
    expect(gainFor(100)).toBe(Tuning.GAIN_MAX);
    expect(gainFor(0.5)).toBeGreaterThan(Tuning.GAIN_MIN);
  });
  it('wheel: scrolling down in the browser is negative on the wire', () => {
    expect(wheelTicks(100, 0)).toBe(-1);
    expect(wheelTicks(-250, 0)).toBe(2.5);
    expect(wheelTicks(3, 1)).toBe(-3);
    expect(wheelTicks(1, 2)).toBe(-10);
  });
  it('DOM buttons to wire buttons', () => {
    expect([0, 1, 2, 3, 4, 5].map(wireButton)).toEqual([0, 2, 1, 3, 4, null]);
    // `buttons` bits: 1 left, 2 right, 4 middle, 8 back, 16 forward.
    expect([...wireButtons(0)]).toEqual([]);
    expect([...wireButtons(1 | 2)]).toEqual([0, 1]);
    expect([...wireButtons(4 | 8 | 16 | 32)]).toEqual([2, 3, 4]);
  });
});
