// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Ahmet OZER

// "Wake target": POST /api/hid/wake sends a Left Shift tap and a one-unit mouse nudge that returns
// (nothing else), through the normal HID path, and says what came of it. Explicit action: it works
// while the panel has paused the normal input.

import { writable, type Readable } from 'svelte/store';
import { request } from './link';

export interface WakeOutcome {
  ok: boolean;
  /** Server code: target_online, target_offline, no_ack, mcu_error, hid_offline, rate_limited, network. */
  code: string;
  /** What to show. */
  message: string;
  /** The MCU answered every event. */
  acknowledged: boolean;
  retryAfter?: number;
}

const TEXT: Record<string, string> = {
  target_online: 'Sent and acknowledged by the HID. The target is reading the keyboard and mouse now.',
  target_offline:
    'Sent and acknowledged by the HID, but the target still has USB suspended or is not reading it (asleep or powered off?).',
  no_ack: 'Sent, but the HID did not answer in time.',
  mcu_error: 'Sent, but the HID reported an error (see the error counts below).',
  hid_offline: 'The HID microcontroller does not answer, so nothing was sent.',
};

/** Ask the server to wake the target; never throws. */
export async function postWake(f: typeof fetch = (input, init) => request(String(input), init)): Promise<WakeOutcome> {
  let r: Response;
  try {
    r = await f('/api/hid/wake', { method: 'POST', credentials: 'same-origin' });
  } catch {
    return { ok: false, code: 'network', acknowledged: false, message: 'Cannot reach the device.' };
  }
  const j = (await r.json().catch(() => ({}))) as {
    ok?: boolean;
    code?: string;
    message?: string;
    error?: string;
    acknowledged?: boolean;
    retry_after?: number;
  };
  const code = j.code ?? (r.ok ? 'sent' : 'failed');
  const retry = Number(j.retry_after ?? r.headers.get('Retry-After'));
  return {
    ok: r.ok && j.ok === true,
    code,
    acknowledged: j.acknowledged === true,
    message: TEXT[code] ?? j.message ?? j.error ?? `Wake failed (error ${r.status}).`,
    retryAfter: retry > 0 ? retry : undefined,
  };
}

export type WakePhase = 'idle' | 'running' | 'done' | 'failed';

export interface WakeView {
  phase: WakePhase;
  message: string;
  code: string;
  /** The target is still offline after the wake: the next step is Reset HID. */
  offerReset: boolean;
}

/** The button: idle -> running -> done | failed (the result stays until the next press). */
export class WakeFlow {
  private store = writable<WakeView>({ phase: 'idle', message: '', code: '', offerReset: false });
  readonly view: Readable<WakeView> = { subscribe: this.store.subscribe };
  private running = false;
  private last = -Infinity;

  /** `minMs`: the same limit as the server's (2 s), so a double tap does not show an error. */
  constructor(
    private post: () => Promise<WakeOutcome> = () => postWake(),
    private minMs = 2000,
    private now: () => number = () => Date.now(),
  ) {}

  async wake(): Promise<void> {
    if (this.running || this.now() - this.last < this.minMs) return;
    this.running = true;
    this.last = this.now();
    this.store.set({ phase: 'running', message: 'Sending Shift and a mouse nudge…', code: '', offerReset: false });
    const r = await this.post();
    this.running = false;
    this.last = this.now();
    this.store.set({
      phase: r.ok ? 'done' : 'failed',
      message: r.message,
      code: r.code,
      offerReset: r.code === 'target_offline' || r.code === 'no_ack',
    });
  }
}
