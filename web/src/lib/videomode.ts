// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Ahmet OZER

// Which video path a page uses: H.264 over WebRTC (bandwidth presets) or "Lowest latency", the capture
// dongle's JPEGs over a WebSocket or the remote tunnel's data channel (mjpeg.ts). The stored value
// stays 'mjpeg'. The choice is remembered per device
// (localStorage). Pure state machine: the players are started and stopped through hooks.

export type VideoMode = 'h264' | 'mjpeg';

export interface ModeState {
  /** What the user chose. */
  pref: VideoMode;
  /** What runs now. */
  active: VideoMode;
  /** Whether the server offers MJPEG passthrough; null until known. */
  available: boolean | null;
  /** Why the page fell back to H.264, shown to the user. */
  notice: string | null;
}

export const STORE_KEY = 'unkvm.videoMode';

export interface StorageLike {
  getItem(k: string): string | null;
  setItem(k: string, v: string): void;
}

export function loadPref(s: StorageLike | null): VideoMode {
  try {
    return s?.getItem(STORE_KEY) === 'mjpeg' ? 'mjpeg' : 'h264';
  } catch {
    return 'h264';
  }
}

export function savePref(s: StorageLike | null, m: VideoMode): void {
  try {
    s?.setItem(STORE_KEY, m);
  } catch {
    /* not remembered */
  }
}

export interface Running {
  stop(): void;
}

export interface Hooks {
  startH264(): Running;
  /** `fail` is called (once) when the mode does not work. */
  startMjpeg(fail: (reason: string) => void): Running;
  change(s: ModeState): void;
  storage: StorageLike | null;
}

export class ModeController {
  private running: Running | null = null;
  private st: ModeState;
  /** Bumped on every switch, so a late failure of an old player is ignored. */
  private gen = 0;

  constructor(private h: Hooks) {
    const pref = loadPref(h.storage);
    this.st = { pref, active: 'h264', available: null, notice: null };
  }

  get state(): ModeState {
    return this.st;
  }

  /**
   * Start. With MJPEG preferred, wait for `available` (setAvailable) before starting anything,
   * so the Pi does not start an H.264 session only to stop it a moment later.
   */
  start(): void {
    if (this.st.pref === 'h264') this.run('h264');
    this.emit();
  }

  setAvailable(a: boolean): void {
    this.st = { ...this.st, available: a };
    if (!this.running) this.run(this.st.pref === 'mjpeg' && a ? 'mjpeg' : 'h264');
    else if (!a && this.st.active === 'mjpeg') this.run('h264');
    this.emit();
  }

  /** The user picked a mode. */
  choose(m: VideoMode): void {
    savePref(this.h.storage, m);
    this.st = { ...this.st, pref: m, notice: null };
    const want: VideoMode = m === 'mjpeg' && this.st.available !== false ? 'mjpeg' : 'h264';
    if (!this.running || want !== this.st.active) this.run(want);
    this.emit();
  }

  dismissNotice(): void {
    this.st = { ...this.st, notice: null };
    this.emit();
  }

  stop(): void {
    this.gen++;
    this.running?.stop();
    this.running = null;
  }

  private run(m: VideoMode): void {
    this.stop();
    const gen = this.gen;
    this.st = { ...this.st, active: m };
    if (m === 'h264') {
      this.running = this.h.startH264();
      return;
    }
    this.running = this.h.startMjpeg((reason) => {
      if (gen !== this.gen) return;
      this.st = { ...this.st, notice: `Lowest latency mode stopped (${reason}). Using WebRTC.` };
      this.run('h264');
      this.emit();
    });
  }

  private emit(): void {
    this.h.change(this.st);
  }
}
