// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Ahmet OZER

// Remembered login for remote dial-ins ("resume token", docs/remote.md): after a password login the page
// asks the device for a token and keeps it in IndexedDB next to the endpoint record; a new tunnel first
// tries to resume with it, and only when that fails is the password asked for. The token is never logged.
// Shapes: docs/remote.md, "Resuming a login".

import type { Kv } from './record';

export const RESUME = 'resume';

export interface StoredToken {
  token: string;
  /** The token's id (32 hex): what logout revokes. */
  id: string | null;
  /** Date.now() based; null when the device did not say. */
  expiresAt: number | null;
  savedAt: number;
}

/**
 * Why a resume did not log in (docs/remote.md, "Resuming a login"): the token is bad, old or revoked
 * (dropped), the device's clock cannot judge it (kept), too many failures from this address (kept, wait),
 * resume is off on the device (dropped), no password set, or anything else (kept).
 */
export type ResumeFailure = 'invalid' | 'expired' | 'revoked' | 'clock' | 'rate_limited' | 'disabled' | 'setup' | 'other';
export type ResumeResult = { ok: true } | { ok: false; why: ResumeFailure; retryAfter?: number };

type Req = (path: string, init?: RequestInit) => Promise<Response>;

const post = (request: Req, path: string, body?: unknown) =>
  request(path, {
    method: 'POST',
    credentials: 'same-origin',
    headers: body === undefined ? undefined : { 'Content-Type': 'application/json' },
    body: body === undefined ? undefined : JSON.stringify(body),
  });

/** `{token, id, expires}` (Unix seconds) to what is stored; null without a token. */
export function parseToken(j: Record<string, unknown> | null, now: number): StoredToken | null {
  const token = j?.token;
  if (typeof token !== 'string' || !token) return null;
  const id = typeof j?.id === 'string' && /^[0-9a-f]{32}$/.test(j.id) ? j.id : null;
  const expiresAt = typeof j?.expires === 'number' ? j.expires * 1000 : null;
  return { token, id, expiresAt, savedAt: now };
}

/** A refused resume (`{"error","code"}`) to the reason. */
export function parseFailure(status: number, j: Record<string, unknown> | null): ResumeFailure {
  if (status === 429) return 'rate_limited';
  const code = String(j?.code ?? j?.error ?? '');
  switch (code) {
    case 'invalid_token':
      return 'invalid';
    case 'expired':
      return 'expired';
    case 'revoked':
      return 'revoked';
    case 'clock_unsynchronized':
      return 'clock';
    case 'resume_disabled':
      return 'disabled';
    case 'setup_required':
      return 'setup';
  }
  return status === 401 ? 'invalid' : 'other';
}

/** Failures after which the stored token is useless. */
const DROP: ResumeFailure[] = ['invalid', 'expired', 'revoked', 'disabled'];

async function json(r: Response): Promise<Record<string, unknown> | null> {
  return (await r.json().catch(() => null)) as Record<string, unknown> | null;
}

/** After a password login: get a token and keep it. Never throws; false when the device offers none. */
export async function obtainToken(kv: Kv, request: Req, now = Date.now): Promise<boolean> {
  try {
    const r = await post(request, '/api/remote/resume-token');
    if (!r.ok) return false;
    const t = parseToken(await json(r), now());
    if (!t) return false;
    await kv.set(RESUME, t);
    return true;
  } catch {
    return false;
  }
}

export async function loadToken(kv: Kv): Promise<StoredToken | null> {
  try {
    const t = await kv.get<StoredToken>(RESUME);
    return t && typeof t.token === 'string' ? t : null;
  } catch {
    return null;
  }
}

/**
 * On a new tunnel, before showing the password form. A refreshed token in the answer replaces the old;
 * an invalid or expired one is dropped; one the device's clock cannot check is kept for later.
 */
export async function tryResume(kv: Kv, request: Req, now = Date.now): Promise<ResumeResult | null> {
  const t = await loadToken(kv);
  if (!t) return null;
  // expiry is the device's to judge (this browser's clock may be off)
  let r: Response;
  try {
    r = await post(request, '/api/remote/resume', { token: t.token });
  } catch {
    return { ok: false, why: 'other' };
  }
  const j = await json(r);
  if (r.ok && j?.ok === true) {
    // sliding renewal; a 200 without a token keeps the old one
    const fresh = parseToken(j, now());
    if (fresh) await kv.set(RESUME, fresh).catch(() => {});
    return { ok: true };
  }
  const why = parseFailure(r.status, j);
  if (DROP.includes(why)) await kv.del(RESUME).catch(() => {});
  const retry = Number(r.headers.get('Retry-After'));
  return why === 'rate_limited' && retry > 0 ? { ok: false, why, retryAfter: retry } : { ok: false, why };
}

/**
 * Logout: the device blocks this browser's token (by id, else by the token; never an empty body, which
 * would revoke every token), and this browser forgets it.
 */
export async function revokeToken(kv: Kv, request: Req): Promise<void> {
  const t = await loadToken(kv);
  await kv.del(RESUME).catch(() => {});
  if (!t) return;
  await post(request, '/api/remote/revoke-resume', t.id ? { id: t.id } : { token: t.token }).catch(() => {});
}

/** "Sign out everywhere": every token issued so far stops working (until the device restarts). */
export async function revokeAll(kv: Kv, request: Req): Promise<boolean> {
  try {
    const r = await post(request, '/api/remote/revoke-resume', { all: true });
    if (!r.ok) return false;
    await kv.del(RESUME).catch(() => {});
    return true;
  } catch {
    return false;
  }
}
