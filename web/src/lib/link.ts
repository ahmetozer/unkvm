// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Ahmet OZER

// How the page reaches the device: "direct" (its own HTTPS origin, on the LAN or a VPN) or "remote"
// (the dial-in tunnel, docs/remote.md). Home is tried first with a short timeout; when it does not
// answer, the stored endpoint record is dialled. Every HTTP call of the page goes through `request()`
// (fetch when direct, the tunnel's `api` channel when remote) and the control socket through
// `openControl()` (WebSocket when direct, the `control` channel when remote): same messages either way.

import { writable, type Readable } from 'svelte/store';
import { dial as realDial, DialError, type Tunnel } from './remote/dial';
import type { SocketLike } from './remote/controlchannel';
import type { SocketLike as MjpegSocket } from './mjpeg';
import type { CameraSocket } from './remote/camerachannel';
import { idbKv, LAST_DIAL, loadRecord, STATUS, type DialResult, type Kv, type ServerStatus, type StoredRecord } from './remote/record';

export type LinkKind = 'checking' | 'direct' | 'connecting' | 'remote' | 'unreachable';
/** Why the device cannot be reached: no record stored, remote access off on the device, no WebRTC here, or the dial failed. */
export type LinkReason = 'no-record' | 'disabled' | 'no-webrtc' | 'failed' | null;

export interface LinkState {
  kind: LinkKind;
  reason: LinkReason;
  /** What is happening or what went wrong, in words. */
  detail: string;
  /** Next automatic try (unreachable), Date.now() based. */
  retryAt: number | null;
  /** Bumped with every new tunnel; a new tunnel has no login (the old one's ended with it). */
  tunnelEpoch: number;
}

export const HOME_TIMEOUT_MS = 2500;
export const BACKOFF_MS = [1000, 3000, 10_000, 30_000, 60_000] as const;

export interface LinkDeps {
  /** The page's own origin answers (any HTTP status below 500). */
  homeCheck(signal: AbortSignal): Promise<boolean>;
  loadRecord(): Promise<StoredRecord | null>;
  serverStatus(): Promise<ServerStatus | null>;
  dial(rec: StoredRecord, signal: AbortSignal): Promise<Tunnel>;
  noteDial(r: DialResult): void;
  now(): number;
  setTimer(fn: () => void, ms: number): unknown;
  clearTimer(t: unknown): void;
  visible(): boolean;
}

const SETTLED: LinkKind[] = ['direct', 'remote', 'unreachable'];

export class Link {
  private store = writable<LinkState>({ kind: 'checking', reason: null, detail: '', retryAt: null, tunnelEpoch: 0 });
  readonly state: Readable<LinkState> = { subscribe: this.store.subscribe };
  private snap: LinkState = { kind: 'checking', reason: null, detail: '', retryAt: null, tunnelEpoch: 0 };
  private tun: Tunnel | null = null;
  private running = false;
  private again = false;
  private started = false;
  private stopped = false;
  private failures = 0;
  private timer: unknown = null;
  private round: AbortController | null = null;

  constructor(private d: LinkDeps) {}

  get current(): LinkState {
    return this.snap;
  }

  get tunnel(): Tunnel | null {
    return this.tun;
  }

  /** First round (idempotent). */
  start(): void {
    if (this.started) return;
    this.started = true;
    void this.run();
  }

  /** Resolves with the next settled state (direct, remote or unreachable). */
  settled(): Promise<LinkState> {
    if (SETTLED.includes(this.snap.kind) && !this.running) return Promise.resolve(this.snap);
    return new Promise((resolve) => {
      const off = this.store.subscribe((s) => {
        if (SETTLED.includes(s.kind) && !this.running) {
          queueMicrotask(() => off());
          resolve(s);
        }
      });
    });
  }

  /** Try now: the Retry button, the page shown again, the network back. Nothing while direct or remote and alive. */
  retryNow(): void {
    if (this.stopped) return;
    if (this.snap.kind === 'remote' && this.tun?.alive()) return;
    if (this.snap.kind === 'direct') return;
    this.clearTimer();
    this.failures = 0;
    void this.run();
  }

  /** The direct origin stopped answering (left home with the page open): look again, dial if needed. */
  recheck(): void {
    if (this.stopped || this.snap.kind === 'remote') return;
    this.clearTimer();
    void this.run();
  }

  /** The network changed: a tunnel may be gone without ICE saying so yet. */
  networkChanged(): void {
    if (this.snap.kind === 'remote' && this.tun && !this.tun.alive()) this.tun.close();
    else if (this.snap.kind === 'unreachable') this.retryNow();
  }

  /** HTTP to the device, whichever way it is reached now. Same contract as fetch. */
  request(input: string, init?: RequestInit): Promise<Response> {
    if (this.tun) return this.tun.api.fetch(input, init);
    return globalThis.fetch(input, init);
  }

  /** The control channel as a WebSocket-shaped object. */
  openControl(url: string): SocketLike {
    if (this.tun) return this.tun.control.attach();
    return new WebSocket(url) as unknown as SocketLike;
  }

  openMjpeg(url: string): MjpegSocket {
    if (this.tun) return this.tun.mjpeg.attach();
    return new WebSocket(url) as unknown as MjpegSocket;
  }

  /** The page's camera stream: a WebSocket when direct, the tunnel's `camera` channel when remote. */
  openCamera(url: string): CameraSocket {
    if (this.tun) return this.tun.camera.attach();
    return new WebSocket(url) as unknown as CameraSocket;
  }

  /** Ends the tunnel (logout over the tunnel; tests). */
  stop(): void {
    this.stopped = true;
    this.clearTimer();
    this.round?.abort();
    this.closeTunnel();
  }

  private set(p: Partial<LinkState>): void {
    this.snap = { ...this.snap, ...p };
    this.store.set(this.snap);
  }

  private clearTimer(): void {
    if (this.timer !== null) this.d.clearTimer(this.timer);
    this.timer = null;
  }

  private closeTunnel(): void {
    const t = this.tun;
    this.tun = null;
    t?.close();
  }

  private scheduleRetry(): void {
    this.clearTimer();
    const ms = BACKOFF_MS[Math.min(this.failures, BACKOFF_MS.length - 1)];
    this.failures++;
    this.set({ retryAt: this.d.now() + ms });
    this.timer = this.d.setTimer(() => {
      this.timer = null;
      // a hidden page does not dial; showing it again (retryNow) does
      if (this.d.visible()) void this.run();
    }, ms);
  }

  private async run(): Promise<void> {
    if (this.stopped) return;
    if (this.running) {
      this.again = true;
      return;
    }
    this.running = true;
    try {
      do {
        this.again = false;
        await this.once();
      } while (this.again && !this.stopped && this.snap.kind !== 'direct' && this.snap.kind !== 'remote');
    } finally {
      this.running = false;
      this.store.set(this.snap); // settled() waits for running to end
    }
  }

  private async once(): Promise<void> {
    const ac = new AbortController();
    this.round = ac;
    if (this.snap.kind !== 'connecting') this.set({ kind: this.snap.kind === 'checking' ? 'checking' : 'connecting', detail: 'Looking for the device on this network', retryAt: null });
    const home = await this.d.homeCheck(ac.signal).catch(() => false);
    if (this.stopped) return;
    if (home) {
      this.closeTunnel();
      this.failures = 0;
      this.clearTimer();
      this.set({ kind: 'direct', reason: null, detail: '', retryAt: null });
      return;
    }
    const rec = await this.d.loadRecord().catch(() => null);
    if (!rec) {
      const st = await this.d.serverStatus().catch(() => null);
      const off = st && !st.enabled;
      this.set({
        kind: 'unreachable',
        reason: off ? 'disabled' : 'no-record',
        detail: off
          ? `Remote access is off on the device${st?.reason ? ` (${st.reason})` : ''}.`
          : 'This browser has no saved address of the device. Open this page once at home or over the VPN, log in, and it is saved.',
        retryAt: null,
      });
      this.scheduleRetry();
      return;
    }
    this.set({ kind: 'connecting', reason: null, detail: 'Not at home: dialling the device at its saved address', retryAt: null });
    try {
      const t = await this.d.dial(rec, ac.signal);
      if (this.stopped) {
        t.close();
        return;
      }
      this.tun = t;
      this.failures = 0;
      this.d.noteDial({ at: this.d.now(), ok: true, detail: 'connected' });
      t.onClose((why) => this.lost(t, why));
      this.set({ kind: 'remote', reason: null, detail: '', retryAt: null, tunnelEpoch: this.snap.tunnelEpoch + 1 });
    } catch (e) {
      const kind = e instanceof DialError ? e.kind : 'failed';
      const msg = (e as Error)?.message ?? String(e);
      this.d.noteDial({ at: this.d.now(), ok: false, detail: msg });
      // Turned off since the record was saved (Settings, from outside): a dial cannot pass; say so.
      const st = kind === 'no-webrtc' ? null : await this.d.serverStatus().catch(() => null);
      if (st && !st.enabled && st.checkedAt >= rec.savedAt) {
        this.set({
          kind: 'unreachable',
          reason: 'disabled',
          detail: `Remote access is off on the device${st.reason ? ` (${st.reason})` : ''}.`,
        });
      } else {
        this.set({ kind: 'unreachable', reason: kind === 'no-webrtc' ? 'no-webrtc' : kind === 'no-record' ? 'no-record' : 'failed', detail: msg });
      }
      if (kind !== 'no-webrtc') this.scheduleRetry();
    }
  }

  private lost(t: Tunnel, why: string): void {
    if (this.tun !== t || this.stopped) return;
    this.tun = null;
    this.set({ kind: 'connecting', reason: null, detail: `${why} Connecting again`, retryAt: null });
    this.failures = 0;
    void this.run();
  }
}

/** The page's own origin answers: any HTTP status below 500 within HOME_TIMEOUT_MS. */
export async function defaultHomeCheck(signal: AbortSignal, timeoutMs = HOME_TIMEOUT_MS): Promise<boolean> {
  const ac = new AbortController();
  const abort = () => ac.abort();
  signal.addEventListener('abort', abort, { once: true });
  const timer = setTimeout(abort, timeoutMs);
  try {
    const r = await globalThis.fetch('/api/session', { credentials: 'same-origin', cache: 'no-store', signal: ac.signal });
    return r.status < 500;
  } catch {
    return false;
  } finally {
    clearTimeout(timer);
    signal.removeEventListener('abort', abort);
  }
}

let kvSingleton: Kv | null = null;
export function remoteKv(): Kv {
  kvSingleton ??= idbKv();
  return kvSingleton;
}

let linkSingleton: Link | null = null;

/** The page's link, created on first use with the browser's dependencies. */
export function link(): Link {
  if (linkSingleton) return linkSingleton;
  const kv = remoteKv();
  const l = new Link({
    homeCheck: (s) => defaultHomeCheck(s),
    loadRecord: () => loadRecord(kv),
    serverStatus: () => kv.get<ServerStatus>(STATUS).then((s) => s ?? null),
    dial: (rec, signal) => realDial(rec, { signal }),
    noteDial: (r) => void kv.set(LAST_DIAL, r).catch(() => {}),
    now: () => Date.now(),
    setTimer: (fn, ms) => setTimeout(fn, ms),
    clearTimer: (t) => clearTimeout(t as ReturnType<typeof setTimeout>),
    visible: () => typeof document === 'undefined' || document.visibilityState === 'visible',
  });
  linkSingleton = l;
  if (typeof window !== 'undefined') {
    const again = () => {
      if (document.visibilityState === 'visible') l.retryNow();
    };
    document.addEventListener('visibilitychange', again);
    window.addEventListener('online', () => l.retryNow());
    (navigator as Navigator & { connection?: EventTarget }).connection?.addEventListener?.('change', () => l.networkChanged());
  }
  return l;
}

/** For tests: put a link of their own in place (or null to start over). */
export function setLink(l: Link | null): void {
  linkSingleton = l;
}

/** fetch() for every call to the device: direct or through the tunnel. */
export function request(input: string, init?: RequestInit): Promise<Response> {
  return linkSingleton ? linkSingleton.request(input, init) : globalThis.fetch(input, init);
}

/** The control socket, whichever way the device is reached. */
export function openControl(url: string): SocketLike {
  return linkSingleton ? linkSingleton.openControl(url) : (new WebSocket(url) as unknown as SocketLike);
}

/** The MJPEG picture stream: a WebSocket when direct, the tunnel's `mjpeg` channel when remote. */
export function openMjpeg(url: string): MjpegSocket {
  return linkSingleton ? linkSingleton.openMjpeg(url) : (new WebSocket(url) as unknown as MjpegSocket);
}

/** The camera stream towards the target: a WebSocket when direct, the tunnel's `camera` channel when remote. */
export function openCamera(url: string): CameraSocket {
  return linkSingleton ? linkSingleton.openCamera(url) : (new WebSocket(url) as unknown as CameraSocket);
}

/** Whether calls go through the tunnel now. */
export function tunnelled(): boolean {
  return !!linkSingleton?.tunnel;
}
