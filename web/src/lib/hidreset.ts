// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Ahmet OZER

// "Reset HID": POST /api/hid/reset and the button's confirm / progress / result flow. The reset is
// done by whichever device serves the keyboard and mouse: this one, or the USB helper.

import { writable, type Readable } from 'svelte/store';
import { request } from './link';
import type { HidStats } from './hidstatus';

/** `reset`: the backend's own reset (MCU reset line; on the USB gadget: release, the connection
 * stays). `replug`: unbind and bind the USB gadget (the target sees it unplugged and plugged in). */
export type ResetLevel = 'reset' | 'replug';

export interface ResetOutcome {
  ok: boolean;
  /** What to show: the result, or the server's error text. */
  message: string;
  /** Server code: no_reset_line, unsupported, refused, helper_not_connected, helper_unsupported,
   * rate_limited, busy, failed, timeout, stopped, network. */
  code?: string;
  /** Who did it: `local` (this device) or `helper` (the USB helper). */
  by?: string;
  /** Seconds to wait before trying again (rate limit). */
  retryAfter?: number;
}

/** "this device" / "the USB helper". */
export function whoText(by: string | null | undefined): string {
  return by === 'helper' ? 'the USB helper' : 'this device';
}

const sentence = (s: string) => (/[.!?]$/.test(s) ? s : `${s}.`);

/** Ask the server to reset the HID; never throws. */
export async function postReset(
  level: ResetLevel = 'reset',
  f: typeof fetch = (input, init) => request(String(input), init),
): Promise<ResetOutcome> {
  let r: Response;
  try {
    r = await f('/api/hid/reset', {
      method: 'POST',
      credentials: 'same-origin',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify({ level }),
    });
  } catch {
    return { ok: false, code: 'network', message: 'Cannot reach the device.' };
  }
  const j = (await r.json().catch(() => ({}))) as {
    ok?: boolean;
    code?: string;
    error?: string;
    message?: string;
    by?: string;
    took_ms?: number;
    retry_after?: number;
  };
  if (r.ok && j.ok) {
    const s = typeof j.took_ms === 'number' ? ` in ${(j.took_ms / 1000).toFixed(1)} s` : '';
    const what = j.message ? `: ${j.message}` : '';
    return { ok: true, by: j.by, message: sentence(`Done by ${whoText(j.by)}${s}${what}`) };
  }
  const retry = Number(j.retry_after ?? r.headers.get('Retry-After'));
  let message = j.error ?? `Reset failed (error ${r.status}).`;
  // Say which device failed, unless the text already does.
  if (j.by === 'helper' && j.error && !/USB helper/.test(j.error)) message = `USB helper: ${j.error}`;
  return { ok: false, code: j.code, by: j.by, message: sentence(message), retryAfter: retry > 0 ? retry : undefined };
}

/** What the Reset HID button can do now, from `hid_stats`. */
export interface ResetOffer {
  /** Levels that can work now; empty: none (see `note`). */
  levels: ResetLevel[];
  /** Who does it. */
  by: 'local' | 'helper';
  /** Why a level is missing (no reset line, camera on the gadget, helper away or too old). */
  note: string | null;
}

export function resetOffer(st: HidStats | null | undefined): ResetOffer | null {
  if (!st) return null;
  const levels = (st.reset_levels ?? (st.can_reset ? ['reset'] : [])).filter((l): l is ResetLevel => l === 'reset' || l === 'replug');
  return { levels, by: st.reset_by === 'helper' ? 'helper' : 'local', note: st.reset_note ?? null };
}

export type ResetPhase = 'idle' | 'confirm' | 'running' | 'done' | 'failed';

export interface ResetView {
  phase: ResetPhase;
  message: string;
}

/** The button: idle -> confirm -> running -> done | failed -> idle (after `clearMs`). */
export class ResetFlow {
  private store = writable<ResetView>({ phase: 'idle', message: '' });
  readonly view: Readable<ResetView> = { subscribe: this.store.subscribe };
  private phase: ResetPhase = 'idle';
  private timer: ReturnType<typeof setTimeout> | null = null;

  constructor(
    private post: (level: ResetLevel) => Promise<ResetOutcome> = (level) => postReset(level),
    private clearMs = 8000,
  ) {}

  private set(phase: ResetPhase, message = ''): void {
    this.phase = phase;
    this.store.set({ phase, message });
  }

  /** First press: ask for confirmation, or, when nothing can be reset now, say why at once. */
  ask(unavailable: string | null = null): void {
    if (this.phase === 'running') return;
    this.stopTimer();
    if (unavailable) {
      this.finish(false, unavailable);
      return;
    }
    this.set('confirm');
  }

  cancel(): void {
    if (this.phase === 'confirm') this.set('idle');
  }

  /** Confirmed: run the reset at `level`. Resolves when it is over. */
  async confirm(level: ResetLevel = 'reset'): Promise<void> {
    if (this.phase !== 'confirm') return;
    this.set('running', level === 'replug' ? 'Re-plugging the USB…' : 'Resetting the HID…');
    const r = await this.post(level);
    this.finish(r.ok, r.message);
  }

  private finish(ok: boolean, message: string): void {
    this.set(ok ? 'done' : 'failed', message);
    this.stopTimer();
    this.timer = setTimeout(() => {
      this.timer = null;
      if (this.phase === 'done' || this.phase === 'failed') this.set('idle');
    }, this.clearMs);
  }

  destroy(): void {
    this.stopTimer();
  }

  private stopTimer(): void {
    if (this.timer) clearTimeout(this.timer);
    this.timer = null;
  }
}
