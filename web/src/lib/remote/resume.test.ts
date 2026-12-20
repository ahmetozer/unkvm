// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Ahmet OZER

import { describe, expect, it, vi } from 'vitest';
import { RESUME, loadToken, obtainToken, parseFailure, parseToken, revokeAll, revokeToken, tryResume, type StoredToken } from './resume';
import { forgetRecord, type Kv } from './record';

function memKv(): Kv & { m: Map<string, unknown> } {
  const m = new Map<string, unknown>();
  return {
    m,
    get: async <T,>(k: string) => structuredClone(m.get(k)) as T | undefined,
    set: async (k, v) => void m.set(k, structuredClone(v)),
    del: async (k) => void m.delete(k),
  };
}

const NOW = 1_800_000_000_000;
const json = (status: number, body: unknown) => new Response(JSON.stringify(body), { status, headers: { 'content-type': 'application/json' } });

/** A request() that answers by path and records what was asked. */
function server(answers: Record<string, () => Response | Promise<Response>>) {
  const calls: { path: string; body: unknown }[] = [];
  const request = vi.fn(async (path: string, init?: RequestInit) => {
    calls.push({ path, body: init?.body ? JSON.parse(String(init.body)) : undefined });
    const a = answers[path];
    if (!a) return new Response('', { status: 404 });
    return a();
  });
  return { request, calls };
}

const ID = '0123456789abcdef0123456789abcdef';
const tok = (token = 'ukr1.T1', id: string | null = ID): StoredToken => ({ token, id, expiresAt: null, savedAt: 0 });
const refusal = (status: number, code: string, headers: Record<string, string> = {}) => () =>
  new Response(JSON.stringify({ error: code, code }), { status, headers: { 'content-type': 'application/json', ...headers } });

describe('remembered login (resume token, docs/remote.md "Resuming a login")', () => {
  it('after a login: {token, id, expires} kept next to the record', async () => {
    const kv = memKv();
    const s = server({ '/api/remote/resume-token': () => json(200, { token: 'ukr1.T1', id: ID, expires: NOW / 1000 + 3600 }) });
    expect(await obtainToken(kv, s.request, () => NOW)).toBe(true);
    expect(s.calls[0]).toEqual({ path: '/api/remote/resume-token', body: undefined });
    expect(await loadToken(kv)).toEqual({ token: 'ukr1.T1', id: ID, expiresAt: NOW + 3_600_000, savedAt: NOW });
  });

  it('resume off (404), clock not synchronised (503), no route, no tunnel: nothing kept, nothing thrown', async () => {
    const kv = memKv();
    expect(await obtainToken(kv, server({ '/api/remote/resume-token': refusal(404, 'resume_disabled') }).request)).toBe(false);
    expect(await obtainToken(kv, server({ '/api/remote/resume-token': refusal(503, 'clock_unsynchronized') }).request)).toBe(false);
    expect(await obtainToken(kv, server({}).request)).toBe(false);
    expect(await obtainToken(kv, async () => Promise.reject(new TypeError('closed')))).toBe(false);
    expect(kv.m.has(RESUME)).toBe(false);
  });

  it('no token: no resume is tried (the password form)', async () => {
    const s = server({});
    expect(await tryResume(memKv(), s.request)).toBeNull();
    expect(s.calls).toEqual([]);
  });

  it('resume works: JSON body with the token, and the renewed token replaces the old', async () => {
    const kv = memKv();
    await kv.set(RESUME, tok());
    const s = server({ '/api/remote/resume': () => json(200, { ok: true, token: 'ukr1.T2', id: ID.replace('0', 'f'), expires: NOW / 1000 + 7200 }) });
    expect(await tryResume(kv, s.request, () => NOW)).toEqual({ ok: true });
    expect(s.calls[0]).toEqual({ path: '/api/remote/resume', body: { token: 'ukr1.T1' } });
    const init = s.request.mock.calls[0][1]!;
    expect(new Headers(init.headers).get('content-type')).toBe('application/json');
    expect(await loadToken(kv)).toMatchObject({ token: 'ukr1.T2', expiresAt: NOW + 7_200_000 });
  });

  it('a 200 without a token keeps the old one', async () => {
    const kv = memKv();
    await kv.set(RESUME, tok());
    expect(await tryResume(kv, server({ '/api/remote/resume': () => json(200, { ok: true }) }).request, () => NOW)).toEqual({ ok: true });
    expect((await loadToken(kv))!.token).toBe('ukr1.T1');
  });

  it('refusals: invalid, expired, revoked and resume_disabled drop the token; clock keeps it', async () => {
    for (const [status, code, why, kept] of [
      [401, 'invalid_token', 'invalid', false],
      [401, 'expired', 'expired', false],
      [401, 'revoked', 'revoked', false],
      [404, 'resume_disabled', 'disabled', false],
      [503, 'clock_unsynchronized', 'clock', true],
      [403, 'setup_required', 'setup', true],
    ] as const) {
      const kv = memKv();
      await kv.set(RESUME, tok());
      const r = await tryResume(kv, server({ '/api/remote/resume': refusal(status, code) }).request, () => NOW);
      expect(r).toEqual({ ok: false, why });
      expect(kv.m.has(RESUME)).toBe(kept);
    }
  });

  it('429 keeps the token and says how long to wait', async () => {
    const kv = memKv();
    await kv.set(RESUME, tok());
    const r = await tryResume(
      kv,
      server({ '/api/remote/resume': () => new Response(JSON.stringify({ error: 'too many attempts' }), { status: 429, headers: { 'Retry-After': '30' } }) }).request,
    );
    expect(r).toEqual({ ok: false, why: 'rate_limited', retryAfter: 30 });
    expect(kv.m.has(RESUME)).toBe(true);
  });

  it('a network failure or a server error keeps the token', async () => {
    const kv = memKv();
    await kv.set(RESUME, tok());
    expect(await tryResume(kv, async () => Promise.reject(new TypeError('closed')))).toEqual({ ok: false, why: 'other' });
    expect(await tryResume(kv, server({ '/api/remote/resume': () => json(500, {}) }).request)).toEqual({ ok: false, why: 'other' });
    expect(kv.m.has(RESUME)).toBe(true);
  });

  it('logout revokes this token by id (else by token, never an empty body) and forgets it here', async () => {
    const kv = memKv();
    await kv.set(RESUME, tok());
    const s = server({ '/api/remote/revoke-resume': () => json(200, { ok: true, revoked: 'id' }) });
    await revokeToken(kv, s.request);
    expect(s.calls).toEqual([{ path: '/api/remote/revoke-resume', body: { id: ID } }]);
    expect(kv.m.has(RESUME)).toBe(false);
    await kv.set(RESUME, tok('ukr1.X', null));
    await revokeToken(kv, s.request);
    expect(s.calls[1].body).toEqual({ token: 'ukr1.X' });
    // nothing stored: no call at all (an empty body would revoke every token)
    await revokeToken(kv, s.request);
    expect(s.calls.length).toBe(2);
    // the device unreachable: still forgotten here
    await kv.set(RESUME, tok());
    await revokeToken(kv, async () => Promise.reject(new TypeError('closed')));
    expect(kv.m.has(RESUME)).toBe(false);
  });

  it('sign out everywhere sends {"all": true}', async () => {
    const kv = memKv();
    await kv.set(RESUME, tok());
    const s = server({ '/api/remote/revoke-resume': () => json(200, { ok: true, revoked: 'all' }) });
    expect(await revokeAll(kv, s.request)).toBe(true);
    expect(s.calls).toEqual([{ path: '/api/remote/revoke-resume', body: { all: true } }]);
    expect(kv.m.has(RESUME)).toBe(false);
    expect(await revokeAll(kv, server({ '/api/remote/revoke-resume': refusal(404, 'resume_disabled') }).request)).toBe(false);
  });

  it('forgetting the saved address forgets the token too', async () => {
    const kv = memKv();
    await kv.set(RESUME, tok());
    await forgetRecord(kv);
    expect(kv.m.has(RESUME)).toBe(false);
  });

  it('shapes', () => {
    expect(parseToken({ token: 'a', id: ID, expires: 10 }, 0)).toEqual({ token: 'a', id: ID, expiresAt: 10_000, savedAt: 0 });
    expect(parseToken({ token: 'a', id: 'nothex' }, 0)!.id).toBeNull();
    expect(parseToken({ token: '' }, 0)).toBeNull();
    expect(parseFailure(401, null)).toBe('invalid');
    expect(parseFailure(401, { error: 'expired' })).toBe('expired');
    expect(parseFailure(429, null)).toBe('rate_limited');
    expect(parseFailure(500, null)).toBe('other');
  });
});
