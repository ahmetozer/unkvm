// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Ahmet OZER

import { describe, expect, it, vi } from 'vitest';
import { ControlChannel, MAX_CONTROL_MESSAGE } from './controlchannel';
import { FakeChannel } from './fakechannel';

const tick = () => new Promise((r) => setTimeout(r, 0));

describe('control channel as a socket', () => {
  it('opens at once, sends binary, passes text, closes with the channel', async () => {
    const ch = new FakeChannel();
    const cc = new ControlChannel(ch);
    const s = cc.attach();
    const opened = vi.fn();
    const msgs: unknown[] = [];
    const closed = vi.fn();
    s.onopen = opened;
    s.onmessage = (e) => msgs.push(e.data);
    s.onclose = closed;
    await tick();
    expect(opened).toHaveBeenCalledOnce();
    expect(s.readyState).toBe(1);
    const ping = new Uint8Array(9);
    ping[0] = 7;
    s.send(ping);
    expect(ch.sent[0]).toEqual(ping);
    ch.deliver('{"type":"pong","t":1}');
    ch.deliver(new Uint8Array([1])); // binary from the server is not part of the protocol
    expect(msgs).toEqual(['{"type":"pong","t":1}']);
    s.send(new Uint8Array(MAX_CONTROL_MESSAGE + 1));
    expect(ch.sent.length).toBe(1);
    ch.close();
    expect(closed).toHaveBeenCalledOnce();
    expect(s.readyState).toBe(3);
    s.send(ping);
    expect(ch.sent.length).toBe(1);
  });

  it('replays the initial state to a client that attaches later (the server sends it once per login)', async () => {
    const ch = new FakeChannel();
    const cc = new ControlChannel(ch);
    const a = cc.attach();
    await tick();
    for (const t of ['hid', 'video', 'clients']) ch.deliver(JSON.stringify({ type: t, n: 1 }));
    ch.deliver(JSON.stringify({ type: 'video', n: 2 }));
    ch.deliver('{"type":"pong","t":5}');
    const aClosed = vi.fn();
    a.onclose = aClosed;
    const b = cc.attach();
    expect(aClosed).toHaveBeenCalledOnce(); // the older client is told
    const got: string[] = [];
    b.onmessage = (e) => got.push(e.data as string);
    await tick();
    expect(got.map((m) => JSON.parse(m))).toEqual([
      { type: 'hid', n: 1 },
      { type: 'video', n: 2 },
      { type: 'clients', n: 1 },
    ]);
    a.send(new Uint8Array([7])); // detached: nothing
    expect(ch.sent.length).toBe(0);
  });

  it('login_required and forget() drop the kept state', async () => {
    const ch = new FakeChannel();
    const cc = new ControlChannel(ch);
    cc.attach();
    ch.deliver('{"type":"hid","x":1}');
    ch.deliver('{"type":"error","code":"login_required","error":"log in"}');
    const b = cc.attach();
    const got: unknown[] = [];
    b.onmessage = (e) => got.push(e.data);
    await tick();
    expect(got).toEqual([]);
    ch.deliver('{"type":"hid","x":2}');
    cc.forget();
    const c = cc.attach();
    const got2: unknown[] = [];
    c.onmessage = (e) => got2.push(e.data);
    await tick();
    expect(got2).toEqual([]);
  });

  it('close() by the client: the channel stays for the next one', async () => {
    const ch = new FakeChannel();
    const cc = new ControlChannel(ch);
    const a = cc.attach();
    const closed = vi.fn();
    a.onclose = closed;
    a.close();
    await tick();
    expect(closed).toHaveBeenCalledOnce();
    expect(ch.readyState).toBe('open');
    const b = cc.attach();
    const opened = vi.fn();
    b.onopen = opened;
    await tick();
    expect(opened).toHaveBeenCalledOnce();
  });

  it('attached to a closed channel: closes, never opens', async () => {
    const ch = new FakeChannel();
    const cc = new ControlChannel(ch);
    ch.close();
    const s = cc.attach();
    const opened = vi.fn();
    const closed = vi.fn();
    s.onopen = opened;
    s.onclose = closed;
    await tick();
    expect(opened).not.toHaveBeenCalled();
    expect(closed).toHaveBeenCalledOnce();
  });
});
