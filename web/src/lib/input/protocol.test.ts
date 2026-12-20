// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Ahmet OZER

import { describe, expect, it } from 'vitest';
import { encAbsolute, encButton, encKey, encRelative, encReleaseAll, encWheel, normToWire } from './protocol';
import { Msg } from '../control';

const a = (u: Uint8Array) => [...u];

describe('protocol encoders', () => {
  it('uses the same type ids as ControlClient', () => {
    expect(a(encKey(1, true))[0]).toBe(Msg.key);
    expect(a(encButton(0, true))[0]).toBe(Msg.button);
    expect(a(encAbsolute(0, 0))[0]).toBe(Msg.absolute);
    expect(encRelative(1, 1)[0][0]).toBe(Msg.relative);
    expect(a(encWheel(1))[0]).toBe(Msg.wheel);
    expect(a(encReleaseAll())[0]).toBe(Msg.releaseAll);
  });
  it('key and button', () => {
    expect(a(encKey(77, true))).toEqual([1, 77, 1]);
    expect(a(encKey(77, false))).toEqual([1, 77, 0]);
    expect(a(encButton(2, true))).toEqual([2, 2, 1]);
  });
  it('absolute is big-endian i16', () => {
    expect(a(encAbsolute(-32768, 32767))).toEqual([3, 0x80, 0x00, 0x7f, 0xff]);
    expect(a(encAbsolute(1, -2))).toEqual([3, 0, 1, 0xff, 0xfe]);
    expect(a(encAbsolute(99999, -99999))).toEqual([3, 0x7f, 0xff, 0x80, 0x00]);
  });
  it('normalised to wire range', () => {
    expect(normToWire(0)).toBe(-32768);
    expect(normToWire(1)).toBe(32767);
    expect(normToWire(0.5)).toBe(0);
    expect(normToWire(-3)).toBe(-32768);
    expect(normToWire(7)).toBe(32767);
  });
  it('relative is split into i8 steps and chunked to 64 pairs', () => {
    expect(encRelative(0, 0)).toEqual([]);
    expect(a(encRelative(5, -3)[0])).toEqual([4, 5, 0xfd]);
    expect(a(encRelative(300, 0)[0])).toEqual([4, 127, 0, 127, 0, 46, 0]);
    const big = encRelative(127 * 70, 0);
    expect(big.length).toBe(2);
    expect(big[0].length).toBe(1 + 128);
    expect(big[1].length).toBe(1 + 12);
    for (const m of big) expect(m.length).toBeLessThanOrEqual(1 + 128);
  });
  it('never emits -128 and keeps the sum', () => {
    const msgs = encRelative(-1000, 333);
    let sx = 0;
    let sy = 0;
    for (const m of msgs)
      for (let i = 1; i < m.length; i += 2) {
        const x = (m[i] << 24) >> 24;
        const y = (m[i + 1] << 24) >> 24;
        expect(x).toBeGreaterThanOrEqual(-127);
        sx += x;
        sy += y;
      }
    expect([sx, sy]).toEqual([-1000, 333]);
  });
  it('wheel is one signed byte', () => {
    expect(a(encWheel(-1))).toEqual([5, 0xff]);
    expect(a(encWheel(500))).toEqual([5, 127]);
  });
});
