// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Ahmet OZER

// Settings > Input > Keep awake and the toolbar indicator, rendered on the server side.
import { describe, expect, it } from 'vitest';
import { render } from 'svelte/server';
import KeepAwakeSection from './KeepAwakeSection.svelte';
import KeepAwakeBadge from './KeepAwakeBadge.svelte';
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

describe('KeepAwakeBadge', () => {
  it('appears only while the pointer circles', () => {
    expect(html(KeepAwakeBadge, { control: ctl(ka('always')), onOpen() {} })).not.toContain('keep-awake-badge');
    expect(html(KeepAwakeBadge, { control: ctl(null), onOpen() {} })).not.toContain('keep-awake-badge');
    const h = html(KeepAwakeBadge, { control: ctl(ka('always', { active: true, by: 'helper' })), onOpen() {} });
    expect(h).toContain('keep-awake-badge');
    expect(h).toContain('by the USB helper');
  });
});
