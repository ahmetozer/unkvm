// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Ahmet OZER

import { describe, expect, it } from 'vitest';
import { FakeChannel } from './fakechannel';
import { CameraChannel, type CameraSocket } from './camerachannel';
import { CHUNK_HEADER, MAX_MESSAGE, Reassembler, parseChunk } from './mjpegchunk';
import { encodeFrameHeader } from '../camera';

const tick = () => new Promise((r) => setTimeout(r, 0));

function listen(s: CameraSocket) {
  const got: unknown[] = [];
  const closed: { code: number; reason: string }[] = [];
  let opened = 0;
  s.onopen = () => opened++;
  s.onmessage = (e) => got.push(e.data);
  s.onclose = (e) => closed.push(e);
  return { got, closed, opened: () => opened };
}

function frame(seq: number, jpegBytes: number): Uint8Array<ArrayBuffer> {
  const f = new Uint8Array(24 + jpegBytes);
  f.set(encodeFrameHeader(640, 480, seq, 1_700_000_000_000), 0);
  for (let i = 24; i < f.length; i++) f[i] = (i * 7) & 255;
  return f;
}

describe('CameraChannel', () => {
  it('sends text as is, opens on the next tick, hands on the device text', async () => {
    const ch = new FakeChannel();
    const s = new CameraChannel(ch).attach();
    const l = listen(s);
    await tick();
    expect(l.opened()).toBe(1);
    s.send(JSON.stringify({ start: true }));
    expect(ch.sent).toEqual(['{"start":true}']);
    ch.deliver('{"ack":1}');
    expect(l.got).toEqual(['{"ack":1}']);
  });

  it('cuts a 40 000-byte frame into 3 chunks in order with the frame seq and total', async () => {
    const ch = new FakeChannel();
    const s = new CameraChannel(ch).attach();
    await tick();
    const f = frame(9, 40_000 - 24);
    expect(f.length).toBe(40_000);
    s.send(f);
    const chunks = ch.sent as Uint8Array[];
    expect(chunks.length).toBe(3);
    const stride = MAX_MESSAGE - CHUNK_HEADER;
    chunks.forEach((c, i) => {
      expect(c.length).toBeLessThanOrEqual(MAX_MESSAGE);
      const p = parseChunk(c)!;
      expect(p.h).toEqual({ seq: 9, index: i, count: 3, total: 40_000 });
      expect(p.payload).toEqual(f.subarray(i * stride, Math.min(f.length, (i + 1) * stride)));
    });
    expect(chunks[0].length).toBe(MAX_MESSAGE);
    expect(chunks[2].length).toBe(CHUNK_HEADER + 40_000 - 2 * stride);
    // The device's reassembler gets the frame back whole.
    const re = new Reassembler();
    const out = chunks.flatMap((c) => re.push(c));
    expect(out).toEqual([{ kind: 'complete', seq: 9, data: f }]);
  });

  it('bufferedAmount comes from the data channel', async () => {
    const ch = new FakeChannel();
    const s = new CameraChannel(ch).attach();
    await tick();
    ch.bufferedAmount = 12345;
    expect(s.bufferedAmount).toBe(12345);
  });

  it('closing the socket sends stop; the channel closing closes the socket; a closed channel never opens', async () => {
    const ch = new FakeChannel();
    const cc = new CameraChannel(ch);
    const s = cc.attach();
    const l = listen(s);
    await tick();
    s.close();
    await tick();
    expect(ch.sent).toEqual(['{"stop":true}']);
    expect(l.closed.length).toBe(1);
    const l2 = listen(cc.attach());
    await tick();
    ch.close();
    expect(l2.closed.length).toBe(1);
    expect(l2.closed[0].reason).toMatch(/lost/);
    expect(ch.listeners('message')).toBe(0);
    const dead = new FakeChannel();
    dead.readyState = 'closed';
    const l3 = listen(new CameraChannel(dead).attach());
    await tick();
    expect(l3.opened()).toBe(0);
    expect(l3.closed.length).toBe(1);
  });
});
