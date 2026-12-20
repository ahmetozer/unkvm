// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Ahmet OZER

import { describe, expect, it } from 'vitest';
import {
  MEASURED_KEY, SHAPE_KEY, aspectName, assumedAspect, defaultShape, loadMeasured, loadShape, parseShape, resolveShape, saveMeasured, saveShape, shapeName,
  shapeStatus, shapedBox, shapedSize, sizeShapeLabel, type ShapePref,
} from './shape';
import { MouseModel, MouseSender, type Frame } from './input/mouse';
import { clientToNorm, identityView, normToClient, pictureRect, zoomAt } from './input/geometry';
import { parseCapture, sizeOptions } from './capturemode';

const dongle = [
  { width: 1920, height: 1080 }, { width: 1600, height: 1200 }, { width: 1360, height: 768 }, { width: 1280, height: 1024 },
  { width: 1280, height: 960 }, { width: 1280, height: 720 }, { width: 1024, height: 768 }, { width: 800, height: 600 },
  { width: 720, height: 576 }, { width: 720, height: 480 }, { width: 640, height: 480 },
];

describe('labels', () => {
  it('name the shape of every mode of the real dongle', () => {
    expect(dongle.map(sizeShapeLabel)).toEqual([
      '1920×1080 (16:9)', '1600×1200 (4:3)', '1360×768 (16:9)', '1280×1024 (5:4)', '1280×960 (4:3)', '1280×720 (16:9)',
      '1024×768 (4:3)', '800×600 (4:3)', '720×576 (5:4)', '720×480 (3:2)', '640×480 (4:3)',
    ]);
    expect(shapeName(1920, 1200)).toBe('16:10');
    expect(shapeName(1000, 700)).toBe('1.43');
    expect(shapeName(0, 0)).toBe('');
    expect(aspectName(16 / 9)).toBe('16:9');
  });
  it('the capture select lists the modes as the device enumerates them, with the shape', () => {
    const info = parseCapture({ capture: { modes: [{ width: 640, height: 480, fps: [30] }, { width: 1280, height: 720, fps: [30] }], wanted: { width: 640, height: 480, fps: 30 }, current: null, active: false } })!;
    expect(sizeOptions(info).map(sizeShapeLabel)).toEqual(['640×480 (4:3)', '1280×720 (16:9)']);
  });
});

const cur640 = { width: 640, height: 480 };
const auto: ShapePref = { mode: 'auto', manual: '16:9' };
const input = (over: Partial<Parameters<typeof resolveShape>[1]> = {}) => ({ modes: dongle, current: cur640, measured: null, bars: false, ...over });

describe('assumption (nothing measured yet)', () => {
  it('16:9 when the device offers 16:9 and other shapes and the mode in use is not 16:9', () => {
    expect(assumedAspect(dongle, cur640)).toBeCloseTo(16 / 9);
    expect(assumedAspect(dongle, { width: 1280, height: 1024 })).toBeCloseTo(16 / 9);
  });
  it('as captured at 16:9 (also 1360x768), with no modes, no 16:9 mode or no current mode', () => {
    expect(assumedAspect(dongle, { width: 1280, height: 720 })).toBeNull();
    expect(assumedAspect(dongle, { width: 1360, height: 768 })).toBeNull();
    expect(assumedAspect([], cur640)).toBeNull();
    expect(assumedAspect(dongle.filter((m) => m.width / m.height < 1.7), cur640)).toBeNull();
    expect(assumedAspect(dongle, null)).toBeNull();
  });
});

describe('the three choices', () => {
  it('Off is as captured; Manual is the chosen ratio whatever the device offers', () => {
    expect(resolveShape({ mode: 'off', manual: '4:3' }, input())).toMatchObject({ aspect: null, source: 'off' });
    for (const [r, v] of [['16:9', 16 / 9], ['16:10', 1.6], ['4:3', 4 / 3], ['5:4', 1.25]] as const) {
      expect(resolveShape({ mode: 'manual', manual: r }, input({ modes: [], current: null }))).toMatchObject({ aspect: v, source: 'manual' });
    }
  });
  it('Auto without a measurement assumes, and says so', () => {
    const r = resolveShape(auto, input());
    expect(r).toMatchObject({ source: 'assumed' });
    expect(r.aspect).toBeCloseTo(16 / 9);
    expect(shapeStatus(r)).toBe('16:9 (assumed)');
    const none = resolveShape(auto, input({ current: { width: 1280, height: 720 } }));
    expect(none).toMatchObject({ aspect: null, source: 'none' });
    expect(shapeStatus(none)).toBe('as captured (nothing measured yet)');
  });
  it('Auto with a measurement uses it in a mode that scales without bars, and not where bars show', () => {
    const r = resolveShape(auto, input({ measured: 1.6 }));
    expect(r).toMatchObject({ aspect: 1.6, source: 'measured' });
    expect(shapeStatus(r)).toBe('16:10 (measured)');
    // bars in this mode: the picture inside the bars has the right shape already
    const bars = resolveShape(auto, input({ measured: 1.6, bars: true }));
    expect(bars.aspect).toBeNull();
    expect(shapeStatus(bars)).toBe('as captured (source 16:10, measured)');
    // a frame that already has the source's shape needs nothing
    expect(resolveShape(auto, input({ measured: 1.6, current: { width: 1920, height: 1200 } })).aspect).toBeNull();
    // the measurement beats the assumption
    expect(resolveShape(auto, input({ measured: 4 / 3 })).aspect).toBeNull();
  });
});

describe('layout', () => {
  it('shaped size keeps the height; as captured is unchanged', () => {
    expect(shapedSize({ width: 640, height: 480 }, 16 / 9).width).toBeCloseTo((480 * 16) / 9, 6);
    expect(shapedSize({ width: 640, height: 480 }, 16 / 9).height).toBe(480);
    expect(shapedSize({ width: 640, height: 480 }, null)).toEqual({ width: 640, height: 480 });
    expect(shapedSize({ width: 0, height: 0 }, 16 / 9)).toEqual({ width: 0, height: 0 });
  });
  it('the box fits and centres in the surface, for wide and tall surfaces and fullscreen', () => {
    const wide = shapedBox({ width: 1000, height: 400 }, 16 / 9)!;
    expect(wide.height).toBeCloseTo(400);
    expect(wide.width).toBeCloseTo((400 * 16) / 9);
    expect(wide.left).toBeCloseTo((1000 - wide.width) / 2);
    expect(wide.top).toBeCloseTo(0);
    const tall = shapedBox({ width: 400, height: 1000 }, 4 / 3)!;
    expect(tall.width).toBeCloseTo(400);
    expect(tall.height).toBeCloseTo(300);
    expect(tall.top).toBeCloseTo(350);
    expect(shapedBox({ width: 400, height: 1000 }, null)).toBeNull();
    expect(shapedBox({ width: 0, height: 0 }, 1.5)).toBeNull();
  });
});

describe('pointer mapping is exact under every shape', () => {
  const prefs: ShapePref[] = [
    { mode: 'manual', manual: '16:9' }, { mode: 'manual', manual: '16:10' }, { mode: 'manual', manual: '4:3' }, { mode: 'manual', manual: '5:4' },
    { mode: 'off', manual: '16:9' }, { mode: 'auto', manual: '16:9' },
  ];
  const shapes = prefs;
  const aspectOf = (sh: ShapePref, measured: number | null = null) => resolveShape(sh, { modes: dongle, current: cur, measured, bars: false }).aspect;
  const surfaces = [{ left: 10, top: 20, width: 960, height: 540 }, { left: 0, top: 0, width: 400, height: 800 }, { left: 5, top: 5, width: 1920, height: 1080 }];
  const frame = { width: 640, height: 480 };
  const cur = { width: 640, height: 480 };
  const rect = (sh: ShapePref, s: (typeof surfaces)[number], view = identityView) => {
    const a = aspectOf(sh);
    return { a, r: pictureRect(s, shapedSize(frame, a), view), v: shapedSize(frame, a) };
  };

  it('the input layer draws the picture exactly where the layout puts the element', () => {
    for (const sh of shapes) for (const s of surfaces) {
      const { a, r } = rect(sh, s);
      const box = shapedBox(s, a ?? frame.width / frame.height);
      expect(r.left).toBeCloseTo(s.left + box!.left, 6);
      expect(r.top).toBeCloseTo(s.top + box!.top, 6);
      expect(r.width).toBeCloseTo(box!.width, 6);
      expect(r.height).toBeCloseTo(box!.height, 6);
    }
  });
  it('centre and corners of the displayed rectangle are 0.5 and 0..1, also zoomed', () => {
    for (const sh of shapes) for (const s of surfaces) for (const zoom of [1, 2.5]) {
      const view = zoom === 1 ? identityView : zoomAt(identityView, zoom, { x: s.width / 3, y: s.height / 4 }, { x: 0, y: 0 }, s, 1, 8);
      const { r, v } = rect(sh, s, view);
      const at = (fx: number, fy: number) => clientToNorm({ x: r.left + fx * r.width, y: r.top + fy * r.height }, s, v, view, false);
      for (const [fx, fy] of [[0.5, 0.5], [0, 0], [1, 0], [0, 1], [1, 1], [0.25, 0.75]]) {
        const n = at(fx, fy);
        expect(n.x).toBeCloseTo(fx, 9);
        expect(n.y).toBeCloseTo(fy, 9);
        const back = normToClient({ x: fx, y: fy }, s, v, view);
        expect(back.x).toBeCloseTo(r.left + fx * r.width, 6);
      }
    }
  });
  // Wire coordinates as signed 16-bit values; a float rounding step (1 in 65535) is not a different target.
  const wire = (m: number[]) => [(m[1] << 8) | m[2], (m[3] << 8) | m[4]].map((v) => Math.round(((v << 16) >> 16) / 4) * 4).join(',');
  function rig(sh: ShapePref, s: (typeof surfaces)[number]) {
    const sent: number[][] = [];
    let pending: (() => void) | null = null;
    const f: Frame = { schedule: (fn) => ((pending = fn), 1), cancel: () => (pending = null) };
    const out = new MouseSender((m) => sent.push([...m]), f);
    const v = shapedSize(frame, aspectOf(sh));
    const model = new MouseModel(out, () => ({ surface: s, video: v, view: identityView }));
    const flush = () => { const p = pending; pending = null; p?.(); };
    return { sent, model, flush, v };
  }
  it('direct touch: a tap at the displayed centre and corners sends the same absolute target for every shape', () => {
    const want: Record<string, string> = {};
    for (const sh of shapes) for (const s of surfaces) {
      const g = rig(sh, s);
      const r = pictureRect(s, g.v, identityView);
      for (const [name, fx, fy] of [['c', 0.5, 0.5], ['tl', 0, 0], ['br', 1, 1]] as const) {
        g.model.pointAt({ x: r.left + fx * r.width, y: r.top + fy * r.height });
        g.flush();
        const w = wire(g.sent.pop()!);
        want[name] ??= w;
        expect(w, `${sh} ${name}`).toBe(want[name]);
      }
    }
  });
  it('touchpad: moving the cursor by half the displayed size from the centre reaches the same corner for every shape', () => {
    let first: string | null = null;
    for (const sh of shapes) for (const s of surfaces) {
      const g = rig(sh, s);
      const r = pictureRect(s, g.v, identityView);
      g.model.moveBy(r.width / 2, r.height / 2);
      g.flush();
      const w = wire(g.sent.pop()!);
      first ??= w;
      expect(w, `${sh}`).toBe(first);
    }
  });
});

describe('persistence', () => {
  const store = () => {
    const m = new Map<string, string>();
    return { getItem: (k: string) => m.get(k) ?? null, setItem: (k: string, v: string) => void m.set(k, v), m };
  };
  it('saves and loads the choice; anything else is Auto', () => {
    const s = store();
    expect(loadShape(s)).toEqual(defaultShape);
    for (const p of [{ mode: 'manual', manual: '5:4' }, { mode: 'off', manual: '16:9' }, { mode: 'auto', manual: '4:3' }] as ShapePref[]) {
      saveShape(s, p);
      expect(loadShape(s)).toEqual(p);
    }
    s.m.set(SHAPE_KEY, '{"mode":"zoom","manual":"21:9"}');
    expect(loadShape(s)).toEqual(defaultShape);
    s.m.set(SHAPE_KEY, 'not json');
    expect(loadShape(s)).toEqual(defaultShape);
  });
  it('reads what the first version saved', () => {
    expect(parseShape('4:3')).toEqual({ mode: 'manual', manual: '4:3' });
    expect(parseShape('captured')).toEqual({ mode: 'off', manual: '16:9' });
    expect(parseShape('auto')).toEqual(defaultShape);
    const s = store();
    s.m.set(SHAPE_KEY, '16:10');
    expect(loadShape(s)).toEqual({ mode: 'manual', manual: '16:10' });
  });
  it('the measured aspect is a plain number, kept per browser', () => {
    const s = store();
    expect(loadMeasured(s)).toBeNull();
    saveMeasured(s, 1.6);
    expect(s.m.get(MEASURED_KEY)).toBe('1.6');
    expect(loadMeasured(s)).toBe(1.6);
    s.m.set(MEASURED_KEY, '0');
    expect(loadMeasured(s)).toBeNull();
    s.m.set(MEASURED_KEY, 'x');
    expect(loadMeasured(s)).toBeNull();
  });
  it('missing or throwing storage is fine', () => {
    expect(loadShape(null)).toEqual(defaultShape);
    expect(loadMeasured(null)).toBeNull();
    const bad = { getItem: () => { throw new Error('blocked'); }, setItem: () => { throw new Error('blocked'); } };
    expect(loadShape(bad)).toEqual(defaultShape);
    expect(loadMeasured(bad)).toBeNull();
    expect(() => saveShape(bad, auto)).not.toThrow();
    expect(() => saveMeasured(bad, 1.5)).not.toThrow();
  });
});
