// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Ahmet OZER

import { describe, expect, it } from 'vitest';
import { readFileSync } from 'node:fs';
import { CHUNK_HEADER, MAX_MESSAGE, MAX_PENDING, Reassembler, newer, parseChunk, split, type ChunkOut } from './mjpegchunk';
import { hex } from './wire';

const V = JSON.parse(readFileSync(new URL('../../../../src/remote/vectors.json', import.meta.url), 'utf8')) as {
  mjpeg_chunks: { comment: string; seq: number; max_message: number; message_hex: string; chunks_hex: string[] }[];
  mjpeg_reassembly: { name: string; chunks_hex: string[]; out: ({ complete: number; data_hex: string } | { discarded: number })[] }[];
};

const fromHex = (h: string) => new Uint8Array((h.match(/../g) ?? []).map((x) => parseInt(x, 16)));
const flat = (o: ChunkOut[]) => o.map((x) => (x.kind === 'complete' ? { complete: x.seq, data_hex: hex(x.data) } : { discarded: x.seq }));

describe('mjpeg chunks', () => {
  it('are cut as the server cuts them (src/remote/vectors.json)', () => {
    for (const c of V.mjpeg_chunks) {
      expect(split(c.seq, fromHex(c.message_hex), c.max_message).map(hex), c.comment).toEqual(c.chunks_hex);
    }
  });

  it('are put together as the server does, loss, reorder, duplicates, bad chunks and all', () => {
    for (const s of V.mjpeg_reassembly) {
      const r = new Reassembler();
      const out: ChunkOut[] = [];
      for (const c of s.chunks_hex) out.push(...r.push(fromHex(c)));
      expect(flat(out), s.name).toEqual(s.out);
    }
  });

  it('cuts a small message with a tiny max size into pinned bytes (the camera direction uses the same cutter)', () => {
    // max 16 bytes: 12-byte header, 4 payload bytes per chunk.
    expect(split(7, new Uint8Array([1, 2, 3, 4, 5]), 16).map(hex)).toEqual([
      '07000000' + '0000' + '0200' + '05000000' + '01020304',
      '07000000' + '0100' + '0200' + '05000000' + '05',
    ]);
    // Empty: still one chunk, header only.
    expect(split(0x01020304, new Uint8Array(0), 16).map(hex)).toEqual(['04030201' + '0000' + '0100' + '00000000']);
  });

  it('a 1080p-sized picture in 16 KiB messages, shuffled', () => {
    const msg = new Uint8Array(300_000).map((_, i) => (i * 31) & 255);
    const chunks = split(42, msg);
    expect(chunks.length).toBe(Math.ceil(msg.length / (MAX_MESSAGE - CHUNK_HEADER)));
    expect(chunks.every((c) => c.length <= MAX_MESSAGE)).toBe(true);
    const order = chunks.map((_, i) => i).sort((a, b) => ((a * 7919) % 13) - ((b * 7919) % 13));
    const r = new Reassembler();
    const out = order.flatMap((i) => r.push(chunks[i]));
    expect(out.length).toBe(1);
    expect(out[0].kind).toBe('complete');
    expect((out[0] as { data: Uint8Array }).data).toEqual(msg);
    expect(r.inProgress).toBe(0);
  });

  it('never holds more than a few pictures in progress', () => {
    const r = new Reassembler();
    for (let s = 1; s <= 50; s++) r.push(split(s, new Uint8Array(100), 40)[0]);
    expect(r.inProgress).toBe(MAX_PENDING);
  });

  it('reads chunk headers inside a larger buffer and orders seqs across the wrap', () => {
    const c = split(9, new Uint8Array([1, 2, 3]))[0];
    const big = new Uint8Array(c.length + 4);
    big.set(c, 4);
    const p = parseChunk(big.subarray(4))!;
    expect(p.h).toEqual({ seq: 9, index: 0, count: 1, total: 3 });
    expect(Array.from(p.payload)).toEqual([1, 2, 3]);
    expect(newer(0, 0xffffffff)).toBe(true);
    expect(newer(0xffffffff, 0)).toBe(false);
    expect(newer(5, 5)).toBe(false);
  });
});
