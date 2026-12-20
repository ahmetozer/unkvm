// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Ahmet OZER

// Settings > Input > Pointer, rendered on the server side: the choices, what is current, and the
// one-kind-of-pointer device.
import { describe, expect, it } from 'vitest';
import { render } from 'svelte/server';
import { readable } from 'svelte/store';
import PointerSection from './PointerSection.svelte';
import type { PointerInfo } from '../lib/pointer';

// eslint-disable-next-line @typescript-eslint/no-explicit-any
const html = (props: any) => render(PointerSection as never, { props }).body;
const ctl = (pointer: PointerInfo | null) => ({ open: true, rttMs: null, video: null, hid: null, hidStats: null, clients: null, pointer });
const input = { pointerLock: readable(false), setPointerLock() {} };

describe('PointerSection', () => {
  it('shows absolute selected, both choices usable, and the right-of-two preset', () => {
    const h = html({ control: ctl({ mode: 'default', area: [50, 0, 50, 100], switchable: true, absolute: true }), input });
    expect(h).toMatch(/data-testid="pointer-absolute"[^>]*aria-checked="true"|aria-checked="true"[^>]*data-testid="pointer-absolute"/);
    expect(h).not.toMatch(/disabled[^>]*data-testid="pointer-relative"/);
    expect(h).toMatch(/<option value="right" selected/);
    expect(h).toContain('Custom…');
    // The lock only matters for the relative pointer.
    expect(h).not.toContain('pointer-lock');
  });
  it('relative: offers the pointer lock', () => {
    const h = html({ control: ctl({ mode: 'relative', area: [0, 0, 100, 100], switchable: true, absolute: false }), input });
    expect(h).toContain('Lock the pointer on click');
    expect(h).toMatch(/<option value="full" selected/);
  });
  it('a custom area is spelled out; a one-pointer device cannot switch', () => {
    const h = html({ control: ctl({ mode: 'default', area: [57.14, 0, 42.86, 75], switchable: false, absolute: true }), input });
    expect(h).toContain('X 57.14 %, Y 0 %, width 42.86 %, height 75 %');
    expect(h).toContain('one kind of pointer (absolute)');
    expect((h.match(/disabled/g) ?? []).length).toBeGreaterThanOrEqual(2);
  });
});
