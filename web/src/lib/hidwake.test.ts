// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Ahmet OZER

import { describe, expect, it } from 'vitest';
import { get } from 'svelte/store';
import { postWake, WakeFlow, type WakeOutcome } from './hidwake';

const json = (status: number, body: unknown, headers: Record<string, string> = {}) =>
  new Response(JSON.stringify(body), { status, headers: { 'Content-Type': 'application/json', ...headers } });
const fetchOf = (r: () => Response | Promise<Response>) => (async () => r()) as unknown as typeof fetch;

describe('postWake', () => {
  it('posts to /api/hid/wake and reads the result codes', async () => {
    let seen: [string, RequestInit] | null = null;
    const f = (async (u: string, i: RequestInit) => ((seen = [u, i]), json(200, { ok: true, code: 'target_online', acknowledged: true }))) as unknown as typeof fetch;
    const r = await postWake(f);
    expect(seen![0]).toBe('/api/hid/wake');
    expect(seen![1].method).toBe('POST');
    expect(r).toMatchObject({ ok: true, code: 'target_online', acknowledged: true });
    expect(r.message).toContain('The target is reading the keyboard and mouse');
  });
  it('target offline is a result, not a failure of the send, and says so in words', async () => {
    const r = await postWake(fetchOf(() => json(200, { ok: true, code: 'target_offline', acknowledged: true })));
    expect(r).toMatchObject({ ok: true, code: 'target_offline', acknowledged: true });
    expect(r.message).toContain('still has USB suspended or is not reading it');
  });
  it('no reply, MCU error, HID offline, rate limit, network', async () => {
    expect((await postWake(fetchOf(() => json(502, { ok: false, code: 'no_ack' })))).message).toContain('did not answer');
    expect((await postWake(fetchOf(() => json(502, { ok: false, code: 'mcu_error' })))).ok).toBe(false);
    expect((await postWake(fetchOf(() => json(503, { ok: false, code: 'hid_offline' })))).message).toContain('nothing was sent');
    const l = await postWake(fetchOf(() => json(429, { ok: false, code: 'rate_limited', error: 'Wait 1 s before waking the target again', retry_after: 1 })));
    expect(l).toMatchObject({ ok: false, code: 'rate_limited', retryAfter: 1, message: 'Wait 1 s before waking the target again' });
    const n = await postWake((async () => { throw new TypeError('x'); }) as unknown as typeof fetch);
    expect(n).toMatchObject({ ok: false, code: 'network' });
    expect((await postWake(fetchOf(() => new Response('bad', { status: 500 })))).message).toBe('Wake failed (error 500).');
  });
});

describe('WakeFlow', () => {
  const ok = (code: string): WakeOutcome => ({ ok: true, code, acknowledged: true, message: `m-${code}` });
  it('runs once at a time, shows the result and offers Reset HID after an offline target', async () => {
    let t = 0;
    let calls = 0;
    let release!: (o: WakeOutcome) => void;
    const flow = new WakeFlow(() => (calls++, new Promise<WakeOutcome>((r) => (release = r))), 2000, () => t);
    const p = flow.wake();
    expect(get(flow.view).phase).toBe('running');
    await flow.wake(); // while running: ignored
    expect(calls).toBe(1);
    release(ok('target_offline'));
    await p;
    expect(get(flow.view)).toMatchObject({ phase: 'done', code: 'target_offline', offerReset: true });
    await flow.wake(); // within 2 s: ignored, the result stays
    expect(calls).toBe(1);
    t = 2500;
    const q = flow.wake();
    release(ok('target_online'));
    await q;
    expect(calls).toBe(2);
    expect(get(flow.view)).toMatchObject({ phase: 'done', message: 'm-target_online', offerReset: false });
  });
  it('a failure is shown as failed', async () => {
    const flow = new WakeFlow(async () => ({ ok: false, code: 'no_ack', acknowledged: false, message: 'x' }), 0);
    await flow.wake();
    expect(get(flow.view)).toMatchObject({ phase: 'failed', offerReset: true });
  });
});
