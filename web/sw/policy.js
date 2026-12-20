// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Ahmet OZER

// Pure decisions of the service worker (sw.js). The build puts this file in front of sw.js with the `export`
// keywords removed, so keep it free of imports and of anything that needs a browser. Tested in build/policy.test.ts.

export const CACHE_PREFIX = 'unkvm-shell-';
export const NAV_TIMEOUT_MS = 2000;

/** The API, WebSocket upgrades and WebRTC signalling all live under /api: the worker never touches them. */
export function isApi(pathname) {
  return pathname === '/api' || pathname.startsWith('/api/');
}

/**
 * What the worker does with a request: 'bypass' (not its business: the browser handles it as if no worker existed),
 * 'navigate' (page load: network first, then the cached shell), 'asset' (hashed build file: cache first) or 'shell'
 * (another precached file, such as the manifest or an icon: cache first).
 * `shellFiles` is the precache list (paths with a leading slash).
 */
export function route(req, shellFiles) {
  if (req.method !== 'GET' || req.hasRange || !req.sameOrigin) return 'bypass';
  if (isApi(req.pathname)) return 'bypass';
  if (req.mode === 'navigate') return 'navigate';
  if (req.pathname.startsWith('/assets/')) return 'asset';
  if (shellFiles.includes(req.pathname)) return 'shell';
  return 'bypass';
}

export function cacheName(version) {
  return CACHE_PREFIX + version;
}

/** Names of the caches this worker's activation deletes: every shell cache of another build. */
export function staleCaches(keys, version) {
  const mine = cacheName(version);
  return keys.filter((k) => k.startsWith(CACHE_PREFIX) && k !== mine);
}

/**
 * Where the precached page lives. The page is stored under /index.html but fetched from /login: without a session
 * the server redirects /index.html to /login, and a redirected answer cannot stand in for a navigation.
 */
export const SHELL_PAGE = '/index.html';
export const SHELL_PAGE_SOURCE = '/login';
