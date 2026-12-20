// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Ahmet OZER

import { describe, expect, it } from 'vitest';
import { DEFAULT_REFRESH_S, keepLoginFresh } from './api';

function rig(answers: Array<Response | Error>) {
  const calls: string[] = [];
  const timers: Array<{ f: () => void; ms: number; cleared: boolean }> = [];
  const req = async (url: string) => {
    calls.push(url);
    const a = answers.shift() ?? new Error('no answer');
    if (a instanceof Error) throw a;
    return a;
  };
  const t = {
    set: (f: () => void, ms: number) => {
      const h = { f, ms, cleared: false };
      timers.push(h);
      return h;
    },
    clear: (h: unknown) => {
      (h as { cleared: boolean }).cleared = true;
    },
  };
  return { calls, timers, req, t };
}

const flush = () => new Promise((r) => setTimeout(r, 0));
const ok = (body: unknown) => new Response(JSON.stringify(body), { status: 200 });

describe('keepLoginFresh', () => {
  it('asks at once, then every refresh_s the server gives', async () => {
    const r = rig([ok({ authenticated: true, refresh_s: 300 }), ok({ authenticated: true, refresh_s: 30 })]);
    const stop = keepLoginFresh(r.req, r.t);
    await flush();
    expect(r.calls).toEqual(['/api/session']);
    expect(r.timers.at(-1)!.ms).toBe(300_000);
    r.timers.at(-1)!.f();
    await flush();
    expect(r.calls.length).toBe(2);
    expect(r.timers.at(-1)!.ms).toBe(30_000);
    stop();
    expect(r.timers.at(-1)!.cleared).toBe(true);
  });

  it('an unreachable device or a 401 keeps it going at the default pace, and never acts on it', async () => {
    const r = rig([new Error('offline'), new Response('{}', { status: 401 })]);
    const stop = keepLoginFresh(r.req, r.t);
    await flush();
    expect(r.timers.at(-1)!.ms).toBe(DEFAULT_REFRESH_S * 1000);
    r.timers.at(-1)!.f();
    await flush();
    expect(r.timers.length).toBe(2);
    expect(r.timers.at(-1)!.ms).toBe(DEFAULT_REFRESH_S * 1000);
    stop();
  });

  it('stops scheduling once stopped, even with a request in flight', async () => {
    const r = rig([ok({ refresh_s: 5 })]);
    const stop = keepLoginFresh(r.req, r.t);
    stop();
    await flush();
    expect(r.timers.length).toBe(0);
  });

  it('never asks more often than every 10 s', async () => {
    const r = rig([ok({ refresh_s: 1 })]);
    const stop = keepLoginFresh(r.req, r.t);
    await flush();
    expect(r.timers.at(-1)!.ms).toBe(10_000);
    stop();
  });
});
