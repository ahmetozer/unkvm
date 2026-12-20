// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Ahmet OZER

import { beforeEach, describe, expect, it } from 'vitest';
import { LAST_DIAL, RECORD, STATUS, ageText, dialTime, forgetRecord, idbKv, loadRecord, saveRecord, type Kv, type StoredRecord } from './record';

// A small IndexedDB: open/upgrade, one object store with out-of-line keys, get/put/delete, values
// stored as structured clones (as the real one does, so a CryptoKey must survive cloning).
function fakeIndexedDB(): IDBFactory {
  const dbs = new Map<string, Map<string, Map<IDBValidKey, unknown>>>();
  const later = (fn: () => void) => setTimeout(fn, 0);
  const request = <T>(run: () => T) => {
    const r = { result: undefined as T | undefined, error: null as unknown, onsuccess: null as null | (() => void), onerror: null as null | (() => void) };
    later(() => {
      try {
        r.result = run();
        r.onsuccess?.();
      } catch (e) {
        r.error = e;
        r.onerror?.();
      }
    });
    return r;
  };
  const dbOf = (stores: Map<string, Map<IDBValidKey, unknown>>) => ({
    createObjectStore: (n: string) => stores.set(n, new Map()),
    transaction: (n: string) => ({
      objectStore: () => {
        const s = stores.get(n);
        if (!s) throw new Error('NotFoundError');
        return {
          get: (k: IDBValidKey) => request(() => (s.has(k) ? structuredClone(s.get(k)) : undefined)),
          put: (v: unknown, k: IDBValidKey) => request(() => void s.set(k, structuredClone(v))),
          delete: (k: IDBValidKey) => request(() => void s.delete(k)),
        };
      },
    }),
  });
  return {
    open(name: string) {
      const r = { result: null as unknown, error: null, onsuccess: null as null | (() => void), onerror: null, onupgradeneeded: null as null | (() => void) };
      later(() => {
        const fresh = !dbs.has(name);
        if (fresh) dbs.set(name, new Map());
        r.result = dbOf(dbs.get(name)!);
        if (fresh) r.onupgradeneeded?.();
        r.onsuccess?.();
      });
      return r;
    },
  } as unknown as IDBFactory;
}

const FP = Array.from({ length: 32 }, (_, i) => (i + 0xa0).toString(16).toUpperCase()).join(':');
const KEY = Buffer.from(new Uint8Array(32).fill(7)).toString('base64');
const T0 = 1_800_000_000_000;

function record(over: Record<string, unknown> = {}) {
  return {
    version: 1,
    enabled: true,
    reason: null,
    dtls_fingerprint: FP,
    gate_key: KEY,
    udp_port: 8090,
    tcp_port: null,
    public_addresses: [{ addr: '203.0.113.7:61234', protocol: 'udp', source: 'stun' }],
    local_addresses: ['192.168.1.20:8090'],
    candidates: [
      { protocol: 'udp', ip: '203.0.113.7', port: 61234, kind: 'public' },
      { protocol: 'udp', ip: '192.168.1.20', port: 8090, kind: 'local' },
      { protocol: 'udp', ip: 'evil.example\r\na=x', port: 1, kind: 'local' },
      { protocol: 'sctp', ip: '1.2.3.4', port: 1 },
    ],
    server_time: T0 / 1000 + 42,
    clock_synchronized: true,
    via_tunnel: false,
    ...over,
  };
}

describe('endpoint record store (IndexedDB)', () => {
  let kv: Kv;
  beforeEach(() => {
    kv = idbKv(fakeIndexedDB());
  });

  it('saves the record with a non-extractable gate key that still signs', async () => {
    const o = await saveRecord(kv, record(), T0);
    expect(o.kind).toBe('saved');
    const r = (await loadRecord(kv))!;
    expect(r.fingerprint).toBe(FP);
    expect(r.gateKey.extractable).toBe(false);
    expect(r.gateKey.usages).toEqual(['sign']);
    await expect(crypto.subtle.exportKey('raw', r.gateKey)).rejects.toBeTruthy();
    const sig = await crypto.subtle.sign('HMAC', r.gateKey, new Uint8Array([1]));
    expect(sig.byteLength).toBe(32);
    // only IP literals and the two protocols reach the SDP
    expect(r.candidates.map((c) => `${c.protocol} ${c.ip}:${c.port}`)).toEqual(['udp 203.0.113.7:61234', 'udp 192.168.1.20:8090']);
    expect(r.publicAddresses[0].addr).toBe('203.0.113.7:61234');
    expect(r.savedAt).toBe(T0);
    expect(await kv.get(STATUS)).toEqual({ enabled: true, reason: null, checkedAt: T0 });
  });

  it('clock offset: kept when the device clock is synchronised (or unknown), zero when it is not', async () => {
    await saveRecord(kv, record(), T0);
    let r = (await loadRecord(kv))!;
    expect(r.clockOffset).toBe(42);
    expect(dialTime(r, T0)).toBe(T0 / 1000 + 42);
    await saveRecord(kv, record({ clock_synchronized: null }), T0);
    expect((await loadRecord(kv))!.clockOffset).toBe(42);
    await saveRecord(kv, record({ clock_synchronized: false, server_time: 1_000 }), T0);
    r = (await loadRecord(kv))!;
    expect(r.clockOffset).toBe(0);
    expect(r.clockSynchronized).toBe(false);
    expect(dialTime(r, T0)).toBe(T0 / 1000);
  });

  it('remote access off on the device: the stored record goes, the reason stays', async () => {
    await saveRecord(kv, record(), T0);
    const o = await saveRecord(kv, { version: 1, enabled: false, reason: 'remote.enabled is false' }, T0 + 1);
    expect(o).toEqual({ kind: 'disabled', reason: 'remote.enabled is false' });
    expect(await loadRecord(kv)).toBeNull();
    expect(await kv.get(STATUS)).toEqual({ enabled: false, reason: 'remote.enabled is false', checkedAt: T0 + 1 });
  });

  it('a new fingerprint (new TLS key) replaces the record and says so', async () => {
    await saveRecord(kv, record(), T0);
    const same = await saveRecord(kv, record(), T0 + 5);
    expect(same.kind === 'saved' && same.fingerprintChanged).toBe(false);
    const fp2 = FP.replace(/^A0/, 'B0');
    const o = await saveRecord(kv, record({ dtls_fingerprint: fp2 }), T0 + 10);
    expect(o.kind === 'saved' && o.fingerprintChanged).toBe(true);
    expect((await loadRecord(kv))!.fingerprint).toBe(fp2);
  });

  it('refuses a record it cannot use, and keeps the old one', async () => {
    await saveRecord(kv, record(), T0);
    expect((await saveRecord(kv, record({ gate_key: 'AAAA' }), T0)).kind).toBe('invalid');
    expect((await saveRecord(kv, record({ dtls_fingerprint: 'nope' }), T0)).kind).toBe('invalid');
    expect((await saveRecord(kv, { ...record(), version: 2 }, T0)).kind).toBe('invalid');
    expect((await loadRecord(kv))!.savedAt).toBe(T0);
  });

  it('forget removes the record, the status and the last dial', async () => {
    await saveRecord(kv, record(), T0);
    await kv.set(LAST_DIAL, { at: 1, ok: true, detail: 'connected' });
    await forgetRecord(kv);
    expect(await loadRecord(kv)).toBeNull();
    expect(await kv.get(STATUS)).toBeUndefined();
    expect(await kv.get(LAST_DIAL)).toBeUndefined();
  });

  it('a damaged entry reads as no record', async () => {
    await kv.set(RECORD, { version: 1 } as unknown as StoredRecord);
    expect(await loadRecord(kv)).toBeNull();
  });

  it('no IndexedDB at all: reads give nothing, nothing throws past loadRecord', async () => {
    const none = idbKv(undefined);
    expect(await loadRecord(none)).toBeNull();
    await expect(none.set('a', 1)).rejects.toBeTruthy();
  });

  it('ages in words', () => {
    expect(ageText(30_000)).toBe('30 s');
    expect(ageText(10 * 60_000)).toBe('10 min');
    expect(ageText(5 * 3600_000)).toBe('5 h');
    expect(ageText(3 * 86400_000)).toBe('3 days');
  });
});
