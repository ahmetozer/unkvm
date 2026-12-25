// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Ahmet OZER

import { describe, expect, it } from 'vitest';
import { buttonText, indicatorShown, nextMode, putKeepAwake, shownInfo, settingsProblem, statusNews, statusText, type KeepAwakeInfo } from './keepawake';
import { ControlClient } from './control';

const info = (over: Partial<KeepAwakeInfo> = {}, st: Partial<KeepAwakeInfo['status']> = {}): KeepAwakeInfo => ({
  mode: 'always', idle_secs: 10, radius: 3, period_ms: 2000, interval_ms: 80,
  ...over,
  status: { mode: over.mode ?? 'always', active: false, by: 'local', supported: true, streaming: false, ...st },
});

describe('keep-awake', () => {
  it('says what it does now', () => {
    expect(statusText(null)).toContain('not connected');
    expect(statusText(info({ mode: 'off' }))).toBe('Off.');
    expect(statusText(info())).toBe('Starts after 10 s without input.');
    expect(statusText(info({}, { active: true }))).toContain('Moving the pointer');
    expect(statusText(info({}, { active: true, by: 'helper' }))).toContain('by the USB helper');
    expect(statusText(info({ mode: 'on_stream' }))).toContain('Waiting for a viewer');
    expect(statusText(info({ mode: 'on_stream' }, { streaming: true }))).toContain('Starts after');
    const old = 'The USB helper runs unkvm 0.1.0, which does not support keep-awake; update unkvm on the helper';
    expect(statusText(info({}, { supported: false, by: 'helper', note: old }))).toBe(old);
    // The toolbar button's cycle and words.
    expect([nextMode('off'), nextMode('on_stream'), nextMode('always')]).toEqual(['on_stream', 'always', 'off']);
    expect(buttonText(info({ mode: 'off' }))).toBe('Keep awake is off: the target may sleep. Press for While streaming.');
    expect(buttonText(info({ mode: 'always' }, { active: true }))).toContain('Moving now; any input stops it. Press for Off.');
    expect(buttonText(info({ mode: 'on_stream' }, { supported: false, note: old }))).toContain(`${old} Press for Always.`);
    // Shown only when it says more than the mode buttons and the idle field do.
    expect(statusNews(null)).toBe(true);
    expect(statusNews(info({ mode: 'off' }))).toBe(false);
    expect(statusNews(info())).toBe(false);
    expect(statusNews(info({}, { active: true }))).toBe(true);
    expect(statusNews(info({ mode: 'on_stream' }))).toBe(true);
    expect(statusNews(info({ mode: 'on_stream' }, { streaming: true }))).toBe(false);
    expect(statusNews(info({}, { supported: false, by: 'helper', note: old }))).toBe(true);
  });
  it('shows the toolbar indicator only while it moves', () => {
    expect(indicatorShown(null)).toBe(false);
    expect(indicatorShown(info())).toBe(false);
    expect(indicatorShown(info({}, { active: true }))).toBe(true);
    expect(indicatorShown(info({ mode: 'off' }, { active: true }))).toBe(false);
  });
  it('checks the limits as the device does', () => {
    expect(settingsProblem(info())).toBeNull();
    expect(settingsProblem({ idle_secs: 0 })).toContain('Idle');
    expect(settingsProblem({ idle_secs: 1.5 })).toContain('Whole');
    expect(settingsProblem({ radius: 51 })).toContain('Radius');
    expect(settingsProblem({ interval_ms: 10 })).toContain('move every');
    expect(settingsProblem({ period_ms: 300, interval_ms: 100 })).toContain('4 moves');
  });
  it('puts a change and reports the device answer', async () => {
    let body = '';
    const ok = (async (_u: string, init: RequestInit) => {
      body = String(init.body);
      return new Response(JSON.stringify({ ...info(), saved: true }), { status: 200 });
    }) as unknown as typeof fetch;
    const r = await putKeepAwake({ mode: 'always' }, ok);
    expect(r).toMatchObject({ ok: true });
    expect(JSON.parse(body)).toEqual({ mode: 'always' });
    const bad = (async () => new Response(JSON.stringify({ error: 'radius must be 1 to 50 pixels' }), { status: 400 })) as unknown as typeof fetch;
    expect(await putKeepAwake({ radius: 99 }, bad)).toEqual({ ok: false, error: 'radius must be 1 to 50 pixels' });
    const gone = (async () => { throw new Error('x'); }) as unknown as typeof fetch;
    expect((await putKeepAwake({}, gone)).ok).toBe(false);
  });
  it('shows the device answer to a change at once, until a newer message arrives', () => {
    const always = info({}, { active: true });
    const off = info({ mode: 'off' });
    // The change's message never came (a socket that stopped delivering): the answer is shown.
    expect(shownInfo(always, { info: off, after: always })?.mode).toBe('off');
    // A newer message wins.
    const later = info({ mode: 'on_stream' });
    expect(shownInfo(later, { info: off, after: always })?.mode).toBe('on_stream');
    expect(shownInfo(always, null)).toBe(always);
  });
  it('the control client keeps the keep_awake message', () => {
    const c = new ControlClient();
    // eslint-disable-next-line @typescript-eslint/no-explicit-any
    (c as any).apply({ type: 'keep_awake', ...info({}, { active: true }) });
    let got: KeepAwakeInfo | null | undefined;
    c.state.subscribe((s) => (got = s.keepAwake))();
    expect(got?.status.active).toBe(true);
  });
});
