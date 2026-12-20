// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Ahmet OZER

import { afterEach, describe, expect, it, vi } from 'vitest';
import { get } from 'svelte/store';
import { postReset, ResetFlow, resetOffer, type ResetOutcome } from './hidreset';

const json = (status: number, body: unknown, headers: Record<string, string> = {}) =>
  new Response(JSON.stringify(body), { status, headers: { 'Content-Type': 'application/json', ...headers } });

describe('postReset', () => {
  it('posts the level to /api/hid/reset and says who did it and what', async () => {
    const f = vi.fn(async () =>
      json(200, { ok: true, by: 'helper', level: 'reset', message: 'released every key and button; the target read the release', took_ms: 1430, state: {} }),
    );
    const r = await postReset('reset', f as unknown as typeof fetch);
    const [url, init] = f.mock.calls[0] as unknown as [string, RequestInit];
    expect(url).toBe('/api/hid/reset');
    expect(init.method).toBe('POST');
    expect(JSON.parse(String(init.body))).toEqual({ level: 'reset' });
    expect(r).toEqual({ ok: true, by: 'helper', message: 'Done by the USB helper in 1.4 s: released every key and button; the target read the release.' });
    const local = await postReset('replug', (async () => json(200, { ok: true, by: 'local', took_ms: 900, message: 'pulsed the reset line' })) as unknown as typeof fetch);
    expect(local.message).toBe('Done by this device in 0.9 s: pulsed the reset line.');
  });
  it('shows the server error when no reset line is configured', async () => {
    const msg = 'No reset line is configured: set hid.reset_pin';
    const r = await postReset('reset', (async () => json(409, { ok: false, code: 'no_reset_line', by: 'local', error: msg })) as unknown as typeof fetch);
    expect(r).toMatchObject({ ok: false, code: 'no_reset_line', message: `${msg}.` });
  });
  it('a disconnected or old helper is named in the failure', async () => {
    const away = await postReset(
      'reset',
      (async () => json(503, { ok: false, code: 'helper_not_connected', by: 'helper', error: 'The USB helper is not connected: nothing was reset' })) as unknown as typeof fetch,
    );
    expect(away).toMatchObject({ ok: false, code: 'helper_not_connected', message: 'The USB helper is not connected: nothing was reset.' });
    const refused = await postReset(
      'replug',
      (async () => json(409, { ok: false, code: 'refused', by: 'helper', error: 'Re-plug USB is off: this USB gadget also serves the camera' })) as unknown as typeof fetch,
    );
    expect(refused.message).toBe('USB helper: Re-plug USB is off: this USB gadget also serves the camera.');
  });
  it('rate limit carries the wait', async () => {
    const r = await postReset(
      'reset',
      (async () => json(429, { ok: false, code: 'rate_limited', error: 'Wait 2 s', retry_after: 2 }, { 'Retry-After': '2' })) as unknown as typeof fetch,
    );
    expect(r).toMatchObject({ ok: false, code: 'rate_limited', retryAfter: 2 });
  });
  it('network failure and non-JSON answers do not throw', async () => {
    const r1 = await postReset('reset', (async () => {
      throw new TypeError('offline');
    }) as unknown as typeof fetch);
    expect(r1).toMatchObject({ ok: false, code: 'network' });
    const r2 = await postReset('reset', (async () => new Response('bad gateway', { status: 502 })) as unknown as typeof fetch);
    expect(r2).toMatchObject({ ok: false, message: 'Reset failed (error 502).' });
  });
});

describe('ResetFlow (button)', () => {
  afterEach(() => vi.useRealTimers());

  it('asks first; cancel goes back without posting', async () => {
    const post = vi.fn(async (): Promise<ResetOutcome> => ({ ok: true, message: 'ok' }));
    const fl = new ResetFlow(post);
    fl.ask();
    expect(get(fl.view).phase).toBe('confirm');
    fl.cancel();
    expect(get(fl.view).phase).toBe('idle');
    await fl.confirm(); // not confirming any more: nothing happens
    expect(post).not.toHaveBeenCalled();
  });

  it('confirm -> running -> done, then back to idle', async () => {
    vi.useFakeTimers();
    let finish!: (o: ResetOutcome) => void;
    const post = vi.fn(() => new Promise<ResetOutcome>((r) => (finish = r)));
    const fl = new ResetFlow(post, 5000);
    fl.ask();
    const p = fl.confirm();
    expect(get(fl.view)).toEqual({ phase: 'running', message: 'Resetting the HID…' });
    fl.ask(); // pressing again while running does nothing
    expect(get(fl.view).phase).toBe('running');
    finish({ ok: true, message: 'HID reset in 1.2 s; it answers again.' });
    await p;
    expect(get(fl.view)).toEqual({ phase: 'done', message: 'HID reset in 1.2 s; it answers again.' });
    vi.advanceTimersByTime(5000);
    expect(get(fl.view).phase).toBe('idle');
    expect(post).toHaveBeenCalledTimes(1);
  });

  it('runs the chosen level', async () => {
    const post = vi.fn(async (): Promise<ResetOutcome> => ({ ok: true, message: 'ok' }));
    const fl = new ResetFlow(post);
    fl.ask();
    const p = fl.confirm('replug');
    expect(get(fl.view)).toEqual({ phase: 'running', message: 'Re-plugging the USB…' });
    await p;
    expect(post).toHaveBeenCalledWith('replug');
    fl.destroy();
  });

  it('nothing to reset now: says why at once, without asking or posting', () => {
    const post = vi.fn(async (): Promise<ResetOutcome> => ({ ok: true, message: 'ok' }));
    const fl = new ResetFlow(post);
    fl.ask('USB helper not connected: Reset HID is done by the helper');
    expect(get(fl.view)).toEqual({ phase: 'failed', message: 'USB helper not connected: Reset HID is done by the helper' });
    expect(post).not.toHaveBeenCalled();
    fl.destroy();
  });

  it('shows the failure message', async () => {
    const fl = new ResetFlow(async () => ({ ok: false, code: 'no_reset_line', message: 'No reset line is configured' }));
    fl.ask();
    await fl.confirm();
    expect(get(fl.view)).toEqual({ phase: 'failed', message: 'No reset line is configured' });
    fl.destroy();
  });
});

describe('resetOffer', () => {
  const base = { can_reset: true, events_sent: 0, pings_sent: 0, ok_replies: 0, error_replies: 0, errors: { no_response: 0, bad_crc: 0, timeout: 0, crc_error: 0, unknown: 0, rebooted: 0, invalid: 0 }, last_ok_age_ms: null, last_error: null, last_error_age_ms: null, resets: 0 };
  it('reads the levels, who and the note from hid_stats', () => {
    expect(resetOffer(null)).toBeNull();
    expect(resetOffer({ ...base, reset_levels: ['reset', 'replug'], reset_by: 'helper' })).toEqual({ levels: ['reset', 'replug'], by: 'helper', note: null });
    expect(resetOffer({ ...base, can_reset: false, reset_levels: [], reset_note: 'No reset line is configured: set hid.reset_pin' })).toEqual({
      levels: [],
      by: 'local',
      note: 'No reset line is configured: set hid.reset_pin',
    });
    // An older server without the levels: can_reset alone.
    expect(resetOffer(base)?.levels).toEqual(['reset']);
  });
});
