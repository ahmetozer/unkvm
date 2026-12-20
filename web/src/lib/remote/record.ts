// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Ahmet OZER

// The endpoint record (docs/remote.md, "Endpoint record"): what a logged-in page keeps so that it can dial
// the device later from outside. Fetched on the LAN/VPN (and through the tunnel), kept in IndexedDB of this
// origin. The gate key is imported as a non-extractable HMAC key: the page can sign dials with it but
// nothing can read it back. An iOS home-screen app has its own storage, separate from Safari's.

import { b64decode, fingerprintText, importGateKey, parseFingerprint, type Candidate } from './wire';

export interface StoredRecord {
  version: 1;
  /** Date.now() when it was saved. */
  savedAt: number;
  /** "AB:CD:..." of the device's DTLS certificate (the pin). */
  fingerprint: string;
  /** HMAC-SHA256 key, non-extractable. */
  gateKey: CryptoKey;
  candidates: Candidate[];
  publicAddresses: { addr: string; protocol: string; source: string }[];
  udpPort: number | null;
  tcpPort: number | null;
  /** Seconds to add to Date.now()/1000 for the device's clock (0 when its clock is not synchronised). */
  clockOffset: number;
  clockSynchronized: boolean | null;
}

/** What the server last said about remote access, also when it is off. */
export interface ServerStatus {
  enabled: boolean;
  reason: string | null;
  checkedAt: number;
}

export interface DialResult {
  at: number;
  ok: boolean;
  detail: string;
}

/** A small key-value store; IndexedDB in the page, a Map-backed fake in tests. */
export interface Kv {
  get<T>(key: string): Promise<T | undefined>;
  set(key: string, value: unknown): Promise<void>;
  del(key: string): Promise<void>;
}

const DB = 'unkvm-remote';
const STORE = 'kv';

function req<T>(r: IDBRequest<T>): Promise<T> {
  return new Promise((resolve, reject) => {
    r.onsuccess = () => resolve(r.result);
    r.onerror = () => reject(r.error);
  });
}

/** IndexedDB of this origin: one database, one object store, out-of-line keys. */
export function idbKv(factory: IDBFactory | undefined = typeof indexedDB === 'undefined' ? undefined : indexedDB): Kv {
  let db: Promise<IDBDatabase> | null = null;
  const open = (): Promise<IDBDatabase> => {
    if (!factory) return Promise.reject(new Error('no IndexedDB'));
    db ??= new Promise((resolve, reject) => {
      const r = factory.open(DB, 1);
      r.onupgradeneeded = () => r.result.createObjectStore(STORE);
      r.onsuccess = () => resolve(r.result);
      r.onerror = () => {
        db = null;
        reject(r.error);
      };
    });
    return db;
  };
  const tx = async <T>(mode: IDBTransactionMode, fn: (s: IDBObjectStore) => IDBRequest<T>): Promise<T> => {
    const d = await open();
    return req(fn(d.transaction(STORE, mode).objectStore(STORE)));
  };
  return {
    get: <T>(k: string) => tx('readonly', (s) => s.get(k)) as Promise<T | undefined>,
    set: async (k, v) => {
      await tx('readwrite', (s) => s.put(v, k));
    },
    del: async (k) => {
      await tx('readwrite', (s) => s.delete(k));
    },
  };
}

export const RECORD = 'record';
export const STATUS = 'status';
export const LAST_DIAL = 'last-dial';

export type SaveOutcome =
  | { kind: 'saved'; fingerprintChanged: boolean; record: StoredRecord }
  | { kind: 'disabled'; reason: string | null }
  | { kind: 'invalid'; error: string };

function candidatesOf(v: unknown): Candidate[] {
  if (!Array.isArray(v)) return [];
  const out: Candidate[] = [];
  for (const c of v as Record<string, unknown>[]) {
    const protocol = c?.protocol;
    const port = Number(c?.port);
    if ((protocol !== 'udp' && protocol !== 'tcp') || typeof c.ip !== 'string' || !(port > 0 && port < 65536)) continue;
    // anything but an IP literal would end up in the SDP: refuse it
    if (!/^[0-9a-fA-F.:]+$/.test(c.ip)) continue;
    out.push({ protocol, ip: c.ip, port, kind: typeof c.kind === 'string' ? c.kind : undefined });
  }
  return out;
}

/**
 * Stores what `GET /api/remote/endpoint` said. Off on the server: the stored record is dropped (a dial
 * could not pass anyway). A new fingerprint (the device's TLS key changed) replaces the old record.
 */
export async function saveRecord(
  kv: Kv,
  j: Record<string, unknown>,
  now: number,
  importKey: (raw: Uint8Array) => Promise<CryptoKey> = importGateKey,
): Promise<SaveOutcome> {
  if (j?.version !== 1) return { kind: 'invalid', error: `unknown record version ${String(j?.version)}` };
  if (j.enabled !== true) {
    const reason = typeof j.reason === 'string' ? j.reason : null;
    await kv.set(STATUS, { enabled: false, reason, checkedAt: now } satisfies ServerStatus);
    await kv.del(RECORD);
    return { kind: 'disabled', reason };
  }
  const fp = typeof j.dtls_fingerprint === 'string' ? parseFingerprint(j.dtls_fingerprint) : null;
  const raw = typeof j.gate_key === 'string' ? b64decode(j.gate_key) : null;
  if (!fp) return { kind: 'invalid', error: 'no DTLS fingerprint' };
  if (!raw || raw.length !== 32) return { kind: 'invalid', error: 'no gate key' };
  const synced = typeof j.clock_synchronized === 'boolean' ? j.clock_synchronized : null;
  const serverTime = Number(j.server_time);
  // The server checks the dial time unless its clock is known to be unsynchronised (docs/remote.md
  // "Clocks": it treats unknown as synchronised), so the offset is kept then too.
  const clockOffset = synced !== false && serverTime > 0 ? Math.round(serverTime - now / 1000) : 0;
  const old = await kv.get<StoredRecord>(RECORD).catch(() => undefined);
  const record: StoredRecord = {
    version: 1,
    savedAt: now,
    fingerprint: fingerprintText(fp),
    gateKey: await importKey(raw),
    candidates: candidatesOf(j.candidates),
    publicAddresses: Array.isArray(j.public_addresses) ? (j.public_addresses as StoredRecord['publicAddresses']) : [],
    udpPort: typeof j.udp_port === 'number' ? j.udp_port : null,
    tcpPort: typeof j.tcp_port === 'number' ? j.tcp_port : null,
    clockOffset,
    clockSynchronized: synced,
  };
  raw.fill(0);
  await kv.set(RECORD, record);
  await kv.set(STATUS, { enabled: true, reason: null, checkedAt: now } satisfies ServerStatus);
  return { kind: 'saved', fingerprintChanged: !!old && old.fingerprint !== record.fingerprint, record };
}

export async function loadRecord(kv: Kv): Promise<StoredRecord | null> {
  try {
    const r = await kv.get<StoredRecord>(RECORD);
    return r && r.version === 1 && r.gateKey && Array.isArray(r.candidates) ? r : null;
  } catch {
    return null;
  }
}

/** "Forget this device's saved address": the record, what is known about it, and the remembered login. */
export async function forgetRecord(kv: Kv): Promise<void> {
  await Promise.all([kv.del(RECORD), kv.del(STATUS), kv.del(LAST_DIAL), kv.del('resume')]);
}

/** The dial time: the browser's clock moved by the stored offset, as u32 Unix seconds. */
export function dialTime(rec: Pick<StoredRecord, 'clockOffset'>, nowMs: number): number {
  return Math.floor(nowMs / 1000 + rec.clockOffset) >>> 0;
}

/** "3 min", "2 h", "5 days" */
export function ageText(ms: number): string {
  const s = Math.max(0, Math.round(ms / 1000));
  if (s < 90) return `${s} s`;
  if (s < 90 * 60) return `${Math.round(s / 60)} min`;
  if (s < 36 * 3600) return `${Math.round(s / 3600)} h`;
  return `${Math.round(s / 86400)} days`;
}
