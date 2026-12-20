// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Ahmet OZER

import { beforeEach, describe, expect, it } from 'vitest';
import { render } from 'svelte/server';
import { closeOpenHelp, noteClosed, noteOpened } from './helptip';
import HelpTip from '../views/HelpTip.svelte';
import { createRawSnippet } from 'svelte';

describe('help tip registry', () => {
  beforeEach(() => void closeOpenHelp());

  it('opening one closes the other', () => {
    let a = true;
    let b = true;
    const closeA = () => (a = false);
    const closeB = () => (b = false);
    noteOpened(closeA);
    noteOpened(closeB);
    expect(a).toBe(false);
    expect(b).toBe(true);
  });

  it('Escape closes the open one and reports it; a second Escape is not used up', () => {
    let open = true;
    noteOpened(() => (open = false));
    expect(closeOpenHelp()).toBe(true);
    expect(open).toBe(false);
    expect(closeOpenHelp()).toBe(false);
  });

  it('a tip that closed itself no longer counts as open', () => {
    const c = () => {};
    noteOpened(c);
    noteClosed(c);
    expect(closeOpenHelp()).toBe(false);
  });
});

const text = createRawSnippet(() => ({ render: () => '<p>Why this is so</p>' }));
// eslint-disable-next-line @typescript-eslint/no-explicit-any
const html = (props: any) => render(HelpTip as never, { props }).body;

describe('HelpTip markup', () => {
  it('starts closed: a labelled button with aria-expanded=false that controls a hidden text', () => {
    const h = html({ label: 'Capture mode', children: text });
    expect(h).toMatch(/<button[^>]*aria-label="Help: Capture mode"/);
    expect(h).toContain('aria-expanded="false"');
    const id = /aria-controls="([^"]+)"/.exec(h)?.[1];
    expect(id).toBeTruthy();
    expect(h).toMatch(new RegExp(`id="${id}"[^>]*hidden`));
    expect(h).toContain('Why this is so');
  });
});
