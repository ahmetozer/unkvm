// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Ahmet OZER

// Settings > Input "Pen & touch": the USB digitizer's mode at run time (`PUT /api/hid/digitizer`,
// docs/digitizer.md "Changing the mode at run time") and the row's confirm / progress / result flow.
// The `hid` control message then reports the new `digitizer` and `digitizer_mode` by itself.

import { writable, type Readable } from 'svelte/store';
import { request } from './link';

export type DigitizerMode = 'off' | 'pen' | 'touch' | 'pen+touch';

export const DIGITIZER_MODES: { mode: DigitizerMode; label: string }[] = [
  { mode: 'off', label: 'Off' },
  { mode: 'pen', label: 'Pen' },
  { mode: 'touch', label: 'Touch' },
  { mode: 'pen+touch', label: 'Pen + touch' },
];

/** `hid.digitizer_mode` as a mode, or null (absent, null or unknown: the row is hidden). */
export function parseDigitizerMode(v: unknown): DigitizerMode | null {
  return DIGITIZER_MODES.some((m) => m.mode === v) ? (v as DigitizerMode) : null;
}

export function modeLabel(m: DigitizerMode): string {
  return DIGITIZER_MODES.find((x) => x.mode === m)?.label ?? m;
}

export interface ModeOutcome { ok: boolean; message: string; code?: string }

const sentence = (s: string) => (/[.!?]$/.test(s) ? s : `${s}.`);

/** Ask the device to switch; never throws. The answer can take up to ~20 s. */
export async function putDigitizerMode(
  mode: DigitizerMode,
  f: typeof fetch = (input, init) => request(String(input), init),
): Promise<ModeOutcome> {
  let r: Response;
  try {
    r = await f('/api/hid/digitizer', {
      method: 'PUT',
      credentials: 'same-origin',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify({ mode }),
    });
  } catch {
    return { ok: false, code: 'network', message: 'Cannot reach the device.' };
  }
  const j = (await r.json().catch(() => ({}))) as { ok?: boolean; code?: string; error?: string; message?: string; mode?: string; by?: string };
  if (r.ok && j.ok) {
    const done = parseDigitizerMode(j.mode) ?? mode;
    return { ok: true, message: sentence(j.message || `Pen & touch: ${modeLabel(done)}`) };
  }
  let message = j.error ?? `Not changed (error ${r.status}).`;
  if (j.by === 'helper' && j.error && !/USB helper/.test(j.error)) message = `USB helper: ${j.error}`;
  return { ok: false, code: j.code, message: sentence(message) };
}

export type ModePhase = 'idle' | 'confirm' | 'running' | 'done' | 'failed';

export interface ModeView {
  phase: ModePhase;
  /** The mode asked for (confirm, running). */
  target: DigitizerMode | null;
  message: string;
}

/** The row: idle -> confirm -> running -> done | failed -> idle (after `clearMs`). */
export class ModeFlow {
  private store = writable<ModeView>({ phase: 'idle', target: null, message: '' });
  readonly view: Readable<ModeView> = { subscribe: this.store.subscribe };
  private cur: ModeView = { phase: 'idle', target: null, message: '' };
  private timer: ReturnType<typeof setTimeout> | null = null;

  constructor(
    private put: (m: DigitizerMode) => Promise<ModeOutcome> = (m) => putDigitizerMode(m),
    /** Called after a switch that worked (the unsaved-changes list refreshes). */
    private onSwitched: () => void = () => {},
    private clearMs = 8000,
  ) {}

  private set(phase: ModePhase, target: DigitizerMode | null = null, message = ''): void {
    this.cur = { phase, target, message };
    this.store.set(this.cur);
  }

  /** A mode was picked; `current` is the one in force. The same mode again does nothing. */
  pick(mode: DigitizerMode, current: DigitizerMode | null): void {
    if (this.cur.phase === 'running') return;
    this.stopTimer();
    if (mode === current) {
      if (this.cur.phase === 'confirm') this.set('idle');
      return;
    }
    this.set('confirm', mode);
  }

  cancel(): void {
    if (this.cur.phase === 'confirm') this.set('idle');
  }

  /** Confirmed: switch. Resolves when the device answered. */
  async confirm(): Promise<void> {
    const target = this.cur.target;
    if (this.cur.phase !== 'confirm' || !target) return;
    this.set('running', target, 'Switching…');
    const r = await this.put(target);
    this.set(r.ok ? 'done' : 'failed', null, r.message);
    if (r.ok) this.onSwitched();
    this.timer = setTimeout(() => {
      this.timer = null;
      if (this.cur.phase === 'done' || this.cur.phase === 'failed') this.set('idle');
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
