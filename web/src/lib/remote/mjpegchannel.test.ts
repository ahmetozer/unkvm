// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Ahmet OZER

import { describe, expect, it } from 'vitest';
import { FakeChannel } from './fakechannel';
import { MjpegChannel } from './mjpegchannel';
import { split } from './mjpegchunk';
import type { SocketLike } from '../mjpeg';

const tick = () => new Promise((r) => setTimeout(r, 0));

function rig() {
  const ch = new FakeChannel();
  const m = new MjpegChannel(ch);
  const texts = () => ch.sent.filter((x): x is string => typeof x === 'string').map((x) => JSON.parse(x));
  return { ch, m, texts };
}

function listen(s: SocketLike) {
  const got: { data: unknown }[] = [];
  const closed: { code: number; reason: string }[] = [];
  let opened = 0;
  s.onopen = () => opened++;
  s.onmessage = (e) => got.push(e);
  s.onclose = (e) => closed.push(e);
  return { got, closed, opened: () => opened };
}

const message = (n: number, k = 0) => new Uint8Array(n).map((_, i) => (i * 13 + k) & 255);

describe('MjpegChannel', () => {
  it('starts the stream on attach and hands on whole messages, as a WebSocket would', async () => {
    const r = rig();
    const s = r.m.attach();
    const l = listen(s);
    await tick();
    expect(r.texts()).toEqual([{ start: true }]);
    expect(l.opened()).toBe(1);
    s.send(JSON.stringify({ max_kbps: 500 }));
    expect(r.texts()[1]).toEqual({ max_kbps: 500 });
    const msg = message(40_000);
    const chunks = split(1, msg);
    for (const c of [...chunks].reverse()) r.ch.deliver(c);
    expect(l.got.length).toBe(1);
    expect(new Uint8Array(l.got[0].data as ArrayBuffer)).toEqual(msg);
    r.ch.deliver(JSON.stringify({ type: 'stats', sent: 1 }));
    expect(l.got[1].data).toBe(JSON.stringify({ type: 'stats', sent: 1 }));
  });

  it('acks a picture that will not be completed, so the server window moves on', async () => {
    const r = rig();
    const l = listen(r.m.attach());
    await tick();
    const a = split(1, message(100), 40);
    const b = split(2, message(30, 1), 40);
    r.ch.deliver(a[0]);
    for (const c of b) r.ch.deliver(c);
    r.ch.deliver(a[1]);
    expect(l.got.length).toBe(1);
    expect(r.texts()).toContainEqual({ ack: 1 });
  });

  it('stops the stream when the player closes; a new player starts it again on the same reassembler', async () => {
    const r = rig();
    const s = r.m.attach();
    const l = listen(s);
    await tick();
    r.ch.deliver(split(5, message(10))[0]);
    s.close();
    await tick();
    expect(l.closed.length).toBe(1);
    expect(r.texts().slice(-1)[0]).toEqual({ stop: true });
    // A late chunk with no player: acked, not delivered.
    r.ch.deliver(split(6, message(10))[0]);
    expect(r.texts().slice(-1)[0]).toEqual({ ack: 6 });
    const s2 = r.m.attach();
    const l2 = listen(s2);
    await tick();
    expect(r.texts().slice(-1)[0]).toEqual({ start: true });
    r.ch.deliver(split(5, message(10))[0]); // older than what this tunnel already had: stale
    r.ch.deliver(split(7, message(10))[0]);
    expect(l2.got.length).toBe(1);
  });

  it('closes the player on the device ending the stream, a refusal, or the channel closing', async () => {
    const r = rig();
    const l = listen(r.m.attach());
    await tick();
    r.ch.deliver(JSON.stringify({ type: 'stopped' }));
    expect(l.closed[0].reason).toMatch(/ended/);
    const l2 = listen(r.m.attach());
    await tick();
    r.ch.deliver(JSON.stringify({ type: 'error', code: 'login_required', error: 'log in' }));
    expect(l2.closed[0].reason).toBe('login required');
    const l3 = listen(r.m.attach());
    await tick();
    r.ch.close();
    expect(l3.closed.length).toBe(1);
    expect(r.ch.listeners('message')).toBe(0);
  });

  it('a newer attach replaces the older player; attaching to a closed channel closes at once', async () => {
    const r = rig();
    const l1 = listen(r.m.attach());
    await tick();
    const l2 = listen(r.m.attach());
    await tick();
    expect(l1.closed.length).toBe(1);
    expect(l2.opened()).toBe(1);
    r.ch.deliver(split(1, message(10))[0]);
    expect(l1.got.length).toBe(0);
    expect(l2.got.length).toBe(1);
    const dead = new FakeChannel();
    dead.readyState = 'closed';
    const l3 = listen(new MjpegChannel(dead).attach());
    await tick();
    expect(l3.opened()).toBe(0);
    expect(l3.closed.length).toBe(1);
  });
});
