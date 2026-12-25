// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Ahmet OZER

import { afterEach, describe, expect, it, vi } from 'vitest';
import { get } from 'svelte/store';
import { ModeFlow, parseDigitizerMode, putDigitizerMode, type ModeOutcome } from './digitizermode';

const json = (status: number, body: unknown) => new Response(JSON.stringify(body), { status, headers: { 'Content-Type': 'application/json' } });

describe('parseDigitizerMode', () => {
  it('takes the four modes only', () => {
    expect(parseDigitizerMode('pen+touch')).toBe('pen+touch');
    expect(parseDigitizerMode('off')).toBe('off');
    expect(parseDigitizerMode(null)).toBeNull();
    expect(parseDigitizerMode(undefined)).toBeNull();
    expect(parseDigitizerMode('both')).toBeNull();
  });
});

describe('putDigitizerMode', () => {
  it('puts the mode to /api/hid/digitizer and shows the device message', async () => {
    const f = vi.fn(async () => json(200, { ok: true, mode: 'pen', by: 'local', message: 'The digitizer is now pen', took_ms: 2100 }));
    const r = await putDigitizerMode('pen', f as unknown as typeof fetch);
    const [url, init] = f.mock.calls[0] as unknown as [string, RequestInit];
    expect(url).toBe('/api/hid/digitizer');
    expect(init.method).toBe('PUT');
    expect(JSON.parse(String(init.body))).toEqual({ mode: 'pen' });
    expect(r).toEqual({ ok: true, message: 'The digitizer is now pen.' });
    const plain = await putDigitizerMode('pen+touch', (async () => json(200, { ok: true, mode: 'pen+touch' })) as unknown as typeof fetch);
    expect(plain.message).toBe('Pen & touch: Pen + touch.');
  });
  it('shows the error, naming the helper', async () => {
    const busy = await putDigitizerMode('off', (async () => json(409, { ok: false, code: 'busy', error: 'A reset is running' })) as unknown as typeof fetch);
    expect(busy).toEqual({ ok: false, code: 'busy', message: 'A reset is running.' });
    const h = await putDigitizerMode('off', (async () => json(502, { ok: false, code: 'failed', by: 'helper', error: 'the gadget did not bind' })) as unknown as typeof fetch);
    expect(h.message).toBe('USB helper: the gadget did not bind.');
    const bare = await putDigitizerMode('off', (async () => new Response('x', { status: 504 })) as unknown as typeof fetch);
    expect(bare).toMatchObject({ ok: false, message: 'Not changed (error 504).' });
    const net = await putDigitizerMode('off', (async () => {
      throw new TypeError('down');
    }) as unknown as typeof fetch);
    expect(net).toEqual({ ok: false, code: 'network', message: 'Cannot reach the device.' });
  });
});

describe('ModeFlow', () => {
  afterEach(() => vi.useRealTimers());
  it('asks first, shows progress, then the result, which clears; a switch that worked refreshes', async () => {
    vi.useFakeTimers();
    let answer!: (o: ModeOutcome) => void;
    const put = vi.fn(() => new Promise<ModeOutcome>((r) => (answer = r)));
    const switched = vi.fn();
    const flow = new ModeFlow(put, switched, 5000);
    flow.pick('pen', 'pen');
    expect(get(flow.view).phase).toBe('idle');
    flow.pick('touch', 'pen');
    expect(get(flow.view)).toEqual({ phase: 'confirm', target: 'touch', message: '' });
    flow.cancel();
    expect(get(flow.view).phase).toBe('idle');
    flow.pick('touch', 'pen');
    const done = flow.confirm();
    expect(get(flow.view)).toEqual({ phase: 'running', target: 'touch', message: 'Switching…' });
    flow.pick('off', 'pen'); // ignored while it runs
    expect(get(flow.view).phase).toBe('running');
    answer({ ok: true, message: 'Done.' });
    await done;
    expect(put).toHaveBeenCalledWith('touch');
    expect(switched).toHaveBeenCalledTimes(1);
    expect(get(flow.view)).toEqual({ phase: 'done', target: null, message: 'Done.' });
    vi.advanceTimersByTime(5000);
    expect(get(flow.view).phase).toBe('idle');
  });
  it('a failure is shown and does not refresh', async () => {
    const switched = vi.fn();
    const flow = new ModeFlow(async () => ({ ok: false, message: 'Busy.' }), switched);
    flow.pick('off', 'pen');
    await flow.confirm();
    expect(get(flow.view)).toMatchObject({ phase: 'failed', message: 'Busy.' });
    expect(switched).not.toHaveBeenCalled();
    flow.destroy();
  });
});
