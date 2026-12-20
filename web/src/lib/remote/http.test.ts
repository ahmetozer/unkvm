// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Ahmet OZER

import { describe, expect, it } from 'vitest';
import { ApiClient, TunnelError, pathOf } from './http';
import { BODY, CHUNK, END, MAX_BODY, MAX_IN_FLIGHT, REQ, RES, RESET, decode, encode } from './frame';
import { FakeChannel } from './fakechannel';

interface Seen {
  id: number;
  head: { method: string; path: string; headers: [string, string][] };
  body: Uint8Array;
  frames: number;
}

const enc = (o: unknown) => new TextEncoder().encode(JSON.stringify(o));

/** Plays the device: collects each request, then `answer` decides (or leaves it pending when it returns null). */
function device(answer: (r: Seen, ch: FakeChannel) => void | null) {
  const ch = new FakeChannel();
  const open = new Map<number, Seen>();
  const done: Seen[] = [];
  const resets: number[] = [];
  ch.peer = (b) => {
    const f = decode(b)!;
    if (f.type === REQ) {
      const s: Seen = { id: f.id, head: JSON.parse(new TextDecoder().decode(f.payload)), body: new Uint8Array(0), frames: 1 };
      open.set(f.id, s);
      if (f.flags & END) finish(s);
    } else if (f.type === BODY) {
      const s = open.get(f.id)!;
      const n = new Uint8Array(s.body.length + f.payload.length);
      n.set(s.body);
      n.set(f.payload, s.body.length);
      s.body = n;
      s.frames++;
      if (f.flags & END) finish(s);
    } else if (f.type === RESET) resets.push(f.id);
  };
  const finish = (s: Seen) => {
    open.delete(s.id);
    done.push(s);
    queueMicrotask(() => answer(s, ch));
  };
  return { ch, done, resets };
}

function respond(ch: FakeChannel, id: number, status: number, body: Uint8Array | string = '', headers: [string, string][] = [['content-type', 'application/json']]) {
  ch.deliver(encode(RES, 0, id, enc({ status, headers })));
  const b = typeof body === 'string' ? new TextEncoder().encode(body) : body;
  if (b.length === 0) ch.deliver(encode(BODY, END, id));
  for (let at = 0; at < b.length; at += CHUNK) {
    const end = Math.min(at + CHUNK, b.length);
    ch.deliver(encode(BODY, end === b.length ? END : 0, id, b.subarray(at, end)));
  }
}

const tick = () => new Promise((r) => setTimeout(r, 0));

describe('fetch over the api channel', () => {
  it('a GET: head, no body, status, headers and JSON', async () => {
    const d = device((r, ch) => respond(ch, r.id, 200, '{"ok":true}', [['content-type', 'application/json'], ['x-a', 'b']]));
    const api = new ApiClient(d.ch);
    const r = await api.fetch('/api/session?x=1', { credentials: 'same-origin', cache: 'no-store' });
    expect(r.status).toBe(200);
    expect(r.ok).toBe(true);
    expect(r.headers.get('x-a')).toBe('b');
    expect(await r.json()).toEqual({ ok: true });
    expect(d.done[0].head).toEqual({ method: 'GET', path: '/api/session?x=1', headers: [] });
    expect(decode(d.ch.sent[0] as Uint8Array)!.flags & END).toBe(END);
  });

  it('a POST with a JSON body keeps its content type; 401 is an ordinary answer', async () => {
    const d = device((r, ch) => respond(ch, r.id, 401, '{"error":"login required"}'));
    const api = new ApiClient(d.ch);
    const r = await api.fetch('/api/login', { method: 'post', headers: { 'Content-Type': 'application/json' }, body: JSON.stringify({ password: 'x' }) });
    expect(r.status).toBe(401);
    expect(await r.json()).toEqual({ error: 'login required' });
    const s = d.done[0];
    expect(s.head.method).toBe('POST');
    expect(s.head.headers).toEqual([['content-type', 'application/json']]);
    expect(new TextDecoder().decode(s.body)).toBe('{"password":"x"}');
  });

  it('a text body gets the content type fetch would give it', async () => {
    const d = device((r, ch) => respond(ch, r.id, 200, '{}'));
    await new ApiClient(d.ch).fetch('/api/hid/paste', { method: 'POST', body: 'hello' });
    expect(d.done[0].head.headers).toEqual([['content-type', 'text/plain;charset=UTF-8']]);
  });

  it('a large body goes in 16 KiB frames; a large answer streams back whole', async () => {
    const big = new Uint8Array(200_000).map((_, i) => (i * 7) & 255);
    const d = device((r, ch) => respond(ch, r.id, 200, r.body, [['content-type', 'application/octet-stream']]));
    const r = await new ApiClient(d.ch).fetch('/api/echo', { method: 'PUT', body: big });
    expect(new Uint8Array(await r.arrayBuffer())).toEqual(big);
    expect(d.done[0].frames).toBe(1 + Math.ceil(big.length / CHUNK));
    for (const m of d.ch.sent.slice(1)) expect((m as Uint8Array).length).toBeLessThanOrEqual(6 + CHUNK);
  });

  it('a body over 1 MiB is refused here, before anything is sent', async () => {
    const d = device(() => null);
    const api = new ApiClient(d.ch);
    await expect(api.fetch('/api/hid/paste', { method: 'POST', body: new Uint8Array(MAX_BODY + 1) })).rejects.toMatchObject({ code: 'too_large' });
    expect(d.ch.sent.length).toBe(0);
    // exactly the limit is fine
    const ok = device((r, ch) => respond(ch, r.id, 200, '{}'));
    expect((await new ApiClient(ok.ch).fetch('/x', { method: 'POST', body: new Uint8Array(MAX_BODY) })).status).toBe(200);
  });

  it('a RESET from the device rejects like a network error, with its code', async () => {
    const d = device((r, ch) => ch.deliver(encode(RESET, 0, r.id, enc({ code: 'busy', error: 'too many requests in flight' }))));
    const e = await new ApiClient(d.ch).fetch('/api/x').catch((x) => x);
    expect(e).toBeInstanceOf(TypeError);
    expect(e).toBeInstanceOf(TunnelError);
    expect(e.code).toBe('busy');
    expect(e.message).toContain('too many');
  });

  it('204 has no body', async () => {
    const d = device((r, ch) => respond(ch, r.id, 204, ''));
    const r = await new ApiClient(d.ch).fetch('/api/webrtc/session/a/playing', { method: 'POST' });
    expect(r.status).toBe(204);
    expect(r.body).toBeNull();
  });

  it('the tunnel closing fails what is in flight, and everything after', async () => {
    const d = device(() => null);
    const api = new ApiClient(d.ch);
    const p = api.fetch('/api/a');
    await tick();
    d.ch.close();
    await expect(p).rejects.toMatchObject({ code: 'closed' });
    await expect(api.fetch('/api/b')).rejects.toBeInstanceOf(TypeError);
    expect(d.ch.listeners('message')).toBe(0);
  });

  it('a close in the middle of a body errors the stream', async () => {
    const d = device((r, ch) => {
      ch.deliver(encode(RES, 0, r.id, enc({ status: 200, headers: [] })));
      ch.deliver(encode(BODY, 0, r.id, new Uint8Array([1, 2])));
    });
    const r = await new ApiClient(d.ch).fetch('/api/a');
    const body = r.arrayBuffer();
    d.ch.close();
    await expect(body).rejects.toBeTruthy();
  });

  it('abort sends RESET and rejects with AbortError', async () => {
    const d = device(() => null);
    const ac = new AbortController();
    const p = new ApiClient(d.ch).fetch('/api/hid/paste', { method: 'POST', body: 'x', signal: ac.signal });
    await tick();
    ac.abort();
    await expect(p).rejects.toMatchObject({ name: 'AbortError' });
    expect(d.resets.length).toBe(1);
  });

  it('at most 8 in flight: the ninth waits for a slot; ids are unique', async () => {
    const pending: Seen[] = [];
    const d = device((r) => void pending.push(r));
    const api = new ApiClient(d.ch);
    const ps = Array.from({ length: MAX_IN_FLIGHT + 2 }, (_, i) => api.fetch(`/api/n${i}`));
    for (let i = 0; i < 5; i++) await tick();
    expect(pending.length).toBe(MAX_IN_FLIGHT);
    expect(new Set(pending.map((p) => p.id)).size).toBe(MAX_IN_FLIGHT);
    respond(d.ch, pending[0].id, 200, '1');
    for (let i = 0; i < 5; i++) await tick();
    expect(pending.length).toBe(MAX_IN_FLIGHT + 1);
    for (const s of pending.slice(1)) respond(d.ch, s.id, 200, '1');
    for (let i = 0; i < 5; i++) await tick();
    respond(d.ch, pending[pending.length - 1].id, 200, '1');
    const rs = await Promise.all(ps);
    expect(rs.every((r) => r.status === 200)).toBe(true);
  });

  it('frames for unknown ids and short messages are ignored', async () => {
    const d = device((r, ch) => {
      ch.deliver(new Uint8Array([1, 2, 3]));
      ch.deliver(encode(BODY, END, r.id + 100, new Uint8Array([1])));
      respond(ch, r.id, 200, 'ok');
    });
    expect(await (await new ApiClient(d.ch).fetch('/api/a')).text()).toBe('ok');
  });

  it('paths: absolute same-origin URLs become path and query', () => {
    expect(pathOf('https://unkvm.tunnel/api/a?b=1')).toBe('/api/a?b=1');
    expect(pathOf('/api/x')).toBe('/api/x');
  });
});
