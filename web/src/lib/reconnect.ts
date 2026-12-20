// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Ahmet OZER

// Reconnect state machine for the video connection. Pure logic: the timer and the
// actions are injected, so it is unit-tested without a browser.

export type Phase = 'idle' | 'connecting' | 'connected' | 'backoff';

/** Why the last attempt ended. `ice` means the media path failed while the server answered. */
export type DownReason = 'ice-failed' | 'ice-disconnected' | 'timeout' | 'signalling' | 'stale' | 'closed' | 'no-video';

export interface Hooks {
  /** Start an attempt (a new offer). `attempt` counts from 0 after each success. */
  start(attempt: number): void;
  /** Throw away the current peer connection. */
  teardown(): void;
  /** Phase or reason changed. */
  change?(phase: Phase, reason: DownReason | null, attempt: number): void;
}

export interface Timers {
  set(fn: () => void, ms: number): unknown;
  clear(handle: unknown): void;
}

export interface Options {
  baseMs: number;
  maxMs: number;
  /** An `ice-disconnected` may heal by itself: wait this long before giving up on it. */
  disconnectGraceMs: number;
  /** An attempt that has not come up after this long counts as failed. */
  connectTimeoutMs: number;
}

export const defaults: Options = { baseMs: 500, maxMs: 8000, disconnectGraceMs: 2000, connectTimeoutMs: 12000 };

export const realTimers: Timers = {
  set: (fn, ms) => setTimeout(fn, ms),
  clear: (h) => clearTimeout(h as ReturnType<typeof setTimeout>),
};

export function backoffDelay(attempt: number, o: Options = defaults): number {
  return Math.min(o.maxMs, o.baseMs * 2 ** attempt);
}

export class Reconnector {
  phase: Phase = 'idle';
  reason: DownReason | null = null;
  /** Failed attempts since the last success. */
  attempt = 0;
  private timer: unknown = null;
  private grace: unknown = null;

  constructor(
    private hooks: Hooks,
    private timers: Timers = realTimers,
    private o: Options = defaults,
  ) {}

  start(): void {
    if (this.phase !== 'idle') return;
    this.attempt = 0;
    this.begin();
  }

  stop(): void {
    this.clearTimers();
    if (this.phase === 'idle') return;
    this.hooks.teardown();
    this.set('idle', null);
  }

  /** The media is flowing (ICE and DTLS connected). */
  up(): void {
    if (this.phase !== 'connecting' && this.phase !== 'connected') return;
    this.clearTimers();
    this.attempt = 0;
    this.reason = null;
    this.set('connected', null);
  }

  /** The connection failed or went away. */
  down(reason: DownReason): void {
    if (this.phase === 'idle' || this.phase === 'backoff') return;
    if (reason === 'ice-disconnected') {
      // Browsers report `disconnected` for short outages and recover on their own.
      if (this.grace === null) {
        this.grace = this.timers.set(() => {
          this.grace = null;
          this.down('ice-failed');
        }, this.o.disconnectGraceMs);
      }
      return;
    }
    this.clearTimers();
    this.hooks.teardown();
    const delay = backoffDelay(this.attempt, this.o);
    this.attempt += 1;
    this.set('backoff', reason);
    this.timer = this.timers.set(() => this.begin(), delay);
  }

  /** Page visible again or network back: retry now instead of waiting out the backoff. */
  nudge(): void {
    if (this.phase !== 'backoff') return;
    this.clearTimers();
    this.begin();
  }

  private begin(): void {
    this.clearTimers();
    this.set('connecting', this.reason);
    this.timer = this.timers.set(() => {
      this.timer = null;
      this.down('timeout');
    }, this.o.connectTimeoutMs);
    this.hooks.start(this.attempt);
  }

  private clearTimers(): void {
    if (this.timer !== null) this.timers.clear(this.timer);
    if (this.grace !== null) this.timers.clear(this.grace);
    this.timer = this.grace = null;
  }

  private set(phase: Phase, reason: DownReason | null): void {
    this.phase = phase;
    this.reason = reason;
    this.hooks.change?.(phase, reason, this.attempt);
  }
}
