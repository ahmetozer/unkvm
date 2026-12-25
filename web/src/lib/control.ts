// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Ahmet OZER

// Control WebSocket (/api/control): device state in, input out.
//
// State messages are JSON text frames; input messages are binary.
// The input layer builds its messages with `send()` and subscribes to `state`;
// nothing in here knows about keyboards or mice.

import { writable, type Readable } from 'svelte/store';
import { backoffDelay, defaults } from './reconnect';
import type { HidStats } from './hidstatus';
import type { HelperInfo } from './helper';
import type { PointerInfo } from './pointer';
import type { KeepAwakeInfo } from './keepawake';
import { openControl } from './link';
import type { SocketLike } from './remote/controlchannel';
import type { DigitizerCaps } from './input/digitizer';

export type Signal = 'idle' | 'ok' | 'lost' | 'unstable' | 'no_cable' | 'no_device';

export interface VideoInfo {
  source: string; signal: Signal; width: number; height: number;
  /** Seconds the captured picture has not changed (0 below 10 s or unknown). */
  still_s?: number;
  /** Why the video encoder produces nothing (the device retries it); absent while it works. */
  encoder_error?: string;
}
export interface HidInfo {
  online: boolean; busy: boolean; keyboard_online: boolean; mouse_online: boolean;
  leds: { caps: boolean; num: boolean; scroll: boolean }; mouse_absolute: boolean;
  /** Active outputs and host-connected flag; null when the firmware does not report them. */
  keyboard_output?: string | null; mouse_output?: string | null; connected?: boolean | null;
  /** The pen and touch digitizer (docs/digitizer.md); null or absent without one. */
  digitizer?: DigitizerCaps | null;
  /** The digitizer mode in force when it can be changed here (`PUT /api/hid/digitizer`); null or absent: it cannot. */
  digitizer_mode?: string | null;
  /** Why the mode cannot be changed now; null when it can. */
  digitizer_note?: string | null;
}

/** `input_stats` message: what the server received from this browser's control socket. */
export interface InputStatsMsg {
  keys: number;
  key_presses: number;
  moves: number;
  buttons: number;
  wheel: number;
  last_key_age_ms: number | null;
  last_input_age_ms: number | null;
}

export interface ControlState {
  /** The socket is open. */
  open: boolean;
  /** Server round trip of the last ping, ms. */
  rttMs: number | null;
  video: VideoInfo | null;
  hid: HidInfo | null;
  /** HID link counters (`hid_stats`). */
  hidStats: HidStats | null;
  clients: number | null;
  /** What the server received from this browser (`input_stats`), and when that message arrived. */
  inputStats?: InputStatsMsg | null;
  inputStatsAt?: number | null;
  /** The USB helper keyboard or mouse come from (`helper`, docs/link.md); null without one. */
  helper?: HelperInfo | null;
  /** When the `helper` message arrived (its `since_s` counts from then). */
  helperAt?: number | null;
  /** Pointer mode and absolute area (`pointer`), shared by every viewer. */
  pointer?: PointerInfo | null;
  /** Keep-awake settings and what it does now (`keep_awake`), shared by every viewer. */
  keepAwake?: KeepAwakeInfo | null;
}

const initial: ControlState = { open: false, rttMs: null, video: null, hid: null, hidStats: null, clients: null, inputStats: null, inputStatsAt: null };

/** The socket is given up when nothing came for this long (the server answers each 5 s ping). */
export const STALE_MS = 15_000;
/** After the page becomes visible again, a ping must be answered within this long. */
export const PROBE_MS = 4_000;

/** Binary message types, for the input layer. */
export const Msg = { key: 1, button: 2, absolute: 3, relative: 4, wheel: 5, releaseAll: 6, ping: 7 } as const;

export interface ControlOptions {
  /** Called when the socket cannot be opened and a session check says we are logged out. */
  onLoggedOut?: () => void;
  /** 'unreachable' (the device restarting, the network gone) is not a logout: the client keeps retrying. */
  checkSession?: () => Promise<'ok' | 'login' | 'setup' | 'unreachable'>;
  /** Opens the socket: a WebSocket when direct, the tunnel's control channel when remote (default: whichever is current). */
  open?: (url: string) => SocketLike;
}

export class ControlClient {
  private store = writable<ControlState>({ ...initial });
  readonly state: Readable<ControlState> = { subscribe: this.store.subscribe };
  private ws: SocketLike | null = null;
  private attempt = 0;
  private retry: ReturnType<typeof setTimeout> | null = null;
  private pingTimer: ReturnType<typeof setInterval> | null = null;
  private stopped = true;
  private listeners = new Set<(m: Record<string, unknown>) => void>();
  /** When the socket last delivered anything (a socket that stops delivering is dropped). */
  private lastRx = 0;
  private probe: ReturnType<typeof setTimeout> | null = null;

  constructor(private opts: ControlOptions = {}) {}

  start(): void {
    if (!this.stopped) return;
    this.stopped = false;
    if (typeof document !== 'undefined') document.addEventListener('visibilitychange', this.onVisible);
    this.connect();
  }

  stop(): void {
    this.stopped = true;
    if (typeof document !== 'undefined') document.removeEventListener('visibilitychange', this.onVisible);
    if (this.retry) clearTimeout(this.retry);
    if (this.pingTimer) clearInterval(this.pingTimer);
    if (this.probe) clearTimeout(this.probe);
    this.retry = this.pingTimer = this.probe = null;
    this.ws?.close();
    this.ws = null;
    this.store.set({ ...initial });
  }

  /**
   * Check that the open socket still delivers: a ping that gets no answer within `PROBE_MS` drops
   * it and connects again. A socket can stay "open" after the network under it is gone (iOS
   * Safari after the app was in the background, a VPN or NAT that forgot the connection): input
   * would then go nowhere and no state would arrive, while plain HTTP requests still work.
   */
  check(): void {
    if (this.stopped || !this.ws || this.ws.readyState !== 1 || this.probe) return;
    const asked = Date.now();
    this.ping();
    this.probe = setTimeout(() => {
      this.probe = null;
      if (this.lastRx < asked) this.drop();
    }, PROBE_MS);
  }

  private onVisible = (): void => {
    if (typeof document !== 'undefined' && document.visibilityState === 'visible') this.check();
  };

  /** Give up the current socket (silent too long) and connect again. */
  private drop(): void {
    const ws = this.ws;
    if (!ws) return;
    ws.onopen = ws.onmessage = ws.onclose = null;
    try {
      ws.close();
    } catch {
      /* already gone */
    }
    this.closed(ws);
  }

  private closed(ws: SocketLike): void {
    if (this.ws !== ws) return;
    this.ws = null;
    if (this.pingTimer) clearInterval(this.pingTimer);
    if (this.probe) clearTimeout(this.probe);
    this.pingTimer = this.probe = null;
    this.store.update((s) => ({ ...s, open: false, rttMs: null }));
    if (!this.stopped) void this.scheduleRetry();
  }

  /** Try again now (page visible, network back). */
  nudge(): void {
    if (this.stopped || this.ws) return;
    if (this.retry) clearTimeout(this.retry);
    this.retry = null;
    this.connect();
  }

  /** Send one binary input message. Returns false when the socket is not open (message dropped). */
  send(data: BufferSource): boolean {
    if (this.ws?.readyState !== 1) return false; // WebSocket.OPEN
    this.ws.send(data);
    return true;
  }

  /** Bytes sent but not yet on the network (0 when closed or unknown). */
  buffered(): number {
    return this.ws?.readyState === 1 ? (this.ws.bufferedAmount ?? 0) : 0;
  }

  /** Raw JSON messages as they arrive, for consumers that want more than `state`. */
  onMessage(fn: (m: Record<string, unknown>) => void): () => void {
    this.listeners.add(fn);
    return () => this.listeners.delete(fn);
  }

  private connect(): void {
    const url = `${location.protocol === 'https:' ? 'wss' : 'ws'}://${location.host}/api/control`;
    const ws = (this.opts.open ?? openControl)(url);
    ws.binaryType = 'arraybuffer';
    this.ws = ws;
    ws.onopen = () => {
      this.attempt = 0;
      this.store.update((s) => ({ ...s, open: true }));
      this.lastRx = Date.now();
      this.ping();
      this.pingTimer = setInterval(() => {
        if (Date.now() - this.lastRx > STALE_MS) this.drop();
        else this.ping();
      }, 5000);
    };
    ws.onmessage = (ev) => {
      this.lastRx = Date.now();
      if (typeof ev.data !== 'string') return;
      let m: Record<string, unknown>;
      try {
        m = JSON.parse(ev.data);
      } catch {
        return;
      }
      this.apply(m);
      this.listeners.forEach((fn) => fn(m));
    };
    ws.onclose = () => this.closed(ws);
  }

  private async scheduleRetry(): Promise<void> {
    const s = this.opts.checkSession ? await this.opts.checkSession() : 'ok';
    if (s === 'login' || s === 'setup') {
      this.opts.onLoggedOut?.();
      return;
    }
    if (this.stopped) return;
    const delay = backoffDelay(this.attempt++, defaults);
    this.retry = setTimeout(() => {
      this.retry = null;
      this.connect();
    }, delay);
  }

  private ping(): void {
    const b = new DataView(new ArrayBuffer(9));
    b.setUint8(0, Msg.ping);
    b.setBigUint64(1, BigInt(Date.now()));
    this.send(b);
  }

  private apply(m: Record<string, unknown>): void {
    switch (m.type) {
      case 'video':
        this.store.update((s) => ({ ...s, video: m as unknown as VideoInfo }));
        break;
      case 'hid':
        this.store.update((s) => ({ ...s, hid: m as unknown as HidInfo }));
        break;
      case 'hid_stats':
        this.store.update((s) => ({ ...s, hidStats: m as unknown as HidStats }));
        break;
      case 'input_stats':
        this.store.update((s) => ({ ...s, inputStats: m as unknown as InputStatsMsg, inputStatsAt: Date.now() }));
        break;
      case 'pointer':
        this.store.update((s) => ({ ...s, pointer: m as unknown as PointerInfo }));
        break;
      case 'keep_awake':
        this.store.update((s) => ({ ...s, keepAwake: m as unknown as KeepAwakeInfo }));
        break;
      case 'helper':
        this.store.update((s) => ({ ...s, helper: m as unknown as HelperInfo, helperAt: Date.now() }));
        break;
      case 'clients':
        this.store.update((s) => ({ ...s, clients: Number(m.count) }));
        break;
      case 'error':
        // over the tunnel: the login ended (logout, idle timeout); the server processes nothing more
        if (m.code === 'login_required') this.opts.onLoggedOut?.();
        break;
      case 'pong':
        this.store.update((s) => ({ ...s, rttMs: Math.max(0, Date.now() - Number(m.t)) }));
        break;
    }
  }
}
