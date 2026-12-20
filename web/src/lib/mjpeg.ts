// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Ahmet OZER

// "Lowest latency" video: the capture dongle's JPEG frames , decoded with createImageBitmap and drawn on a canvas. They come over a WebSocket on
// the LAN, or over the remote tunnel's `mjpeg` data channel (remote/mjpegchannel.ts, which hands on
// whole messages in the same shape), so both share this decode-and-draw path. Each picture is acked
// once it is decoded; the server sends the next only within its window of unacked pictures (one on a
// WebSocket) and always its newest picture, so a slow link or a slow device drops pictures instead
// of falling behind. Pictures that arrive while one is being decoded replace each other: only the
// newest is decoded next. No WebCodecs: works on Safari 15+.

import type { PlayerState } from './player';
import type { Timers } from './reconnect';
import { realTimers } from './reconnect';
import { limitsMessage, noLimits, type MjpegLimits } from './mjpegcap';
import { openMjpeg } from './link';

export const VERSION = 1;
export const KIND_FRAME = 1;
export const KIND_KEEPALIVE = 2;
export const FLAG_SIZE_CHANGED = 1;
export const HEADER_LEN = 32;

export interface FrameHeader {
  kind: number;
  flags: number;
  /** Message number on this socket; the ack carries it back. */
  seq: number;
  /** Capture time on the server's clock, ms (only differences mean anything). */
  captureMs: number;
  width: number;
  height: number;
  /** Pictures the server skipped for this client so far. */
  dropped: number;
  /** Capture to handed to the socket, on the server. */
  captureToSentMs: number;
  /** Where the JPEG starts. */
  headerLen: number;
}

/** The 32-byte little-endian header; null if it is not one. */
export function parseHeader(buf: ArrayBuffer): FrameHeader | null {
  if (buf.byteLength < HEADER_LEN) return null;
  const d = new DataView(buf);
  if (d.getUint8(0) !== VERSION) return null;
  const headerLen = d.getUint16(2, true);
  if (headerLen < HEADER_LEN || headerLen > buf.byteLength) return null;
  return {
    kind: d.getUint8(1),
    seq: d.getUint32(4, true),
    captureMs: d.getFloat64(8, true),
    width: d.getUint16(16, true),
    height: d.getUint16(18, true),
    dropped: d.getUint32(20, true),
    captureToSentMs: d.getFloat32(24, true),
    flags: d.getUint8(28),
    headerLen,
  };
}

export const ackMessage = (seq: number): string => JSON.stringify({ ack: seq });

export interface MjpegStats {
  width: number | null;
  height: number | null;
  /** Pictures received per second. */
  fps: number | null;
  kbps: number | null;
  avgFrameBytes: number | null;
  /** Skipped by the server for this client (a newer picture was ready). */
  dropped: number | null;
  /** createImageBitmap time, mean over the last second. */
  decodeMs: number | null;
  /** Server: frame handed to the socket until its ack came back (network both ways + decode here). */
  ackRttMs: number | null;
  /** Server: capture to handed to the socket. */
  captureToSentMs: number | null;
  captureToSentMaxMs: number | null;
  keepalives: number | null;
  /** Server: pictures dropped because of this viewer's bandwidth cap. */
  droppedCap: number | null;
  /** Server: the bandwidth cap in force, kbit/s, 0 = none. */
  capKbps: number | null;
  /** Server: pictures skipped because the link (or this browser) was behind. */
  droppedBackpressure: number | null;
  /** How pictures arrive: 'ws' (WebSocket) or 'datachannel' (the remote tunnel). */
  transport: string | null;
  /** Pictures that arrived while another was being decoded and were replaced here. */
  droppedHere: number | null;
}

export const emptyMjpegStats: MjpegStats = {
  width: null, height: null, fps: null, kbps: null, avgFrameBytes: null, dropped: null, decodeMs: null,
  ackRttMs: null, captureToSentMs: null, captureToSentMaxMs: null, keepalives: null, droppedCap: null, capKbps: null,
  droppedBackpressure: null, transport: null, droppedHere: null,
};

/** Seconds looked at by the throughput guard, and how many of them must be starved. */
export const GUARD_WINDOW_S = 10;
export const GUARD_STARVED_S = 8;
/** Uncapped, fewer pictures a second than this while the link drops pictures is too slow. */
export const GUARD_MIN_FPS = 5;

/**
 * Over the remote tunnel: is the link clearly too slow for this mode? Fed once a second with the
 * server's stats. A second is starved when the server skipped pictures because the data channel was
 * behind, and what arrived is far below what was asked for (under half the bandwidth cap, or with no
 * cap under GUARD_MIN_FPS pictures a second). GUARD_STARVED_S starved seconds out of the last
 * GUARD_WINDOW_S give a reason to switch to H.264 (once; the page does not switch back by itself, so it
 * cannot flap). A still screen sends few pictures but skips none, so it never counts.
 */
export class ThroughputGuard {
  private secs: boolean[] = [];
  private lastBp: number | null = null;

  update(s: { transport: string | null; droppedBackpressure: number | null; fps: number | null; kbps: number | null; capKbps: number | null }): string | null {
    if (s.transport !== 'datachannel' || s.droppedBackpressure === null) return null;
    const delta = this.lastBp === null ? 0 : s.droppedBackpressure - this.lastBp;
    this.lastBp = s.droppedBackpressure;
    const fps = s.fps ?? 0;
    const kbps = s.kbps ?? 0;
    const cap = s.capKbps ?? 0;
    const low = cap > 0 ? kbps < cap / 2 : fps < GUARD_MIN_FPS;
    this.secs.push(delta > 0 && low);
    if (this.secs.length > GUARD_WINDOW_S) this.secs.shift();
    const starved = this.secs.filter(Boolean).length;
    if (this.secs.length < GUARD_WINDOW_S || starved < GUARD_STARVED_S) return null;
    const got = cap > 0 ? `${Math.round(kbps)} of ${cap} kbit/s` : `${fps.toFixed(0)} pictures a second`;
    return `the connection is too slow for it: ${got} got through`;
  }
}

/**
 * Capture to decoded picture, estimated without clock sync: the server's capture-to-sent, plus
 * one network leg (the ack round trip minus the decode in it, halved), plus the decode.
 * Leaves out the capture device itself and the display.
 */
export function estimatedDelayMs(s: Pick<MjpegStats, 'captureToSentMs' | 'ackRttMs' | 'decodeMs'>): number | null {
  if (s.captureToSentMs === null || s.ackRttMs === null) return null;
  const dec = s.decodeMs ?? 0;
  return s.captureToSentMs + Math.max(0, s.ackRttMs - dec) / 2 + dec;
}

/** Received-side figures over a sliding window. Pure. */
export class ReceiveWindow {
  private frames: { t: number; bytes: number; decodeMs: number }[] = [];
  constructor(private spanMs = 1000) {}
  add(t: number, bytes: number, decodeMs: number): void {
    this.frames.push({ t, bytes, decodeMs });
  }
  read(now: number): Pick<MjpegStats, 'fps' | 'kbps' | 'avgFrameBytes' | 'decodeMs'> {
    this.frames = this.frames.filter((f) => now - f.t <= this.spanMs);
    const n = this.frames.length;
    const bytes = this.frames.reduce((a, f) => a + f.bytes, 0);
    const per = this.spanMs / 1000;
    return {
      fps: n / per,
      kbps: (bytes * 8) / 1000 / per,
      avgFrameBytes: n ? bytes / n : null,
      decodeMs: n ? this.frames.reduce((a, f) => a + f.decodeMs, 0) / n : null,
    };
  }
}

export interface SocketLike {
  binaryType: string;
  readyState: number;
  onopen: ((ev: unknown) => void) | null;
  onmessage: ((ev: { data: unknown }) => void) | null;
  onclose: ((ev: { code: number; reason: string }) => void) | null;
  onerror: ((ev: unknown) => void) | null;
  send(data: string): void;
  close(): void;
}

export interface BitmapLike {
  width: number;
  height: number;
  close(): void;
}

export interface Deps {
  open(url: string): SocketLike;
  decode(jpeg: Blob): Promise<BitmapLike>;
  now(): number;
  timers: Timers;
  /** 'login' or 'setup' when the session is gone; 'unreachable' (device restarting) is retried like a drop. */
  checkSession(): Promise<string>;
  url(): string;
}

export interface MjpegEvents {
  state(s: PlayerState): void;
  stats?(s: MjpegStats): void;
  /** Draw a decoded picture; the player closes the bitmap afterwards. */
  draw(b: BitmapLike): void;
  loggedOut?(): void;
  /** This mode does not work here: switch to H.264. */
  failed(reason: string): void;
}

/** No picture this long after connecting counts as a failure. */
export const FIRST_FRAME_TIMEOUT_MS = 8000;
/** After it worked, reconnect this many times before giving up. */
export const MAX_RETRIES = 4;
const BACKOFF_MS = [500, 1000, 2000, 4000];

export class MjpegPlayer {
  private ws: SocketLike | null = null;
  private gen = 0;
  private everPlayed = false;
  private framesThisSocket = 0;
  private retries = 0;
  private decodeErrors = 0;
  private timer: unknown = null;
  private statsTimer: unknown = null;
  private firstTimer: unknown = null;
  private stopped = false;
  private win: ReceiveWindow;
  private server: Pick<
    MjpegStats,
    'ackRttMs' | 'captureToSentMs' | 'captureToSentMaxMs' | 'keepalives' | 'droppedCap' | 'capKbps' | 'droppedBackpressure' | 'transport'
  > = {
    ackRttMs: null, captureToSentMs: null, captureToSentMaxMs: null, keepalives: null, droppedCap: null, capKbps: null,
    droppedBackpressure: null, transport: null,
  };
  /** A picture is being decoded; the newest one that arrived meanwhile waits here. */
  private decoding = false;
  private pending: { gen: number; data: ArrayBuffer; h: FrameHeader } | null = null;
  private droppedHere = 0;
  private guard = new ThroughputGuard();
  /** What the user wants, and what the current socket has been told. */
  private limits: MjpegLimits = { ...noLimits };
  private told: MjpegLimits = { ...noLimits };
  private last: { width: number; height: number; dropped: number } | null = null;
  private st: PlayerState = { phase: 'idle', reason: null, attempt: 0, playing: false, error: null };

  constructor(private ev: MjpegEvents, private deps: Deps) {
    this.win = new ReceiveWindow();
  }

  get state(): PlayerState {
    return this.st;
  }

  /** The viewer's caps; sent now if the socket is up, and again after every reconnect. */
  setLimits(l: MjpegLimits): void {
    this.limits = { ...l };
    this.tell(this.gen);
  }

  /** Bring the server's caps for this socket in line with the wanted ones (changed fields only). */
  private tell(gen: number): void {
    if (gen !== this.gen || !this.ws) return;
    const m = limitsMessage(this.limits, this.told);
    if (m === null) return;
    try {
      this.ws.send(m);
      this.told = { ...this.limits };
    } catch {
      /* not open yet: the open event tries again */
    }
  }

  start(): void {
    this.stopped = false;
    this.connect();
    const tick = () => {
      this.emitStats();
      this.statsTimer = this.deps.timers.set(tick, 1000);
    };
    this.statsTimer = this.deps.timers.set(tick, 1000);
  }

  destroy(): void {
    this.stopped = true;
    this.gen++;
    for (const t of [this.timer, this.statsTimer, this.firstTimer]) if (t !== null) this.deps.timers.clear(t);
    this.timer = this.statsTimer = this.firstTimer = null;
    this.closeSocket();
    this.patch({ phase: 'idle', playing: false });
  }

  private patch(p: Partial<PlayerState>): void {
    this.st = { ...this.st, ...p };
    this.ev.state(this.st);
  }

  private closeSocket(): void {
    const ws = this.ws;
    this.ws = null;
    if (!ws) return;
    ws.onopen = ws.onmessage = ws.onerror = null;
    ws.onclose = null;
    try {
      ws.close();
    } catch {
      /* already closed */
    }
  }

  private connect(): void {
    const gen = ++this.gen;
    this.framesThisSocket = 0;
    this.pending = null;
    this.decodeErrors = 0;
    this.told = { ...noLimits };
    this.patch({ phase: 'connecting', attempt: this.retries });
    let ws: SocketLike;
    try {
      ws = this.deps.open(this.deps.url());
    } catch (e) {
      this.down(gen, e instanceof Error ? e.message : String(e));
      return;
    }
    this.ws = ws;
    ws.binaryType = 'arraybuffer';
    ws.onopen = () => this.tell(gen);
    ws.onmessage = (m) => this.onMessage(gen, m.data);
    ws.onclose = (c) => this.down(gen, c.reason || `socket closed (${c.code})`);
    ws.onerror = () => {
      /* onclose follows */
    };
    this.firstTimer = this.deps.timers.set(() => {
      this.firstTimer = null;
      if (gen === this.gen && this.framesThisSocket === 0) this.down(gen, 'no picture arrived');
    }, FIRST_FRAME_TIMEOUT_MS);
  }

  /** The socket ended (or never came up). */
  private down(gen: number, why: string): void {
    if (gen !== this.gen || this.stopped) return;
    this.gen++;
    if (this.firstTimer !== null) this.deps.timers.clear(this.firstTimer);
    this.firstTimer = null;
    const worked = this.framesThisSocket > 0;
    this.closeSocket();
    this.patch({ playing: false, error: why });
    const giveUp = !this.everPlayed || (!worked && this.retries >= MAX_RETRIES);
    void this.deps.checkSession().then((s) => {
      if (this.stopped) return;
      if (s === 'login' || s === 'setup') {
        this.stopped = true;
        this.patch({ phase: 'idle' });
        this.ev.loggedOut?.();
        return;
      }
      // An unreachable device (restarting) is waited for; it says nothing about this mode.
      if (giveUp && s !== 'unreachable') {
        this.stopped = true;
        this.patch({ phase: 'idle' });
        this.ev.failed(why);
        return;
      }
      if (worked) this.retries = 0;
      const delay = BACKOFF_MS[Math.min(this.retries, BACKOFF_MS.length - 1)];
      this.retries++;
      this.patch({ phase: 'backoff', reason: 'closed', attempt: this.retries });
      this.timer = this.deps.timers.set(() => {
        this.timer = null;
        if (!this.stopped) this.connect();
      }, delay);
    });
  }

  private send(gen: number, s: string): void {
    if (gen !== this.gen || !this.ws) return;
    try {
      this.ws.send(s);
    } catch {
      /* onclose follows */
    }
  }

  private onMessage(gen: number, data: unknown): void {
    if (gen !== this.gen) return;
    this.tell(gen); // a socket whose open event was missed
    if (typeof data === 'string') {
      this.onText(data);
      return;
    }
    if (!(data instanceof ArrayBuffer)) return;
    const h = parseHeader(data);
    if (!h) return;
    this.last = { width: h.width, height: h.height, dropped: h.dropped };
    if (h.kind === KIND_KEEPALIVE) {
      this.send(gen, ackMessage(h.seq));
      return;
    }
    if (h.kind !== KIND_FRAME) return;
    if (this.decoding) {
      // Only the newest waits: the one it replaces is acked as done with.
      if (this.pending && this.pending.gen === gen) {
        this.send(gen, ackMessage(this.pending.h.seq));
        this.droppedHere++;
      }
      this.pending = { gen, data, h };
      return;
    }
    this.decode(gen, data, h);
  }

  private decodeNext(): void {
    const p = this.pending;
    this.pending = null;
    if (p && p.gen === this.gen) this.decode(p.gen, p.data, p.h);
  }

  private decode(gen: number, data: ArrayBuffer, h: FrameHeader): void {
    this.decoding = true;
    const bytes = data.byteLength - h.headerLen;
    const t0 = this.deps.now();
    const blob = new Blob([new Uint8Array(data, h.headerLen)], { type: 'image/jpeg' });
    this.deps.decode(blob).then(
      (bmp) => {
        this.decoding = false;
        if (gen !== this.gen) {
          bmp.close();
          return;
        }
        const t1 = this.deps.now();
        // Ack first: the server can send the next picture while this one is drawn.
        this.send(gen, ackMessage(h.seq));
        this.decodeErrors = 0;
        try {
          this.ev.draw(bmp);
        } finally {
          bmp.close();
        }
        this.win.add(t1, bytes, t1 - t0);
        this.framesThisSocket++;
        if (!this.st.playing || this.st.phase !== 'connected') {
          this.everPlayed = true;
          this.retries = 0;
          this.patch({ phase: 'connected', playing: true, reason: null, attempt: 0, error: null });
        }
        this.decodeNext();
      },
      () => {
        this.decoding = false;
        if (gen !== this.gen) return;
        // A broken picture must not stall the stream.
        this.send(gen, ackMessage(h.seq));
        if (++this.decodeErrors >= 5 && !this.everPlayed) {
          this.down(gen, 'this browser cannot decode the pictures');
          return;
        }
        this.decodeNext();
      },
    );
  }

  private onText(t: string): void {
    let j: Record<string, unknown>;
    try {
      j = JSON.parse(t);
    } catch {
      return;
    }
    if (j.type !== 'stats') return;
    const num = (v: unknown) => (typeof v === 'number' && Number.isFinite(v) ? v : null);
    this.server = {
      ackRttMs: num(j.ack_rtt_ms_median),
      captureToSentMs: num(j.capture_to_sent_ms_median),
      captureToSentMaxMs: num(j.capture_to_sent_ms_max),
      keepalives: num(j.keepalives),
      droppedCap: num(j.dropped_cap),
      capKbps: num(j.max_kbps),
      droppedBackpressure: num(j.dropped_backpressure),
      transport: typeof j.transport === 'string' ? j.transport : null,
    };
    // Too slow over the tunnel: H.264 adapts its rate to the link, this mode cannot.
    const r = this.win.read(this.deps.now());
    const why = this.guard.update({ ...this.server, fps: r.fps, kbps: r.kbps });
    if (why && !this.stopped) {
      this.stopped = true;
      this.gen++;
      this.closeSocket();
      this.patch({ phase: 'idle', playing: false });
      this.ev.failed(why);
    }
  }

  private emitStats(): void {
    if (!this.ev.stats) return;
    const r = this.win.read(this.deps.now());
    this.ev.stats({
      ...emptyMjpegStats,
      ...r,
      ...this.server,
      droppedHere: this.droppedHere,
      width: this.last?.width || null,
      height: this.last?.height || null,
      dropped: this.last?.dropped ?? null,
    });
  }
}

/** The real browser: WebSocket, createImageBitmap, same-origin URL. */
export function browserDeps(checkSession: () => Promise<string>): Deps {
  return {
    open: (url) => openMjpeg(url),
    decode: (b) => createImageBitmap(b),
    now: () => performance.now(),
    timers: realTimers,
    checkSession,
    url: () => `${location.protocol === 'https:' ? 'wss' : 'ws'}://${location.host}/api/video/mjpeg`,
  };
}
