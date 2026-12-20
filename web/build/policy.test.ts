// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Ahmet OZER

import { describe, expect, it } from 'vitest';
// @ts-expect-error plain JS shared with the worker, no declarations
import { cacheName, isApi, route, staleCaches } from '../sw/policy.js';

const files = ['/index.html', '/assets/a-1.js', '/icon-192.png', '/manifest.webmanifest'];
const req = (o: object) => ({ method: 'GET', mode: 'no-cors', pathname: '/', sameOrigin: true, hasRange: false, ...o });

describe('isApi', () => {
  it('covers /api and everything below it only', () => {
    expect(isApi('/api')).toBe(true);
    expect(isApi('/api/webrtc/offer')).toBe(true);
    expect(isApi('/apix')).toBe(false);
    expect(isApi('/assets/api.js')).toBe(false);
  });
});

describe('route', () => {
  it('never handles /api, whatever the mode', () => {
    for (const mode of ['navigate', 'cors', 'no-cors', 'websocket']) {
      expect(route(req({ mode, pathname: '/api/session' }), ['/api/session'])).toBe('bypass');
    }
  });
  it('handles page loads network first', () => {
    expect(route(req({ mode: 'navigate', pathname: '/' }), files)).toBe('navigate');
    expect(route(req({ mode: 'navigate', pathname: '/login' }), files)).toBe('navigate');
  });
  it('answers hashed assets and listed files from the cache', () => {
    expect(route(req({ pathname: '/assets/zzz.js' }), files)).toBe('asset');
    expect(route(req({ pathname: '/icon-192.png' }), files)).toBe('shell');
    expect(route(req({ pathname: '/manifest.webmanifest' }), files)).toBe('shell');
  });
  it('leaves everything else alone', () => {
    expect(route(req({ method: 'POST', mode: 'navigate' }), files)).toBe('bypass');
    expect(route(req({ pathname: '/assets/a-1.js', hasRange: true }), files)).toBe('bypass');
    expect(route(req({ pathname: '/assets/a-1.js', sameOrigin: false }), files)).toBe('bypass');
    expect(route(req({ pathname: '/other' }), files)).toBe('bypass');
    expect(route(req({ pathname: '/sw.js' }), files)).toBe('bypass');
  });
});

describe('staleCaches', () => {
  it('drops shell caches of other builds and nothing else', () => {
    expect(staleCaches([cacheName('a'), cacheName('b'), 'other'], 'b')).toEqual([cacheName('a')]);
  });
});
