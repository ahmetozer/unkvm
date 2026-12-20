// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Ahmet OZER

// Small HTTP helpers for the auth endpoints.

import { request } from './link';

export type SessionState = 'ok' | 'login' | 'setup';

/**
 * Who are we? 401: log in. 403 `setup_required`: no password yet. 'unreachable': no answer at all (device off, no
 * network), or a server error (5xx, e.g. a proxy in front of a stopped device): not a login problem.
 */
export async function probeSession(): Promise<SessionState | 'unreachable'> {
  try {
    const r = await request('/api/session', { credentials: 'same-origin', cache: 'no-store' });
    if (r.ok) return 'ok';
    if (r.status === 403) return 'setup';
    if (r.status >= 500) return 'unreachable';
    return 'login';
  } catch {
    return 'unreachable';
  }
}

export interface Result {
  ok: boolean;
  error?: string;
  /** Seconds to wait (429). */
  retryAfter?: number;
}

async function postPassword(url: string, password: string): Promise<Result> {
  let r: Response;
  try {
    r = await request(url, {
      method: 'POST',
      credentials: 'same-origin',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify({ password }),
    });
  } catch {
    return { ok: false, error: 'Cannot reach the device.' };
  }
  if (r.ok) return { ok: true };
  const j = (await r.json().catch(() => ({}))) as { error?: string };
  const retry = Number(r.headers.get('Retry-After'));
  return { ok: false, error: j.error ?? `Error ${r.status}`, retryAfter: retry > 0 ? retry : undefined };
}

export const login = (password: string) => postPassword('/api/login', password);
export const setup = (password: string) => postPassword('/api/setup', password);

export async function logout(): Promise<void> {
  await request('/api/logout', { method: 'POST', credentials: 'same-origin' }).catch(() => {});
}

/** Ask again after this many seconds when the server did not say (`refresh_s`). */
export const DEFAULT_REFRESH_S = 60;

/**
 * While a page is logged in, ask `GET /api/session` every `refresh_s` seconds (the server's sliding step), so the
 * session cookie keeps being resealed even when the page only talks over its control socket, which cannot set a
 * cookie. The answer is not acted on: a lost login is noticed by the sockets as before, and an unreachable device
 * is not a logout. Returns the stop function.
 */
export function keepLoginFresh(
  req: (url: string, init?: RequestInit) => Promise<Response> = request,
  timers: { set: (f: () => void, ms: number) => unknown; clear: (h: unknown) => void } = {
    set: (f, ms) => setTimeout(f, ms),
    clear: (h) => clearTimeout(h as ReturnType<typeof setTimeout>),
  },
): () => void {
  let stopped = false;
  let handle: unknown = null;
  const schedule = (s: number) => {
    if (!stopped) handle = timers.set(() => void tick(), Math.max(10, s) * 1000);
  };
  const tick = async () => {
    let next = DEFAULT_REFRESH_S;
    try {
      const r = await req('/api/session', { credentials: 'same-origin', cache: 'no-store' });
      if (r.ok) {
        const j = (await r.json().catch(() => ({}))) as { refresh_s?: unknown };
        if (typeof j.refresh_s === 'number' && j.refresh_s > 0) next = j.refresh_s;
      }
    } catch {
      // unreachable: try again later
    }
    schedule(next);
  };
  void tick();
  return () => {
    stopped = true;
    if (handle !== null) timers.clear(handle);
  };
}
