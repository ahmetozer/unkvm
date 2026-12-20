// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Ahmet OZER

import { describe, expect, it, vi } from 'vitest';
import { errorText, serverReporter } from './report';

describe('errorText', () => {
  it('names the error and its first stack frame', () => {
    const e = new TypeError('x is undefined');
    e.stack = 'TypeError: x is undefined\n    at attachInput (index.ts:12:3)\n    at onMount (Main.svelte:5:1)';
    expect(errorText(e)).toBe('TypeError: x is undefined (at attachInput (index.ts:12:3))');
  });
  it('Safari-style stacks (function@url) work too', () => {
    const e = new Error('boom');
    e.stack = 'attachInput@https://h/assets/index.js:1:200\nonMount@https://h/assets/index.js:1:900';
    expect(errorText(e)).toBe('Error: boom (attachInput@https://h/assets/index.js:1:200)');
  });
  it('non-errors', () => {
    expect(errorText('plain')).toBe('plain');
    expect(errorText(42)).toBe('42');
  });
});

describe('serverReporter', () => {
  it('posts JSON to /api/client-log and stops after the per-page cap', () => {
    const post = vi.fn(async () => new Response(null, { status: 204 }));
    const r = serverReporter(2, post as unknown as typeof fetch);
    r('input-attach', 'a');
    r('touch', 'b');
    r('touch', 'c');
    expect(post).toHaveBeenCalledTimes(2);
    const [url, init] = post.mock.calls[0] as unknown as [string, RequestInit];
    expect(url).toBe('/api/client-log');
    expect(init.method).toBe('POST');
    expect(JSON.parse(init.body as string)).toEqual({ kind: 'input-attach', message: 'a' });
  });
  it('never throws, even when fetch does', () => {
    const r1 = serverReporter(5, (() => {
      throw new Error('no fetch');
    }) as unknown as typeof fetch);
    expect(() => r1('touch', 'x')).not.toThrow();
    const r2 = serverReporter(5, (async () => {
      throw new Error('offline');
    }) as unknown as typeof fetch);
    expect(() => r2('touch', 'x')).not.toThrow();
  });
});
