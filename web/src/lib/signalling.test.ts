// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Ahmet OZER

import { describe, expect, it } from 'vitest';
import { newClientId, offerBody, offerFailure } from './signalling';

describe('client id', () => {
  it('uses randomUUID when available', () => {
    expect(newClientId({ randomUUID: () => 'abc-123' } as unknown as Crypto)).toBe('abc-123');
  });
  it('falls back to getRandomValues when randomUUID is missing or throws', () => {
    const fill = (b: Uint8Array) => (b.fill(0xab), b);
    expect(newClientId({ getRandomValues: fill } as unknown as Crypto)).toBe('ab'.repeat(16));
    const throwing = { randomUUID: () => { throw new Error('insecure'); }, getRandomValues: fill } as unknown as Crypto;
    expect(newClientId(throwing)).toBe('ab'.repeat(16));
  });
  it('still produces a valid id with no crypto at all', () => {
    const id = newClientId({});
    expect(id).toMatch(/^[0-9a-f]{32}$/);
  });
  it('always fits the 1..64 character rule and differs between calls', () => {
    const a = newClientId();
    expect(a.length).toBeGreaterThanOrEqual(1);
    expect(a.length).toBeLessThanOrEqual(64);
    expect(newClientId()).not.toBe(a);
  });
});

describe('offer body', () => {
  it('carries type, sdp and client_id', () => {
    expect(JSON.parse(offerBody({ type: 'offer', sdp: 'v=0' }, 'tab-1'))).toEqual({ type: 'offer', sdp: 'v=0', client_id: 'tab-1' });
  });
});

describe('offer failure', () => {
  it('429 is fatal (no retry storm) and says what to do, with the server text', () => {
    const f = offerFailure(429, 'too many video sessions (limit 4)');
    expect(f.fatal).toBe(true);
    expect(f.message).toContain('too many video sessions (limit 4)');
    expect(f.message).toMatch(/Close another tab/);
  });
  it('other errors retry as before', () => {
    expect(offerFailure(503, 'no address')).toEqual({ fatal: false, message: 'no address' });
    expect(offerFailure(500)).toEqual({ fatal: false, message: 'Video request failed (500).' });
  });
});
