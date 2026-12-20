// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Ahmet OZER

import { describe, expect, it } from 'vitest';
import { readFileSync } from 'node:fs';
import { buildWorker, shellOf } from './shell';

const enc = (s: string) => new TextEncoder().encode(s);
const f = (path: string, s: string) => ({ path, bytes: enc(s) });
const build = () => [f('index.html', '<html>'), f('assets/a-1.js', 'a'), f('manifest.webmanifest', '{}'), f('sw.js', 'old'), f('assets/a-1.js.map', 'm')];

describe('shellOf', () => {
  it('lists every file but the worker and source maps, sorted, with leading slashes', () => {
    expect(shellOf(build()).files).toEqual(['/assets/a-1.js', '/index.html', '/manifest.webmanifest']);
  });
  it('has a version that changes with any file content or name, and not with order or the worker', () => {
    const v = shellOf(build()).version;
    expect(v).toMatch(/^[0-9a-f]{12}$/);
    expect(shellOf([...build()].reverse()).version).toBe(v);
    expect(shellOf(build().map((x) => (x.path === 'sw.js' ? f('sw.js', 'new') : x))).version).toBe(v);
    expect(shellOf(build().map((x) => (x.path === 'assets/a-1.js' ? f(x.path, 'b') : x))).version).not.toBe(v);
    expect(shellOf([...build(), f('icon.png', 'x')]).version).not.toBe(v);
  });
  it('records the hash of index.html and requires it', () => {
    expect(shellOf(build()).index).toMatch(/^[0-9a-f]{64}$/);
    expect(() => shellOf([f('assets/a.js', 'a')])).toThrow(/index.html/);
  });
});

describe('buildWorker', () => {
  const policy = 'export const A = 1;\nexport function g() {}\n';
  const sw = "// c\nconst SHELL = { version: 'dev', index: '', files: [] };\nuse(SHELL);\n";
  const shell = shellOf(build());
  it('writes the shell in, strips export and keeps the worker body', () => {
    const out = buildWorker(policy, sw, shell);
    expect(out).toContain('const A = 1;');
    expect(out).not.toMatch(/^export /m);
    expect(out).toContain(`const SHELL = ${JSON.stringify(shell)};`);
    expect(out).not.toContain("version: 'dev'");
    expect(out).toContain('use(SHELL);');
  });
  it('fails when the SHELL line is missing or doubled', () => {
    expect(() => buildWorker(policy, 'nothing', shell)).toThrow(/SHELL/);
    expect(() => buildWorker(policy, sw + sw, shell)).toThrow(/SHELL/);
  });
  it('accepts the real worker sources', () => {
    const out = buildWorker(readFileSync('sw/policy.js', 'utf8'), readFileSync('sw/sw.js', 'utf8'), shell);
    expect(() => new Function(out)).not.toThrow();
    expect(out).not.toMatch(/\bpush\b|showNotification/);
  });
});
