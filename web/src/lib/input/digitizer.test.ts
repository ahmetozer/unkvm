// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Ahmet OZER

import { afterEach, describe, expect, it, vi } from 'vitest';
import {
  DigitizerSender, effectiveTouch, encPen, encTouch, PalmRejection, PenFlag, PenState, penSample, tiltOf, TouchState,
  type PenEventLike, type PenSample,
} from './digitizer';
import { Tuning } from './config';

const ev = (p: Partial<PenEventLike> = {}): PenEventLike => ({ clientX: 0, clientY: 0, buttons: 0, ...p });
const centre = { x: 0.5, y: 0.5 };

describe('wire format', () => {
  it('a pen sample is 9 bytes, big endian', () => {
    const s: PenSample = { flags: 9, x: -32768, y: 32767, pressure: 0x1234, tiltX: -90, tiltY: 45 };
    expect([...encPen([s, s])].slice(0, 10)).toEqual([8, 9, 0x80, 0, 0x7f, 0xff, 0x12, 0x34, 0xa6, 45]);
    expect(encPen([s, s]).length).toBe(19);
  });
  it('a touch frame counts its contacts, 6 bytes each', () => {
    expect([...encTouch([{ id: 2, tip: true, x: 1, y: -2 }])]).toEqual([9, 1, 2, 1, 0, 1, 0xff, 0xfe]);
    expect([...encTouch([])]).toEqual([9, 0]);
  });
});

describe('penSample', () => {
  it('tip, barrel and hover; pressure only while the tip touches', () => {
    expect(penSample(ev({ buttons: 1, pressure: 1 }), centre)).toMatchObject({ flags: PenFlag.inRange | PenFlag.tip, pressure: 65535 });
    expect(penSample(ev({ buttons: 3, pressure: 0.5 }), centre).flags).toBe(PenFlag.inRange | PenFlag.tip | PenFlag.barrel);
    expect(penSample(ev({ buttons: 2, pressure: 0 }), centre)).toMatchObject({ flags: PenFlag.inRange | PenFlag.barrel, pressure: 0 });
    expect(penSample(ev({ pressure: 0.5 }), centre)).toMatchObject({ flags: PenFlag.inRange, pressure: 0 });
  });
  it('the eraser end inverts while it hovers and erases, without the tip, when it presses', () => {
    expect(penSample(ev({ buttons: 32 }), centre).flags).toBe(PenFlag.inRange | PenFlag.invert);
    expect(penSample(ev({ buttons: 33, pressure: 0.5 }), centre)).toMatchObject({
      flags: PenFlag.inRange | PenFlag.invert | PenFlag.eraser,
      pressure: 32768,
    });
  });
  it('tilt from tiltX/tiltY, else from altitude and azimuth', () => {
    expect(tiltOf(ev({ tiltX: 30.4, tiltY: -100 }))).toEqual({ x: 30, y: -90 });
    expect(tiltOf(ev({ altitudeAngle: Math.PI / 4, azimuthAngle: 0 }))).toEqual({ x: 45, y: 0 });
    expect(tiltOf(ev({ tiltX: 0, tiltY: 0, altitudeAngle: Math.PI / 4, azimuthAngle: Math.PI / 2 }))).toEqual({ x: 0, y: 45 });
    expect(tiltOf(ev({ altitudeAngle: 0, azimuthAngle: Math.PI }))).toEqual({ x: -90, y: 0 });
    expect(tiltOf(ev({ altitudeAngle: Math.PI / 2 }))).toEqual({ x: 0, y: 0 });
  });
});

describe('PenState', () => {
  const at = (inside: boolean) => () => ({ n: centre, inside });
  it('hovering off the picture is out of range, once; a stroke dragged off it goes on', () => {
    const p = new PenState();
    expect(p.samples([ev()], at(false))).toEqual([]);
    p.samples([ev()], at(true));
    expect(p.samples([ev(), ev()], at(false)).map((s) => s.flags)).toEqual([0]);
    expect(p.inRange).toBe(false);
    expect(p.samples([ev({ buttons: 1, pressure: 0.2 })], at(false))[0].flags).toBe(PenFlag.inRange | PenFlag.tip);
    expect(p.pressing).toBe(true);
    expect(p.leave()).toEqual([{ flags: 0, x: 0, y: 0, pressure: 0, tiltX: 0, tiltY: 0 }]);
    expect(p.leave()).toEqual([]);
  });
});

describe('TouchState', () => {
  it('gives each finger the lowest free id and reports a lifted one once', () => {
    const t = new TouchState();
    t.down(10, 1, 1, 10);
    expect(t.down(11, 2, 2, 10)[0].contacts.map((c) => c.id)).toEqual([0, 1]);
    expect(t.up(10)).toEqual([{ contacts: [{ id: 1, tip: true, x: 2, y: 2 }, { id: 0, tip: false, x: 1, y: 1 }], change: true }]);
    expect(t.up(10)).toEqual([]);
    expect(t.down(12, 3, 3, 10)[0].contacts.map((c) => c.id)).toEqual([1, 0]);
    expect(t.move(11, 4, 4)[0].change).toBe(false);
    expect(t.move(11, 4, 4)).toEqual([]);
    expect(t.liftAll()).toEqual([{ contacts: [], change: true }]);
    expect(t.liftAll()).toEqual([]);
  });
  it('ignores fingers beyond the device\'s contacts', () => {
    const t = new TouchState();
    t.down(1, 0, 0, 1);
    expect(t.down(2, 0, 0, 1)).toEqual([]);
    expect(t.move(2, 5, 5)).toEqual([]);
    expect(t.up(2)).toEqual([]);
  });
});

describe('TouchState.liftEach', () => {
  it('lists every finger once with tip off and gives their pointerIds', () => {
    const t = new TouchState();
    t.down(10, 1, 1, 10);
    t.down(11, 2, 2, 10);
    expect(t.liftEach()).toEqual({
      frames: [{ contacts: [{ id: 0, tip: false, x: 1, y: 1 }, { id: 1, tip: false, x: 2, y: 2 }], change: true }],
      pointerIds: [10, 11],
    });
    expect(t.size).toBe(0);
    expect(t.liftEach()).toEqual({ frames: [], pointerIds: [] });
  });
});

describe('PalmRejection', () => {
  function make(grace = 300, stale = 5000) {
    const clock = { t: 1000 };
    return { clock, p: new PalmRejection(() => clock.t, grace, stale) };
  }
  it('lets fingers through while no pen is near', () => {
    const { p } = make();
    expect(p.blocking).toBe(false);
    expect(p.down(1)).toBe(true);
    expect(p.ignores(1)).toBe(false);
    expect(p.up(1)).toBe(false);
  });
  it('ignores fingers while the pen is near and for the grace period after it leaves', () => {
    const { clock, p } = make();
    expect(p.pen(true)).toBe(true);
    expect(p.pen(true)).toBe(false); // already near: nothing more to lift
    expect(p.down(1)).toBe(false);
    clock.t += 100;
    p.pen(false);
    clock.t += 299;
    expect(p.down(2)).toBe(false);
    clock.t += 1;
    expect(p.blocking).toBe(false);
    expect(p.down(3)).toBe(true);
  });
  it('a finger ignored stays ignored until it lifts, after the grace period too', () => {
    const { clock, p } = make();
    p.pen(true);
    p.down(1);
    p.pen(false);
    clock.t += 10_000;
    expect(p.ignores(1)).toBe(true);
    expect(p.up(1)).toBe(true);
    expect(p.ignores(1)).toBe(false);
    expect(p.down(1)).toBe(true);
  });
  it('the pen coming back in the grace period asks for a lift again (harmless: fingers down then are ignored)', () => {
    const { clock, p } = make();
    p.pen(true);
    p.pen(false);
    clock.t += 100;
    expect(p.pen(true)).toBe(true);
    expect(p.blocking).toBe(true);
  });
  it('fingers lifted when the pen came are ignored until they lift', () => {
    const { p } = make();
    p.ignore([7, 8]);
    expect(p.ignores(7) && p.ignores(8)).toBe(true);
    p.forgetFingers();
    expect(p.ignores(7)).toBe(false);
  });
  it('a pen silent for too long counts as gone (its leave was lost)', () => {
    const { clock, p } = make(300, 5000);
    p.pen(true);
    clock.t += 5000 + 299;
    expect(p.blocking).toBe(true);
    clock.t += 1;
    expect(p.blocking).toBe(false);
    expect(p.pen(true)).toBe(true); // back: fingers down meanwhile are lifted
  });
  it('off: nothing is blocked and no lift is asked', () => {
    const { p } = make();
    p.enabled = false;
    expect(p.pen(true)).toBe(false);
    expect(p.down(1)).toBe(true);
  });
  it('reset forgets the pen', () => {
    const { p } = make();
    p.pen(true);
    p.down(1);
    p.reset();
    expect(p.blocking).toBe(false);
    expect(p.ignores(1)).toBe(false);
  });
});

describe('DigitizerSender', () => {
  afterEach(() => vi.useRealTimers());
  const sample = (flags: number, x: number): PenSample => ({ flags, x, y: 0, pressure: 0, tiltX: 0, tiltY: 0 });
  /** [type, ...per sample or contact: [flags, x]] */
  const read = (m: Uint8Array) => {
    const v = new DataView(m.buffer);
    if (m[0] === 8) return [8, ...Array.from({ length: (m.length - 1) / 9 }, (_, i) => [m[1 + 9 * i], v.getInt16(2 + 9 * i)])];
    return [9, ...Array.from({ length: m[1] }, (_, i) => [m[3 + 6 * i], v.getInt16(4 + 6 * i)])];
  };
  function make() {
    const sent: unknown[] = [];
    const link = { busy: false, send: (m: Uint8Array) => void sent.push(read(m)), backlogged: () => link.busy };
    return { sent, link, out: new DigitizerSender(link) };
  }

  it('sends every sample at once, at most 32 a message', () => {
    const { sent, out } = make();
    out.pen(Array.from({ length: 40 }, (_, i) => sample(9, i)));
    expect(sent.map((m) => (m as unknown[]).length - 1)).toEqual([32, 8]);
  });
  it('while backlogged, moves merge and every change of state is kept in order', () => {
    vi.useFakeTimers();
    const { sent, link, out } = make();
    out.pen([sample(8, 0)]);
    link.busy = true;
    out.pen([sample(8, 1), sample(8, 2), sample(8, 3), sample(9, 4), sample(9, 5), sample(9, 6), sample(8, 7)]);
    expect(sent.length).toBe(1);
    link.busy = false;
    vi.advanceTimersByTime(Tuning.DIGI_BACKLOG_RETRY_MS);
    expect(sent[1]).toEqual([8, [8, 3], [9, 4], [9, 6], [8, 7]]);
  });
  it('merges waiting touch moves but not downs and ups', () => {
    vi.useFakeTimers();
    const { sent, link, out } = make();
    const t = new TouchState();
    link.busy = true;
    out.touch(t.down(1, 0, 0, 10));
    out.touch(t.move(1, 1, 0));
    out.touch(t.move(1, 2, 0));
    out.touch(t.up(1));
    out.flush();
    expect(sent).toEqual([[9, [1, 0]], [9, [1, 2]], [9, [0, 2]]]);
  });
});

describe('effectiveTouch', () => {
  const caps = { pen: true, touch: true, contacts: 10 };
  it('Touchscreen needs the digitizer, Direct an absolute pointer', () => {
    expect(effectiveTouch('touchscreen', 'direct', caps, false)).toBe('touchscreen');
    expect(effectiveTouch('touchscreen', 'direct', null, true)).toBe('direct');
    expect(effectiveTouch('touchscreen', 'direct', { ...caps, touch: false }, false)).toBe('touchpad');
    expect(effectiveTouch('direct', 'touchpad', caps, false)).toBe('touchpad');
  });
});
