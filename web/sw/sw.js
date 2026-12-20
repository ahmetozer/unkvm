// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Ahmet OZER

// unkvm service worker: keeps the app shell so the page opens when the device cannot be reached.
// It never answers /api (HTTP, WebSocket, WebRTC signalling): see isApi in policy.js, which the build puts above this.
// build/shell.ts writes the SHELL line below and joins policy.js and this file into dist/sw.js.

const SHELL = { version: 'dev', index: '', files: [] };

async function sha256hex(buf) {
  const d = new Uint8Array(await crypto.subtle.digest('SHA-256', buf));
  return Array.from(d, (b) => b.toString(16).padStart(2, '0')).join('');
}

/** Copies the build into its own cache. Any failure drops that cache and fails the install: the old worker stays. */
async function precache() {
  if (SHELL.version === 'dev') return;
  const name = cacheName(SHELL.version);
  const cache = await caches.open(name);
  try {
    for (const path of SHELL.files) {
      const src = path === SHELL_PAGE ? SHELL_PAGE_SOURCE : path;
      const res = await fetch(new Request(src, { cache: 'reload' }));
      if (!res.ok || res.redirected) throw new Error('shell file ' + src + ' not whole');
      // a server replaced while this install ran would mix two builds
      if (path === SHELL_PAGE && (await sha256hex(await res.clone().arrayBuffer())) !== SHELL.index) {
        throw new Error('page changed during install');
      }
      await cache.put(path, res);
    }
  } catch (e) {
    await caches.delete(name);
    throw e;
  }
}

async function cleanup() {
  for (const k of staleCaches(await caches.keys(), SHELL.version)) await caches.delete(k);
}

const fromCache = (path) => caches.open(cacheName(SHELL.version)).then((c) => c.match(path));

/** The network's answer, unless it fails or is slower than NAV_TIMEOUT_MS and the cached page exists. */
async function navigate(req) {
  const net = fetch(req);
  let timer;
  const late = new Promise((resolve) => { timer = setTimeout(resolve, NAV_TIMEOUT_MS, 'late'); });
  const first = await Promise.race([net.catch(() => 'failed'), late]);
  clearTimeout(timer);
  if (first !== 'failed' && first !== 'late') return first;
  const copy = await fromCache(SHELL_PAGE);
  if (copy) return copy;
  return net; // no copy: wait for the network, and its own error if it fails
}

self.addEventListener('install', (event) => { event.waitUntil(precache()); self.skipWaiting(); });
self.addEventListener('activate', (event) => { event.waitUntil(cleanup().then(() => self.clients.claim())); });

self.addEventListener('fetch', (event) => {
  const req = event.request;
  if (SHELL.version === 'dev') return;
  const url = new URL(req.url);
  const kind = route({
    method: req.method,
    mode: req.mode,
    pathname: url.pathname,
    sameOrigin: url.origin === self.location.origin,
    hasRange: req.headers.has('range'),
  }, SHELL.files);
  if (kind === 'navigate') event.respondWith(navigate(req));
  else if (kind === 'asset' || kind === 'shell') {
    event.respondWith(fromCache(url.pathname).then((hit) => hit || fetch(req)));
  }
});
