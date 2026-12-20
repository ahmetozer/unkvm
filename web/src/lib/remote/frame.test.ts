// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Ahmet OZER

import { describe, expect, it } from 'vitest';
import { readFileSync } from 'node:fs';
import { BODY, END, HEADER, decode, encode } from './frame';
import { hex } from './wire';

const V = JSON.parse(readFileSync(new URL('../../../../src/remote/vectors.json', import.meta.url), 'utf8')) as {
  frames: { type: number; flags: number; id: number; payload_hex: string; hex: string }[];
};

const fromHex = (h: string) => new Uint8Array((h.match(/../g) ?? []).map((x) => parseInt(x, 16)));

describe('api frames', () => {
  it('match the server (src/remote/vectors.json)', () => {
    for (const f of V.frames) {
      const b = encode(f.type, f.flags, f.id, fromHex(f.payload_hex));
      expect(hex(b)).toBe(f.hex);
      const d = decode(b)!;
      expect([d.type, d.flags, d.id, hex(d.payload)]).toEqual([f.type, f.flags, f.id, f.payload_hex]);
    }
  });

  it('round trip, from an ArrayBuffer too, and short messages are refused', () => {
    const payload = new Uint8Array(70000).map((_, i) => i & 255);
    const b = encode(BODY, END, 0xfffffffe, payload);
    const d = decode(b.buffer as ArrayBuffer)!;
    expect(d.id).toBe(0xfffffffe);
    expect(d.payload).toEqual(payload);
    expect(decode(new Uint8Array(HEADER - 1))).toBeNull();
    expect(decode(new Uint8Array(HEADER))!.payload.length).toBe(0);
  });

  it('reads a frame that sits inside a larger buffer', () => {
    const big = new Uint8Array(20);
    big.set(encode(BODY, 0, 7, new Uint8Array([9, 9])), 5);
    const d = decode(big.subarray(5, 13))!;
    expect(d.id).toBe(7);
    expect(Array.from(d.payload)).toEqual([9, 9]);
  });
});
