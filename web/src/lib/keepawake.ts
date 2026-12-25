// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Ahmet OZER

// Keep-awake (Settings > Input), shared by every viewer and kept on the device
// (`GET`/`PUT /api/hid/keep_awake`, the `keep_awake` control message): after `idle_secs` without
// input the device draws a tiny pointer circle so the target never sleeps. It runs on the device
// (or its USB helper), not in the page, so `always` works with no browser open.

import { request } from './link';

export type KeepAwakeMode = 'off' | 'on_stream' | 'always';

export interface KeepAwakeStatus {
  mode: KeepAwakeMode;
  /** The pointer circles now. */
  active: boolean;
  /** Which device moves the pointer. */
  by: 'local' | 'helper';
  /** That device can (false: the USB helper is not connected or too old). */
  supported: boolean;
  /** A viewer streams the picture (what `on_stream` waits for). */
  streaming: boolean;
  note?: string;
}

export interface KeepAwakeSettings {
  mode: KeepAwakeMode;
  idle_secs: number;
  radius: number;
  period_ms: number;
  interval_ms: number;
}

export interface KeepAwakeInfo extends KeepAwakeSettings {
  status: KeepAwakeStatus;
}

export const MODES: { id: KeepAwakeMode; name: string; sub: string }[] = [
  { id: 'off', name: 'Off', sub: 'the target may sleep' },
  { id: 'on_stream', name: 'While streaming', sub: 'someone watches' },
  { id: 'always', name: 'Always', sub: 'also with no browser' },
];

/** The toolbar button's cycle: Off, While streaming, Always, Off. */
export function nextMode(m: KeepAwakeMode): KeepAwakeMode {
  return m === 'off' ? 'on_stream' : m === 'on_stream' ? 'always' : 'off';
}

const NAME: Record<KeepAwakeMode, string> = { off: 'Off', on_stream: 'While streaming', always: 'Always' };

/** The toolbar button in words: the mode, what it does now, and what the next press sets. */
export function buttonText(k: KeepAwakeInfo): string {
  const st = k.status;
  const by = st.by === 'helper' ? ' by the USB helper' : '';
  const what =
    k.mode === 'off'
      ? 'Keep awake is off: the target may sleep.'
      : k.mode === 'on_stream'
        ? "Keep awake while streaming: the target's pointer moves a little while a page shows the picture."
        : "Keep awake always: the target's pointer moves a little, also with no page open.";
  const now = k.mode === 'off' ? '' : !st.supported ? ` ${st.note ?? 'Not available now.'}` : st.active ? ` Moving now${by}; any input stops it.` : '';
  return `${what}${now} Press for ${NAME[nextMode(k.mode)]}.`;
}

/** Why settings would be refused, or null. Same rule as the server. */
export function settingsProblem(s: Partial<KeepAwakeSettings>): string | null {
  const int = (v: number | undefined) => v === undefined || Number.isInteger(v);
  if (![s.idle_secs, s.radius, s.period_ms, s.interval_ms].every(int)) return 'Whole numbers only.';
  if (s.idle_secs !== undefined && (s.idle_secs < 1 || s.idle_secs > 86400)) return 'Idle time is 1 to 86400 s.';
  if (s.radius !== undefined && (s.radius < 1 || s.radius > 50)) return 'Radius is 1 to 50 px.';
  if (s.interval_ms !== undefined && (s.interval_ms < 20 || s.interval_ms > 1000)) return 'A move every 20 to 1000 ms.';
  if (s.period_ms !== undefined && (s.period_ms < 200 || s.period_ms > 60000)) return 'One circle takes 200 to 60000 ms.';
  if (s.period_ms !== undefined && s.interval_ms !== undefined && s.period_ms < 4 * s.interval_ms) return 'One circle needs at least 4 moves.';
  return null;
}

/** One line on what keep-awake does now. */
export function statusText(k: KeepAwakeInfo | null | undefined): string {
  if (!k) return 'Not known yet (not connected).';
  const st = k.status;
  if (k.mode === 'off') return 'Off.';
  if (!st.supported) return st.note ?? 'Not available.';
  const where = st.by === 'helper' ? ' (by the USB helper)' : '';
  if (st.active) return `Moving the pointer in a small circle now${where}.`;
  if (k.mode === 'on_stream' && !st.streaming) return 'Waiting for a viewer to stream the picture.';
  return `Starts after ${k.idle_secs} s without input${where}.`;
}

/**
 * Whether `statusText` says more than the controls do: not "Off." under the Off button and not
 * the idle time that its own field shows, unless the USB helper does the moving.
 */
export function statusNews(k: KeepAwakeInfo | null | undefined): boolean {
  if (!k) return true;
  if (k.mode === 'off') return false;
  const st = k.status;
  return !st.supported || st.active || st.by === 'helper' || (k.mode === 'on_stream' && !st.streaming);
}

/**
 * What the section shows: the device's answer to this page's last change until a newer
 * `keep_awake` message arrives. So a change shows at once even when the control socket's message
 * is late or lost (the answer is the device's own state after the change, not a guess).
 */
export function shownInfo(
  pushed: KeepAwakeInfo | null,
  put: { info: KeepAwakeInfo; after: KeepAwakeInfo | null } | null,
): KeepAwakeInfo | null {
  return put && put.after === pushed ? put.info : pushed;
}

/** The toolbar indicator: shown while the pointer circles. */
export function indicatorShown(k: KeepAwakeInfo | null | undefined): boolean {
  return !!k && k.mode !== 'off' && k.status.active;
}

export interface PutResult { ok: boolean; info?: KeepAwakeInfo; error?: string }

export async function putKeepAwake(
  patch: Partial<KeepAwakeSettings>,
  f: typeof fetch = (input, init) => request(String(input), init),
): Promise<PutResult> {
  try {
    const r = await f('/api/hid/keep_awake', {
      method: 'PUT',
      credentials: 'same-origin',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify(patch),
    });
    const v = (await r.json().catch(() => ({}))) as KeepAwakeInfo & { error?: string };
    if (!r.ok) return { ok: false, error: v.error ?? `HTTP ${r.status}` };
    return { ok: true, info: v };
  } catch {
    return { ok: false, error: 'The device did not answer.' };
  }
}
