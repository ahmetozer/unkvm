// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Ahmet OZER

// Settings > Input > Keep awake and the toolbar indicator, rendered on the server side.
import { describe, expect, it } from 'vitest';
import { render } from 'svelte/server';
import KeepAwakeSection from './KeepAwakeSection.svelte';
import KeepAwakeButton from './KeepAwakeButton.svelte';
import type { KeepAwakeInfo } from '../lib/keepawake';

// eslint-disable-next-line @typescript-eslint/no-explicit-any
const html = (c: any, props: any) => render(c as never, { props }).body;
const ka = (mode: KeepAwakeInfo['mode'], st: Partial<KeepAwakeInfo['status']> = {}): KeepAwakeInfo => ({
  mode, idle_secs: 25, radius: 3, period_ms: 2000, interval_ms: 80,
  status: { mode, active: false, by: 'local', supported: true, streaming: false, ...st },
});
const ctl = (keepAwake: KeepAwakeInfo | null) => ({ open: true, rttMs: null, video: null, hid: null, hidStats: null, clients: null, keepAwake });

describe('KeepAwakeSection', () => {
  it('shows the three modes with the current one selected, the idle time and its help', () => {
    const h = html(KeepAwakeSection, { control: ctl(ka('on_stream', { streaming: true })) });
    for (const m of ['off', 'on_stream', 'always']) expect(h).toContain(`data-testid="keep-awake-${m}"`);
    expect(h).toMatch(/aria-checked="true"[^>]*data-testid="keep-awake-on_stream"|data-testid="keep-awake-on_stream"[^>]*aria-checked="true"/);
    expect(h).toContain('While streaming');
    expect(h).toMatch(/value="25"/);
    expect(h).toContain('Help: Keep awake');
    // The idle time is in its own field: no sentence repeats it.
    expect(h).not.toContain('Starts after 25 s without input.');
    expect(h).not.toContain('keep-awake-status');
    expect(h).toContain('Advanced');
  });
  it('says when it moves, and why an old helper cannot', () => {
    const moving = html(KeepAwakeSection, { control: ctl(ka('always', { active: true })) });
    expect(moving).toContain('Moving the pointer');
    // Taps on the picture do not reach the target while the panel is open: said where it is watched.
    expect(moving).toContain('keep-awake-paused-hint');
    expect(html(KeepAwakeSection, { control: ctl(ka('always')) })).not.toContain('keep-awake-paused-hint');
    const note = 'The USB helper runs unkvm 0.1.0, which does not support keep-awake; update unkvm on the helper';
    expect(html(KeepAwakeSection, { control: ctl(ka('always', { supported: false, by: 'helper', note })) })).toContain('update unkvm on the helper');
  });
  it('not connected: disabled', () => {
    const h = html(KeepAwakeSection, { control: ctl(null) });
    expect(h).toContain('not connected');
    expect((h.match(/disabled/g) ?? []).length).toBeGreaterThanOrEqual(4);
  });
});

describe('KeepAwakeButton', () => {
  it('shows the mode by class, says it in words with the next press, and nothing while unknown', () => {
    expect(html(KeepAwakeButton, { control: ctl(null) })).not.toContain('keep-awake-button');
    const off = html(KeepAwakeButton, { control: ctl(ka('off')) });
    expect(off).toContain('data-mode="off"');
    expect(off).toContain('Keep awake is off: the target may sleep. Press for While streaming.');
    const on = html(KeepAwakeButton, { control: ctl(ka('on_stream', { streaming: true })) });
    expect(on).toContain('data-mode="on_stream"');
    expect(on).toContain('Press for Always.');
    expect(on).not.toContain('moving');
    const h = html(KeepAwakeButton, { control: ctl(ka('always', { active: true, by: 'helper' })) });
    expect(h).toContain('data-mode="always"');
    expect(h).toContain('moving');
    expect(h).toContain('Moving now by the USB helper');
    expect(h).toContain('Press for Off.');
    // The label and the tooltip are the same sentence.
    expect((h.match(/Press for Off\./g) ?? []).length).toBe(2);
  });
});
