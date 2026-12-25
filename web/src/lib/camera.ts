// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Ahmet OZER

// The viewer's camera towards the target (docs/camera.md): the browser's camera becomes a USB webcam
// the target computer sees (this device's USB gadget, or the USB helper's). The page grabs pictures from
// the camera track, scales them to exactly the size the target asked for, and sends them as JPEG over
// the camera socket (a WebSocket when direct, the tunnel's `camera` data channel when remote). It never
// queues: a new picture is taken only when fewer than WINDOW are unacked, the socket's buffer is small
// and the frame interval has passed, so a slow link means fewer pictures, never old ones.
// Off by default and not remembered: every page load starts with the camera off. The device, the
// resolution asked of the browser, the frame-rate cap and the quality are remembered in this browser.

import { writable, type Readable, type Writable } from 'svelte/store';
import { request } from './link';
import type { CameraSocket } from './remote/camerachannel';
import type { StorageLike } from './mjpegcap';

/** `GET /api/camera`. */
export interface CameraStatus {
  source: 'local' | 'helper' | 'off';
  why: string;
  /** The device has somewhere to put the camera's pictures now. */
  ready: boolean;
  reason?: string | null;
  holder?: string | null;
  frames?: number;
  ignored?: number;
  dropped?: number;
  drops?: { no_destination: number; link_backlog: number; invalid: number; too_large: number; wrong_size: number };
  link_backlog_bytes?: number | null;
  host?: {
    streaming: boolean;
    width: number | null;
    height: number | null;
    fps: number | null;
    frames_sent: number;
    repeats: number;
    placeholder: number;
    latency_ms_p50: number | null;
    latency_ms_max: number | null;
    state: string;
    error: string | null;
  } | null;
  sizes?: [number, number][];
  max_bytes?: number;
}

export async function fetchCameraStatus(req: typeof request = request): Promise<CameraStatus | null> {
  try {
    const r = await req('/api/camera', { credentials: 'same-origin', cache: 'no-store' });
    if (!r.ok) return null;
    return (await r.json()) as CameraStatus;
  } catch {
    return null;
  }
}

/** The device's `{"type":"state"}` message: what the target does with the camera now. */
export interface HostCamera {
  ready: boolean;
  reason: string | null;
  /** The target has the camera open now. */
  streaming: boolean;
  /** The exact size the target asked for (other sizes are dropped). */
  width: number | null;
  height: number | null;
  fps: number | null;
  max_bytes: number;
}

export type CameraPhase = 'off' | 'asking' | 'live' | 'denied' | 'error' | 'taken';
export type CameraRes = '640x480' | '1280x720';
export type CameraQuality = 'low' | 'medium' | 'high';

export interface CameraPrefs {
  /** Browser camera (deviceId), '' for the default one. */
  deviceId: string;
  /** Only what is asked of the browser; the size sent always follows the target. */
  res: CameraRes;
  /** Frames per second at most. */
  fps: number;
  quality: CameraQuality;
}

export const RES_CHOICES: CameraRes[] = ['640x480', '1280x720'];
export const FPS_CHOICES = [5, 10, 15, 30];
export const QUALITY: Record<CameraQuality, number> = { low: 0.5, medium: 0.7, high: 0.85 };
export const QUALITY_LABEL: Record<CameraQuality, string> = { low: 'Low', medium: 'Medium', high: 'High' };
export const DEFAULT_PREFS: CameraPrefs = { deviceId: '', res: '1280x720', fps: 15, quality: 'medium' };
export const PREFS_KEY = 'unkvm.camera';

/** Unacked frames at most. */
export const WINDOW = 2;
/** No new picture while the socket holds this much. */
export const MAX_BUFFERED = 256 * 1024;
/** A too-large picture lowers the quality by this much, not below MIN_QUALITY. */
export const QUALITY_STEP = 0.1;
export const MIN_QUALITY = 0.3;
/** An ack this late is given up on (the window would otherwise stop the camera for good). */
export const ACK_TIMEOUT_MS = 5000;
export const RECONNECT_MS = [1000, 2000, 5000] as const;
/** Frames unacked and nothing at all from the device for this long: the socket is dead even if
 * the browser has not noticed (a device that restarted, a Wi-Fi drop): it is reconnected. */
export const SILENT_MS = 4000;
/** Remembers that the camera is on, so a reloaded page resumes it. */
export const ON_KEY = 'unkvm.camera.on';
export const HEADER_BYTES = 24;

export function loadPrefs(s: StorageLike | null | undefined): CameraPrefs {
  try {
    const j = JSON.parse(s?.getItem(PREFS_KEY) ?? 'null') as Partial<CameraPrefs> | null;
    return clampPrefs(j && typeof j === 'object' ? j : {});
  } catch {
    return { ...DEFAULT_PREFS };
  }
}

export function savePrefs(s: StorageLike | null | undefined, p: CameraPrefs): void {
  try {
    s?.setItem(PREFS_KEY, JSON.stringify(p));
  } catch {
    /* not remembered */
  }
}

export function clampPrefs(p: Partial<CameraPrefs>): CameraPrefs {
  return {
    deviceId: typeof p.deviceId === 'string' ? p.deviceId : DEFAULT_PREFS.deviceId,
    res: RES_CHOICES.includes(p.res as CameraRes) ? (p.res as CameraRes) : DEFAULT_PREFS.res,
    fps: FPS_CHOICES.includes(p.fps as number) ? (p.fps as number) : DEFAULT_PREFS.fps,
    quality: p.quality && p.quality in QUALITY ? p.quality : DEFAULT_PREFS.quality,
  };
}

/** What getUserMedia is asked for. */
export function cameraConstraints(p: CameraPrefs, withDevice = true): MediaStreamConstraints {
  const [w, h] = p.res.split('x').map(Number);
  const video: MediaTrackConstraints = { width: { ideal: w }, height: { ideal: h }, frameRate: { ideal: p.fps } };
  if (withDevice && p.deviceId) video.deviceId = { exact: p.deviceId };
  return { video, audio: false };
}

/** The 24-byte little-endian header of a frame (version 1, kind 1), then the JPEG. */
export function encodeFrameHeader(width: number, height: number, seq: number, captureMs: number): Uint8Array<ArrayBuffer> {
  const b = new Uint8Array(HEADER_BYTES);
  const d = new DataView(b.buffer);
  d.setUint8(0, 1);
  d.setUint8(1, 1);
  d.setUint16(2, width, true);
  d.setUint16(4, height, true);
  d.setUint16(6, 0, true);
  d.setUint32(8, seq >>> 0, true);
  d.setUint32(12, 0, true);
  const t = Math.max(0, Math.floor(captureMs));
  d.setUint32(16, t % 0x1_0000_0000, true);
  d.setUint32(20, Math.floor(t / 0x1_0000_0000), true);
  return b;
}

/** The part of a `sw`×`sh` picture that covers `w`×`h` (aspect kept, the excess cut, centred). */
export function coverCrop(sw: number, sh: number, w: number, h: number): { sx: number; sy: number; sw: number; sh: number } {
  const s = Math.max(w / sw, h / sh);
  const cw = Math.min(sw, w / s);
  const ch = Math.min(sh, h / s);
  return { sx: (sw - cw) / 2, sy: (sh - ch) / 2, sw: cw, sh: ch };
}

/** Takes the camera's current picture as a JPEG of exactly w×h; null when there is no picture yet. */
export interface FrameEncoder {
  encode(w: number, h: number, quality: number): Promise<Uint8Array<ArrayBuffer> | null>;
  close(): void;
}

/** The browser's encoder: a hidden <video> fed by the track, drawn into a canvas, `convertToBlob`/`toBlob`. */
export function videoEncoder(stream: MediaStream): FrameEncoder {
  const v = document.createElement('video');
  v.muted = true;
  v.playsInline = true;
  v.autoplay = true;
  // In the page (not display:none) so every browser keeps decoding it.
  v.style.cssText = 'position:fixed;left:0;top:0;width:2px;height:2px;opacity:0;pointer-events:none;';
  v.setAttribute('aria-hidden', 'true');
  v.srcObject = stream;
  document.body.appendChild(v);
  void v.play().catch(() => {});
  let canvas: OffscreenCanvas | HTMLCanvasElement | null = null;
  return {
    async encode(w, h, quality) {
      if (v.readyState < 2 || !v.videoWidth || !v.videoHeight) return null;
      if (!canvas || canvas.width !== w || canvas.height !== h) {
        canvas = typeof OffscreenCanvas === 'function' ? new OffscreenCanvas(w, h) : Object.assign(document.createElement('canvas'), { width: w, height: h });
      }
      const c = canvas;
      const ctx = c.getContext('2d') as OffscreenCanvasRenderingContext2D | CanvasRenderingContext2D | null;
      if (!ctx) return null;
      const r = coverCrop(v.videoWidth, v.videoHeight, w, h);
      ctx.drawImage(v, r.sx, r.sy, r.sw, r.sh, 0, 0, w, h);
      const blob =
        'convertToBlob' in c
          ? await c.convertToBlob({ type: 'image/jpeg', quality })
          : await new Promise<Blob | null>((res) => (c as HTMLCanvasElement).toBlob(res, 'image/jpeg', quality));
      return blob ? new Uint8Array(await blob.arrayBuffer()) : null;
    },
    close() {
      v.pause();
      v.srcObject = null;
      v.remove();
    },
  };
}

export interface CameraDevice {
  id: string;
  label: string;
}

export interface CameraState {
  phase: CameraPhase;
  status: CameraStatus | null;
  /** Why the browser gave no camera (phase `error`). */
  error: string | null;
  /** The device refused or ended the stream (not "taken"); shown with phase `off`. */
  refused: string | null;
  /** The device's latest state message on the open socket (null while not connected). */
  host: HostCamera | null;
  /** The camera socket is open. */
  connected: boolean;
  /** The browser's cameras (labels appear after permission). */
  devices: CameraDevice[];
  prefs: CameraPrefs;
  /** The camera was on when this page (or one before it) was left and the browser could not
   * say whether it may be turned on again without asking: one click resumes it. */
  resumable: boolean;
}

export interface CameraStats {
  /** Frames sent on this page since it loaded. */
  sent: number;
  acked: number;
  /** Encoded pictures larger than the device takes, not sent. */
  tooLarge: number;
  /** Acks given up on (ACK_TIMEOUT_MS). */
  lostAcks: number;
  /** Sockets given up on as silent ({@link SILENT_MS}) and reconnected. */
  silentReconnects: number;
  /** Frames sent in the last second. */
  fps: number;
  lastBytes: number | null;
  encodeMs: number | null;
  encodeAvgMs: number | null;
  /** Median ack round trip of the last ~30 frames. */
  rttMs: number | null;
  /** JPEG quality used now (lowered after too-large pictures). */
  quality: number;
  unacked: number;
  hostStreaming: boolean;
  hostWidth: number | null;
  hostHeight: number | null;
  hostFps: number | null;
}

export const emptyCameraStats: CameraStats = {
  sent: 0, acked: 0, tooLarge: 0, lostAcks: 0, silentReconnects: 0, fps: 0, lastBytes: null, encodeMs: null, encodeAvgMs: null, rttMs: null,
  quality: QUALITY.medium, unacked: 0, hostStreaming: false, hostWidth: null, hostHeight: null, hostFps: null,
};

export interface CameraView {
  icon: 'off' | 'asking' | 'live' | 'denied' | 'none';
  title: string;
  detail: string;
  /** The button toggles (else it explains). */
  usable: boolean;
  /** The detail only repeats what the switch shows: the Settings panel leaves the line out. */
  plain?: boolean;
}

/** The camera button's and the panel's text (short). */
export function cameraView(s: CameraState): CameraView {
  const st = s.status;
  if (s.phase === 'off') {
    if (st && st.source === 'off') return { icon: 'none', title: 'No camera on the target', detail: st.why, usable: false };
    if (st && !st.ready) return { icon: 'none', title: 'Camera: no destination', detail: st.reason ?? 'not available', usable: false };
    if (s.refused) return { icon: 'off', title: 'Camera stopped', detail: s.refused, usable: true };
    if (s.resumable) return { icon: 'off', title: 'Camera off (was on)', detail: 'It was on before the page reloaded: click to turn it on again.', usable: true };
    return { icon: 'off', title: 'Camera off', detail: '', usable: true, plain: true };
  }
  if (s.phase === 'asking') return { icon: 'asking', title: 'Camera: asking for permission', detail: 'Waiting for the browser.', usable: true };
  if (s.phase === 'denied') return { icon: 'denied', title: 'Camera blocked', detail: 'Allow the camera for this site in the browser.', usable: true };
  if (s.phase === 'error') return { icon: 'denied', title: 'No camera', detail: s.error ?? 'unknown error', usable: true };
  if (s.phase === 'taken') return { icon: 'denied', title: 'Camera taken by another page', detail: 'Turn it on to take it back.', usable: true };
  const h = s.host;
  if ((h && !h.ready) || (st && !st.ready)) {
    return { icon: 'live', title: 'Camera: no destination', detail: h?.reason ?? st?.reason ?? 'not available', usable: true };
  }
  if (!h) return { icon: 'live', title: 'Camera on', detail: 'Connecting.', usable: true };
  if (!h.streaming) return { icon: 'live', title: 'Camera on (target not using it)', detail: 'Nothing is sent until the target opens it.', usable: true };
  return { icon: 'live', title: 'Camera on', detail: `Target: ${h.width}×${h.height}${h.fps ? ` @ ${h.fps} fps` : ''}.`, usable: true, plain: true };
}

export interface CameraDeps {
  /** `navigator.mediaDevices.getUserMedia`; absent outside a secure context. */
  getUserMedia?: (c: MediaStreamConstraints) => Promise<MediaStream>;
  enumerateDevices?: () => Promise<MediaDeviceInfo[]>;
  /** The camera socket (`openCamera` with the stream URL). */
  open: () => CameraSocket;
  makeEncoder: (stream: MediaStream) => FrameEncoder;
  /** Monotonic ms (pacing, round trips). */
  now: () => number;
  /** ms since the Unix epoch (the frame's capture time). */
  clock: () => number;
  setTimer: (fn: () => void, ms: number) => unknown;
  clearTimer: (t: unknown) => void;
  storage?: StorageLike | null;
  /** The browser's camera permission without asking (`navigator.permissions`); `unknown`
   * where the browser cannot say. */
  permission?: () => Promise<'granted' | 'denied' | 'prompt' | 'unknown'>;
}

const OPEN = 1;

const median = (xs: number[]): number | null => {
  if (!xs.length) return null;
  const s = [...xs].sort((a, b) => a - b);
  const m = s.length >> 1;
  return s.length % 2 ? s[m] : (s[m - 1] + s[m]) / 2;
};

function errName(e: unknown): { name: string; msg: string } {
  if (e instanceof Error || (typeof DOMException !== 'undefined' && e instanceof DOMException)) return { name: e.name, msg: e.message };
  return { name: '', msg: String(e) };
}

/** The page's camera: permission, the track, the socket and the frame pump. */
export class CameraInput {
  private st: CameraState;
  private store: Writable<CameraState>;
  readonly state: Readable<CameraState>;
  private sts: CameraStats = { ...emptyCameraStats };
  private statsW = writable<CameraStats>(this.sts);
  readonly statsStore: Readable<CameraStats> = { subscribe: this.statsW.subscribe };

  private track: MediaStreamTrack | null = null;
  private stream: MediaStream | null = null;
  private enc: FrameEncoder | null = null;
  private ws: CameraSocket | null = null;
  private gen = 0;
  private seq = 0;
  private unacked = new Map<number, number>();
  private encoding = false;
  private lastCapture = -Infinity;
  private qLower = 0;
  private pumpTimer: unknown = null;
  private reconnectTimer: unknown = null;
  private tickTimer: unknown = null;
  private attempt = 0;
  private sentAt: number[] = [];
  private encodeMs: number[] = [];
  private rtts: number[] = [];
  /** When the device last sent anything on the socket. */
  private lastRx = 0;

  constructor(private d: CameraDeps) {
    this.st = { phase: 'off', status: null, error: null, refused: null, host: null, connected: false, devices: [], prefs: loadPrefs(d.storage), resumable: false };
    this.store = writable(this.st);
    this.state = { subscribe: this.store.subscribe };
    this.sts.quality = this.quality;
    this.statsW.set({ ...this.sts });
    void this.refreshDevices();
    void this.resume();
  }

  /** The camera was on when the last page went (a reload): on again when the browser already
   * allows it, else `resumable` (one click). */
  private async resume(): Promise<void> {
    let on = false;
    try {
      on = this.d.storage?.getItem(ON_KEY) === '1';
    } catch {
      on = false;
    }
    if (!on || !this.d.getUserMedia) return;
    const gen = this.gen;
    let perm: 'granted' | 'denied' | 'prompt' | 'unknown' = 'unknown';
    try {
      perm = this.d.permission ? await this.d.permission() : 'unknown';
    } catch {
      perm = 'unknown';
    }
    if (gen !== this.gen || this.st.phase !== 'off') return; // the user acted meanwhile
    if (perm === 'granted') void this.setOn(true);
    else if (perm === 'denied') this.remember(false);
    else this.patch({ resumable: true });
  }

  private remember(on: boolean): void {
    try {
      this.d.storage?.setItem(ON_KEY, on ? '1' : '0');
    } catch {
      /* not remembered */
    }
  }

  get current(): CameraState {
    return this.st;
  }

  /** The figures now (also `statsStore`). */
  get stats(): CameraStats {
    return this.sts;
  }

  /** The user wants the camera (asking or live). */
  get wanted(): boolean {
    return this.st.phase === 'asking' || this.st.phase === 'live';
  }

  get quality(): number {
    return Math.max(MIN_QUALITY, Math.round((QUALITY[this.st.prefs.quality] - this.qLower) * 100) / 100);
  }

  private patch(p: Partial<CameraState>): void {
    this.st = { ...this.st, ...p };
    this.store.set(this.st);
  }

  setStatus(s: CameraStatus | null): void {
    this.patch({ status: s });
  }

  toggle(): void {
    void this.setOn(!this.wanted);
  }

  async setOn(on: boolean): Promise<void> {
    const gen = ++this.gen;
    if (this.st.resumable) this.patch({ resumable: false });
    if (!on) {
      this.remember(false);
      this.release({ phase: 'off', error: null, refused: null }, true);
      return;
    }
    if (!this.d.getUserMedia) {
      this.patch({ phase: 'error', error: 'this page is not in a secure context (HTTPS) or the browser has no camera support', refused: null });
      return;
    }
    this.patch({ phase: 'asking', error: null, refused: null });
    if (!(await this.openTrack(gen))) return;
    this.remember(true);
    this.patch({ phase: 'live' });
    this.lastCapture = -Infinity;
    this.attempt = 0;
    this.connect();
    this.tick();
  }

  /** Change the remembered choices; a new device or resolution restarts the track while live. */
  setPrefs(p: Partial<CameraPrefs>): void {
    const old = this.st.prefs;
    const next = clampPrefs({ ...old, ...p });
    savePrefs(this.d.storage, next);
    this.patch({ prefs: next });
    if (next.quality !== old.quality) this.qLower = 0;
    this.updateStats();
    if (this.st.phase === 'live' && (next.deviceId !== old.deviceId || next.res !== old.res)) void this.restart();
    else this.pump();
  }

  /** The browser's cameras (call again after permission: labels appear then). */
  async refreshDevices(): Promise<void> {
    if (!this.d.enumerateDevices) return;
    try {
      const all = await this.d.enumerateDevices();
      const cams = all.filter((x) => x.kind === 'videoinput');
      this.patch({ devices: cams.map((x, i) => ({ id: x.deviceId, label: x.label || `Camera ${i + 1}` })) });
    } catch {
      /* keep the last list */
    }
  }

  private async restart(): Promise<void> {
    const gen = ++this.gen;
    if (await this.openTrack(gen)) this.pump();
  }

  private async getStream(): Promise<MediaStream> {
    const gum = this.d.getUserMedia!;
    const p = this.st.prefs;
    try {
      return await gum(cameraConstraints(p));
    } catch (e) {
      const { name } = errName(e);
      // The remembered camera is gone: any camera then.
      if (p.deviceId && (name === 'OverconstrainedError' || name === 'NotFoundError')) return gum(cameraConstraints(p, false));
      throw e;
    }
  }

  /** A new track and encoder (any old one is stopped first: some browsers open one camera once). */
  private async openTrack(gen: number): Promise<boolean> {
    this.dropTrack();
    let stream: MediaStream;
    try {
      stream = await this.getStream();
    } catch (e) {
      if (gen !== this.gen) return false;
      const { name, msg } = errName(e);
      if (name === 'NotAllowedError' || name === 'SecurityError') {
        this.remember(false);
        this.release({ phase: 'denied', error: null }, true);
      }
      else this.release({ phase: 'error', error: name === 'NotFoundError' ? 'this computer has no camera' : msg || name }, true);
      return false;
    }
    const t = stream.getVideoTracks()[0] ?? null;
    if (gen !== this.gen || !t) {
      for (const x of stream.getTracks()) x.stop();
      if (gen === this.gen) this.release({ phase: 'error', error: 'the browser gave no video track' }, true);
      return false;
    }
    this.track = t;
    this.stream = stream;
    this.enc = this.d.makeEncoder(stream);
    t.addEventListener?.('ended', () => {
      if (this.track === t) void this.setOn(false);
    });
    void this.refreshDevices();
    return true;
  }

  private dropTrack(): void {
    const s = this.stream;
    const t = this.track;
    this.stream = null;
    this.track = null;
    this.enc?.close();
    this.enc = null;
    if (s) for (const x of s.getTracks()) x.stop();
    else t?.stop();
  }

  private clear(t: unknown): null {
    if (t !== null) this.d.clearTimer(t);
    return null;
  }

  /** Everything off: track, socket (stop first when asked), timers; then `p`. */
  private release(p: Partial<CameraState>, sendStop: boolean): void {
    this.dropTrack();
    this.pumpTimer = this.clear(this.pumpTimer);
    this.reconnectTimer = this.clear(this.reconnectTimer);
    this.tickTimer = this.clear(this.tickTimer);
    const ws = this.ws;
    this.ws = null;
    if (ws) {
      if (sendStop && ws.readyState === OPEN) {
        try {
          ws.send(JSON.stringify({ stop: true }));
        } catch {
          /* closing */
        }
      }
      try {
        ws.close();
      } catch {
        /* closed */
      }
    }
    this.unacked.clear();
    this.sentAt = [];
    this.patch({ ...p, host: null, connected: false });
    this.updateStats();
  }

  private connect(): void {
    this.reconnectTimer = this.clear(this.reconnectTimer);
    this.seq = 0;
    this.unacked.clear();
    let ws: CameraSocket;
    try {
      ws = this.d.open();
    } catch {
      this.scheduleReconnect();
      return;
    }
    this.ws = ws;
    this.lastRx = this.d.now();
    ws.binaryType = 'arraybuffer';
    ws.onopen = () => {
      if (this.ws !== ws) return;
      this.lastRx = this.d.now();
      ws.send(JSON.stringify({ start: true }));
      this.patch({ connected: true });
    };
    ws.onmessage = (e) => {
      if (this.ws !== ws) return;
      this.lastRx = this.d.now();
      if (typeof e.data === 'string') this.onText(e.data);
    };
    ws.onclose = () => {
      if (this.ws === ws) this.lost();
    };
    ws.onerror = () => {};
  }

  /** The socket is gone (closed, or silent too long): reconnect while live. */
  private lost(): void {
    const ws = this.ws;
    this.ws = null;
    if (ws) {
      ws.onclose = null;
      try {
        ws.close();
      } catch {
        /* closed */
      }
    }
    this.unacked.clear();
    this.patch({ connected: false, host: null });
    this.updateStats();
    if (this.st.phase === 'live') this.scheduleReconnect();
  }

  private scheduleReconnect(): void {
    this.reconnectTimer = this.clear(this.reconnectTimer);
    const ms = RECONNECT_MS[Math.min(this.attempt, RECONNECT_MS.length - 1)];
    this.attempt++;
    this.reconnectTimer = this.d.setTimer(() => {
      this.reconnectTimer = null;
      if (this.st.phase === 'live' && !this.ws) this.connect();
    }, ms);
  }

  private onText(t: string): void {
    let m: { ack?: unknown; type?: string; reason?: string | null; code?: string; error?: string } & Partial<HostCamera>;
    try {
      m = JSON.parse(t);
    } catch {
      return;
    }
    if (typeof m.ack === 'number') {
      const at = this.unacked.get(m.ack);
      if (at !== undefined) {
        this.unacked.delete(m.ack);
        this.sts.acked++;
        this.rtts.push(this.d.now() - at);
        if (this.rtts.length > 30) this.rtts.shift();
      }
      this.updateStats();
      this.pump();
      return;
    }
    if (m.type === 'state') {
      const prev = this.st.host;
      const host: HostCamera = {
        ready: m.ready === true,
        reason: m.reason ?? null,
        streaming: m.streaming === true,
        width: typeof m.width === 'number' ? m.width : null,
        height: typeof m.height === 'number' ? m.height : null,
        fps: typeof m.fps === 'number' ? m.fps : null,
        max_bytes: typeof m.max_bytes === 'number' ? m.max_bytes : (this.st.status?.max_bytes ?? 0),
      };
      if (prev && (prev.width !== host.width || prev.height !== host.height)) this.qLower = 0;
      this.attempt = 0;
      this.patch({ host });
      this.updateStats();
      this.pump();
      return;
    }
    if (m.type === 'stopped') {
      this.gen++;
      if (m.reason === 'taken') this.release({ phase: 'taken', error: null, refused: null }, false);
      else this.release({ phase: 'off', error: null, refused: `ended by the device: ${m.reason ?? 'no reason'}` }, false);
      return;
    }
    if (m.type === 'error') {
      this.gen++;
      this.release({ phase: 'off', error: null, refused: m.code === 'login_required' ? 'login required' : (m.error ?? m.code ?? 'refused') }, false);
    }
  }

  /** Frames are sent only while the target streams, at its size. */
  private sendable(): { ws: CameraSocket; enc: FrameEncoder; w: number; h: number; host: HostCamera } | null {
    const ws = this.ws;
    const enc = this.enc;
    const h = this.st.host;
    if (this.st.phase !== 'live' || !ws || ws.readyState !== OPEN || !enc || !h || !h.ready || !h.streaming || !h.width || !h.height) return null;
    return { ws, enc, w: h.width, h: h.height, host: h };
  }

  private schedule(ms: number): void {
    this.pumpTimer = this.clear(this.pumpTimer);
    this.pumpTimer = this.d.setTimer(() => {
      this.pumpTimer = null;
      this.pump();
    }, Math.max(1, Math.ceil(ms)));
  }

  /** Take the next picture if the window, the buffer and the frame rate allow. */
  private pump(): void {
    this.pumpTimer = this.clear(this.pumpTimer);
    const s = this.sendable();
    if (!s || this.encoding) return;
    const now = this.d.now();
    for (const [seq, at] of this.unacked) {
      if (now - at >= ACK_TIMEOUT_MS) {
        this.unacked.delete(seq);
        this.sts.lostAcks++;
      }
    }
    if (this.unacked.size >= WINDOW) {
      // An ack pumps again; this only gives up on one that never comes.
      const oldest = Math.min(...this.unacked.values());
      this.schedule(oldest + ACK_TIMEOUT_MS - now);
      return;
    }
    if (s.ws.bufferedAmount >= MAX_BUFFERED) {
      this.schedule(50);
      return;
    }
    const hostFps = s.host.fps && s.host.fps > 0 ? s.host.fps : Infinity;
    const fps = Math.min(this.st.prefs.fps, hostFps);
    const wait = this.lastCapture + 1000 / fps - now;
    if (wait > 0) {
      this.schedule(wait);
      return;
    }
    void this.capture(s.ws, s.enc, s.w, s.h);
  }

  private async capture(ws: CameraSocket, enc: FrameEncoder, w: number, h: number): Promise<void> {
    this.encoding = true;
    const t0 = this.d.now();
    this.lastCapture = t0;
    const at = this.d.clock();
    const q = this.quality;
    let jpeg: Uint8Array<ArrayBuffer> | null = null;
    try {
      jpeg = await enc.encode(w, h, q);
    } catch {
      jpeg = null;
    }
    this.encoding = false;
    if (this.ws !== ws || this.enc !== enc || !jpeg) {
      this.pump();
      return;
    }
    const ms = this.d.now() - t0;
    this.sts.encodeMs = ms;
    this.encodeMs.push(ms);
    if (this.encodeMs.length > 30) this.encodeMs.shift();
    const host = this.st.host;
    if (!host || !host.streaming || host.width !== w || host.height !== h) {
      this.updateStats();
      this.pump();
      return;
    }
    const max = host.max_bytes || this.st.status?.max_bytes || 0;
    if (max > 0 && jpeg.length > max) {
      this.sts.tooLarge++;
      this.qLower = Math.min(this.qLower + QUALITY_STEP, QUALITY[this.st.prefs.quality] - MIN_QUALITY);
      this.updateStats();
      this.pump();
      return;
    }
    this.seq = (this.seq + 1) >>> 0 || 1;
    const msg = new Uint8Array(HEADER_BYTES + jpeg.length);
    msg.set(encodeFrameHeader(w, h, this.seq, at), 0);
    msg.set(jpeg, HEADER_BYTES);
    try {
      ws.send(msg);
    } catch {
      this.pump();
      return;
    }
    const now = this.d.now();
    this.unacked.set(this.seq, now);
    this.sts.sent++;
    this.sts.lastBytes = jpeg.length;
    this.sentAt.push(now);
    this.updateStats();
    this.pump();
  }

  /** Once a second while live: the fps figure falls when nothing is sent. */
  private tick(): void {
    this.tickTimer = this.clear(this.tickTimer);
    const ws = this.ws;
    if (ws && ws.readyState === OPEN && this.unacked.size > 0 && this.d.now() - this.lastRx >= SILENT_MS) {
      this.sts.silentReconnects++;
      this.lost();
    }
    this.updateStats();
    this.tickTimer = this.d.setTimer(() => {
      this.tickTimer = null;
      if (this.st.phase === 'live') this.tick();
    }, 1000);
  }

  private updateStats(): void {
    const now = this.d.now();
    this.sentAt = this.sentAt.filter((t) => now - t < 1000);
    const h = this.st.host;
    const avg = this.encodeMs.length ? this.encodeMs.reduce((a, b) => a + b, 0) / this.encodeMs.length : null;
    this.sts = {
      ...this.sts,
      fps: this.sentAt.length,
      encodeAvgMs: avg,
      rttMs: median(this.rtts),
      quality: this.quality,
      unacked: this.unacked.size,
      hostStreaming: h?.streaming ?? false,
      hostWidth: h?.width ?? null,
      hostHeight: h?.height ?? null,
      hostFps: h?.fps ?? null,
    };
    this.statsW.set(this.sts);
  }
}
