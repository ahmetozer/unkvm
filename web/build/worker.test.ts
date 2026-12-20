// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Ahmet OZER

import { describe, expect, it, vi } from 'vitest';
import { readFileSync } from 'node:fs';
import vm from 'node:vm';
import { buildWorker, shellOf } from './shell';

// Runs the real worker text in a sandbox with a fake Cache Storage and network.
const enc = (s: string) => new TextEncoder().encode(s);
const files = [
  { path: 'index.html', bytes: enc('<html>shell') },
  { path: 'assets/a-1.js', bytes: enc('js') },
];
const shell = shellOf(files);

async function sha(s: string) {
  const d = new Uint8Array(await crypto.subtle.digest('SHA-256', enc(s)));
  return Array.from(d, (b) => b.toString(16).padStart(2, '0')).join('');
}

function setup(net: (url: string) => Promise<Response>) {
  const stores = new Map<string, Map<string, Response>>();
  const caches = {
    open: async (n: string) => {
      if (!stores.has(n)) stores.set(n, new Map());
      const m = stores.get(n)!;
      return { put: async (k: string, r: Response) => void m.set(k, r), match: async (k: string) => m.get(k)?.clone() };
    },
    keys: async () => [...stores.keys()],
    delete: async (n: string) => stores.delete(n),
  };
  const listeners: Record<string, (e: any) => void> = {};
  const fetched: string[] = [];
  const self = {
    location: { origin: 'https://kvm' },
    addEventListener: (t: string, f: (e: any) => void) => (listeners[t] = f),
    skipWaiting: () => {},
    clients: { claim: async () => {} },
  };
  const ctx = vm.createContext({
    self, caches, URL, Response,
    Request: class extends Request { constructor(u: string, i?: RequestInit) { super(new URL(u, 'https://kvm'), i); } }, crypto, setTimeout, clearTimeout, Promise,
    fetch: (r: Request | string) => { const u = new URL(typeof r === 'string' ? r : r.url, 'https://kvm'); fetched.push(u.pathname); return net(u.pathname); },
  });
  vm.runInContext(buildWorker(readFileSync('sw/policy.js', 'utf8'), readFileSync('sw/sw.js', 'utf8'), shell), ctx);
  const run = async (type: string, e: any = {}) => {
    let p: Promise<any> | undefined;
    listeners[type]({ ...e, waitUntil: (x: Promise<any>) => (p = x), respondWith: (x: Promise<any>) => (p = x) });
    return p;
  };
  const get = (path: string, mode = 'no-cors') =>
    ({ request: { url: 'https://kvm' + path, method: 'GET', mode, headers: new Headers() } });
  return { stores, run, get, fetched };
}

const ok = async (p: string) =>
  new Response(p === '/login' ? '<html>shell' : 'body of ' + p);

describe('worker', () => {
  it('precaches the list, fetching the page from /login, and removes older shells on activate', async () => {
    const w = setup(ok);
    await w.run('install');
    expect(w.fetched).toEqual(['/assets/a-1.js', '/login']);
    const keys = [...w.stores.keys()];
    expect(keys).toEqual(['unkvm-shell-' + shell.version]);
    expect([...w.stores.get(keys[0]!)!.keys()]).toEqual(['/assets/a-1.js', '/index.html']);
    w.stores.set('unkvm-shell-old', new Map());
    await w.run('activate');
    expect([...w.stores.keys()]).toEqual(keys);
  });

  it('fails the install and keeps no cache when a file is missing or changed', async () => {
    const w = setup(async (p) => (p === '/assets/a-1.js' ? new Response('', { status: 500 }) : ok(p)));
    await expect(w.run('install')).rejects.toThrow();
    expect(w.stores.size).toBe(0);
    const w2 = setup(async (p) => (p === '/login' ? new Response('<html>other') : ok(p)));
    await expect(w2.run('install')).rejects.toThrow(/changed/);
    expect(await sha('<html>shell')).toBe(shell.index);
  });

  it('serves the cached page when the network fails, and assets from the cache', async () => {
    let up = true;
    const w = setup(async (p) => { if (!up) throw new TypeError('down'); return ok(p); });
    await w.run('install');
    up = false;
    expect(await (await w.run('fetch', w.get('/', 'navigate'))).text()).toBe('<html>shell');
    expect(await (await w.run('fetch', w.get('/assets/a-1.js'))).text()).toBe('body of /assets/a-1.js');
  });

  it('serves the cached page when the network is slower than 2 s', async () => {
    vi.useFakeTimers();
    try {
      const w = setup(ok);
      await w.run('install');
      const slow = setup(() => new Promise<Response>(() => {}));
      slow.stores.set('unkvm-shell-' + shell.version, w.stores.get('unkvm-shell-' + shell.version)!);
      let out: any;
      const p = slow.run('fetch', slow.get('/', 'navigate')).then((r) => (out = r));
      await vi.advanceTimersByTimeAsync(1900);
      expect(out).toBeUndefined();
      await vi.advanceTimersByTimeAsync(200);
      await p;
      expect(await out.text()).toBe('<html>shell');
    } finally { vi.useRealTimers(); }
  });

  it('prefers the network for a page load while it answers', async () => {
    const w = setup(async () => new Response('fresh'));
    await w.run('install').catch(() => {});
    expect(await (await w.run('fetch', w.get('/', 'navigate'))).text()).toBe('fresh');
  });

  it('does not respond to /api requests of any kind', async () => {
    const w = setup(ok);
    await w.run('install');
    for (const mode of ['navigate', 'cors', 'no-cors']) {
      expect(await w.run('fetch', w.get('/api/session', mode))).toBeUndefined();
    }
    expect(w.fetched.filter((p) => p.startsWith('/api'))).toEqual([]);
    for (const m of w.stores.values()) expect([...m.keys()].some((k) => k.startsWith('/api'))).toBe(false);
  });
});
