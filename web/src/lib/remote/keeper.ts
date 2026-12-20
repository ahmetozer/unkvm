// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Ahmet OZER

// Keeps the endpoint record fresh while the page is logged in: at once, every 10 minutes and when the
// page is shown again, over whichever way the device is reached (on the LAN/VPN that is what saves it
// the first time; through the tunnel it keeps the clock offset and addresses current).

import { writable, type Readable } from 'svelte/store';
import { LAST_DIAL, RECORD, STATUS, forgetRecord, saveRecord, type DialResult, type Kv, type SaveOutcome, type ServerStatus, type StoredRecord } from './record';
import { RESUME, type StoredToken } from './resume';

export const REFRESH_MS = 10 * 60_000;
/** Shown again sooner than this after the last refresh: no new fetch. */
export const MIN_GAP_MS = 60_000;

/** What Settings shows about remote access. */
export interface RemoteInfo {
  status: ServerStatus | null;
  record: Pick<StoredRecord, 'savedAt' | 'fingerprint' | 'candidates' | 'publicAddresses' | 'clockOffset' | 'clockSynchronized'> | null;
  lastDial: DialResult | null;
  /** A remembered login (resume token) is kept; its expiry (null: not said). The token itself is never exposed here. */
  remembered: { expiresAt: number | null } | null;
  /** The last refresh's outcome, in words ("" before any). */
  note: string;
}

const info = writable<RemoteInfo>({ status: null, record: null, lastDial: null, remembered: null, note: '' });
export const remoteInfo: Readable<RemoteInfo> = { subscribe: info.subscribe };

export async function readInfo(kv: Kv): Promise<void> {
  const [status, record, lastDial, resume] = await Promise.all([
    kv.get<ServerStatus>(STATUS).catch(() => undefined),
    kv.get<StoredRecord>(RECORD).catch(() => undefined),
    kv.get<DialResult>(LAST_DIAL).catch(() => undefined),
    kv.get<StoredToken>(RESUME).catch(() => undefined),
  ]);
  info.update((i) => ({
    ...i,
    status: status ?? null,
    record: record
      ? {
          savedAt: record.savedAt,
          fingerprint: record.fingerprint,
          candidates: record.candidates,
          publicAddresses: record.publicAddresses,
          clockOffset: record.clockOffset,
          clockSynchronized: record.clockSynchronized,
        }
      : null,
    lastDial: lastDial ?? null,
    remembered: resume ? { expiresAt: resume.expiresAt ?? null } : null,
  }));
}

export function noteText(o: SaveOutcome): string {
  switch (o.kind) {
    case 'saved':
      return o.fingerprintChanged ? "The device's key changed (new TLS key); the saved address was replaced." : '';
    case 'disabled':
      return 'Remote access is off on the device; nothing is saved.';
    case 'invalid':
      return `The device sent a record this page cannot use (${o.error}).`;
  }
}

/** One refresh. Never throws; null when nothing could be fetched (logged out, unreachable, no WebCrypto). */
export async function refreshRecord(kv: Kv, request: (p: string, i?: RequestInit) => Promise<Response>, now = Date.now): Promise<SaveOutcome | null> {
  if (typeof crypto === 'undefined' || !crypto.subtle) return null;
  try {
    const r = await request('/api/remote/endpoint', { credentials: 'same-origin', cache: 'no-store' });
    if (!r.ok) return null;
    const o = await saveRecord(kv, (await r.json()) as Record<string, unknown>, now());
    info.update((i) => ({ ...i, note: noteText(o) }));
    await readInfo(kv);
    return o;
  } catch {
    return null;
  }
}

export async function forget(kv: Kv): Promise<void> {
  await forgetRecord(kv).catch(() => {});
  info.update((i) => ({ ...i, note: 'Forgotten. Open the page at home or over the VPN to save it again.' }));
  await readInfo(kv);
}

/** Refresh now, every REFRESH_MS, and when the page is shown again. Returns the stop function. */
export function keepRecordFresh(kv: Kv, request: (p: string, i?: RequestInit) => Promise<Response>): () => void {
  let last = 0;
  const go = () => {
    if (Date.now() - last < MIN_GAP_MS) return;
    last = Date.now();
    void refreshRecord(kv, request);
  };
  go();
  const timer = setInterval(() => {
    last = 0;
    go();
  }, REFRESH_MS);
  const vis = () => {
    if (document.visibilityState === 'visible') go();
  };
  document.addEventListener('visibilitychange', vis);
  return () => {
    clearInterval(timer);
    document.removeEventListener('visibilitychange', vis);
  };
}
