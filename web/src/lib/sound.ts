// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Ahmet OZER

// Target sound in the page (docs/audio.md). The device sends Opus in the video's PeerConnection
// (H.264 mode) or in a small audio-only PeerConnection ("Lowest latency" mode, which has no
// PeerConnection of its own). Sound is off until the user turns it on (autoplay rules need a tap
// anyway); the choice and the volume are remembered per browser. The device only captures while
// some page has sound on (`POST /api/webrtc/session/{id}/audio`).

import { writable, type Readable } from 'svelte/store';
import { request } from './link';
import type { MicTarget } from './mic';

export interface SoundPref {
  on: boolean;
  /** 0..1 */
  volume: number;
}

export const SOUND_KEY = 'unkvm.sound';
export const defaultSound: SoundPref = { on: false, volume: 1 };

export interface StorageLike {
  getItem(k: string): string | null;
  setItem(k: string, v: string): void;
}

export function loadSound(s: StorageLike | null): SoundPref {
  try {
    const j = JSON.parse(s?.getItem(SOUND_KEY) ?? 'null') as Partial<SoundPref> | null;
    if (!j || typeof j !== 'object') return { ...defaultSound };
    const v = typeof j.volume === 'number' && Number.isFinite(j.volume) ? Math.min(1, Math.max(0, j.volume)) : 1;
    return { on: j.on === true, volume: v };
  } catch {
    return { ...defaultSound };
  }
}

export function saveSound(s: StorageLike | null, p: SoundPref): void {
  try {
    s?.setItem(SOUND_KEY, JSON.stringify(p));
  } catch {
    /* not remembered */
  }
}

/** `GET /api/audio`. */
export interface AudioStatus {
  enabled: boolean;
  state: 'off' | 'idle' | 'no_device' | 'starting' | 'running' | 'error';
  device?: string | null;
  card?: string | null;
  error?: string | null;
  listeners?: number;
  kbps?: number;
  peak_dbfs?: number | null;
  bitrate_kbps?: number;
}

export async function fetchAudioStatus(req: typeof request = request): Promise<AudioStatus | null> {
  try {
    const r = await req('/api/audio', { credentials: 'same-origin', cache: 'no-store' });
    if (!r.ok) return null;
    return (await r.json()) as AudioStatus;
  } catch {
    return null;
  }
}

/**
 * Ask for stereo in the offer's Opus `a=fmtp` (browsers offer mono reception by default, RFC 7587
 * `stereo=0`), so the device's stereo stream is played as stereo.
 */
export function addStereo(sdp: string): string {
  const m = /a=rtpmap:(\d+) opus\/48000\/2/i.exec(sdp);
  if (!m) return sdp;
  const pt = m[1];
  const re = new RegExp(`(a=fmtp:${pt} )([^\\r\\n]*)`);
  if (re.test(sdp)) {
    return sdp.replace(re, (_all, head: string, params: string) => {
      const p = params.split(';').filter((x) => !/^\s*(sprop-)?stereo=/.test(x));
      p.push('stereo=1', 'sprop-stereo=1');
      return head + p.filter((x) => x.trim() !== '').join(';');
    });
  }
  return sdp.replace(m[0], `${m[0]}\r\na=fmtp:${pt} stereo=1;sprop-stereo=1`);
}

/** What the page's sound does now. */
export type Playback = 'off' | 'waiting' | 'playing' | 'blocked';

export interface SoundState {
  pref: SoundPref;
  status: AudioStatus | null;
  playback: Playback;
  /** The browser lets the page set the volume (iOS does not: the device's buttons do). */
  volumeSettable: boolean;
}

export interface SoundView {
  icon: 'on' | 'off' | 'none' | 'blocked';
  /** Short, for the button's label and tooltip. */
  title: string;
  /** One sentence for the Settings panel. */
  detail: string;
  /** The device has a source and sound can be turned on. */
  usable: boolean;
  /** The detail only repeats what the switch shows: the Settings panel leaves the line out. */
  plain?: boolean;
}

/** The speaker button and the panel's text, from the state. */
export function soundView(s: SoundState): SoundView {
  const st = s.status;
  if (st && (!st.enabled || st.state === 'off')) {
    return { icon: 'none', title: 'Sound is off on the device', detail: 'Sound is turned off in the device settings (audio.enabled = false).', usable: false };
  }
  if (st && st.state === 'no_device') {
    return {
      icon: 'none',
      title: 'No audio source',
      detail: `The device has no audio source: ${st.error ?? 'no sound card found'}. An HDMI capture dongle with audio provides one.`,
      usable: false,
    };
  }
  if (!s.pref.on) return { icon: 'off', title: 'Sound off', detail: 'Sound is off. Turn it on to hear the target computer.', usable: true, plain: true };
  if (s.playback === 'blocked') {
    return { icon: 'blocked', title: 'Tap to start sound', detail: 'The browser did not start the sound by itself; tap the speaker button.', usable: true };
  }
  if (st && st.state === 'error') {
    return { icon: 'on', title: 'Sound on (device problem)', detail: `Sound is on, but the device reports a problem: ${st.error ?? 'unknown'}. It keeps retrying.`, usable: true };
  }
  if (s.playback === 'playing') return { icon: 'on', title: 'Sound on', detail: 'Sound is on.', usable: true, plain: true };
  return { icon: 'on', title: 'Sound on (connecting)', detail: 'Sound is on; waiting for the audio stream.', usable: true };
}

/** Whether `el.volume` can be changed (iOS ignores it and always plays at full volume). */
export function canSetVolume(el: { volume: number }): boolean {
  try {
    const before = el.volume;
    el.volume = 0.5;
    const ok = Math.abs(el.volume - 0.5) < 0.01;
    el.volume = before;
    return ok;
  } catch {
    return false;
  }
}

/** The part of an `<audio>` element this module uses. */
export interface AudioElementLike {
  srcObject: MediaProvider | null;
  muted: boolean;
  volume: number;
  play(): Promise<void>;
  pause(): void;
  addEventListener(type: 'playing' | 'pause' | 'emptied', fn: () => void): void;
}

export interface OutputDeps {
  el: AudioElementLike;
  storage: StorageLike | null;
  /** New MediaStream of one track (injected: tests have no MediaStream). */
  stream(t: MediaStreamTrack): MediaProvider;
}

/**
 * The page's sound output: one audio element fed with the current audio track (from whichever
 * PeerConnection carries it), on/off and volume, and the user's choice remembered.
 */
export class SoundOutput {
  private st: SoundState;
  private store;
  readonly state: Readable<SoundState>;
  private track: MediaStreamTrack | null = null;
  /** Called when the wish to hear changes (the session tells the device). */
  onWant: ((on: boolean) => void) | null = null;

  constructor(private d: OutputDeps) {
    this.st = { pref: loadSound(d.storage), status: null, playback: 'off', volumeSettable: canSetVolume(d.el) };
    this.store = writable(this.st);
    this.state = { subscribe: this.store.subscribe };
    d.el.muted = true;
    d.el.volume = this.st.pref.volume;
    d.el.addEventListener('playing', () => this.patch({ playback: this.st.pref.on ? 'playing' : 'off' }));
  }

  get current(): SoundState {
    return this.st;
  }

  /** Sound wanted (the user's choice and a usable source). */
  get wanted(): boolean {
    return this.st.pref.on;
  }

  private patch(p: Partial<SoundState>): void {
    this.st = { ...this.st, ...p };
    this.store.set(this.st);
  }

  setStatus(s: AudioStatus | null): void {
    this.patch({ status: s });
  }

  /** The audio track of a new connection, or null when it went away. */
  setTrack(t: MediaStreamTrack | null): void {
    if (t === this.track) return;
    this.track = t;
    this.d.el.srcObject = t ? this.d.stream(t) : null;
    if (t && this.st.pref.on) this.play();
    else if (!t && this.st.pref.on) this.patch({ playback: 'waiting' });
  }

  /** Turn sound on or off. Call from the click handler: play() needs the user's gesture. */
  setOn(on: boolean): void {
    const pref = { ...this.st.pref, on };
    saveSound(this.d.storage, pref);
    this.patch({ pref, playback: on ? 'waiting' : 'off' });
    if (on) this.play();
    else {
      this.d.el.muted = true;
      this.d.el.pause();
    }
    this.onWant?.(on);
  }

  toggle(): void {
    this.setOn(!this.st.pref.on);
  }

  /** The speaker button: starts a blocked playback (inside the tap), else toggles. */
  press(): void {
    if (this.st.pref.on && this.st.playback === 'blocked') this.play();
    else this.toggle();
  }

  setVolume(v: number): void {
    const volume = Math.min(1, Math.max(0, v));
    const pref = { ...this.st.pref, volume };
    saveSound(this.d.storage, pref);
    this.d.el.volume = volume;
    this.patch({ pref });
  }

  private play(): void {
    this.d.el.muted = false;
    if (!this.track) {
      this.patch({ playback: 'waiting' });
      return;
    }
    let p: Promise<void> | undefined;
    try {
      p = this.d.el.play();
    } catch {
      this.patch({ playback: 'blocked' });
      return;
    }
    void p?.then(
      () => {
        if (this.st.pref.on) this.patch({ playback: 'playing' });
      },
      (e: unknown) => {
        // NotAllowedError: autoplay rules (a remembered "on" after a reload, before any tap).
        const name = e instanceof Error || e instanceof DOMException ? e.name : '';
        if (name !== 'AbortError' && this.st.pref.on) this.patch({ playback: 'blocked' });
      },
    );
  }
}

/** Tell the device whether this session wants sound. */
export function postSound(sessionId: string, on: boolean, req: typeof request = request): Promise<boolean> {
  return req(`/api/webrtc/session/${sessionId}/audio`, {
    method: 'POST',
    credentials: 'same-origin',
    headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify({ on }),
  })
    .then((r) => r.ok)
    .catch(() => false);
}

/** Lowest delay where the browser offers a knob (Chrome, Firefox: jitterBufferTarget; older Chrome: playoutDelayHint). */
export function lowDelay(rx: RTCRtpReceiver): void {
  try {
    const r = rx as unknown as { jitterBufferTarget?: number | null; playoutDelayHint?: number };
    if ('jitterBufferTarget' in r) r.jitterBufferTarget = 0;
    else if ('playoutDelayHint' in r) r.playoutDelayHint = 0;
  } catch {
    /* ignore */
  }
}

export interface AudioLinkDeps {
  pc(): RTCPeerConnection;
  req: typeof request;
  clientId: string;
  track(t: MediaStreamTrack | null): void;
  /** The page wants the target's sound (else the connection is only for the microphone). */
  soundWanted?(): boolean;
  /** The page's microphone, sent on this connection (its transceiver is then sendrecv). */
  mic?: { attach(t: MicTarget): void; detach(sessionId: string): void };
  setTimer(fn: () => void, ms: number): unknown;
  clearTimer(t: unknown): void;
}

/**
 * Sound and microphone for the "Lowest latency" mode: an audio-only PeerConnection to the same
 * offer endpoint (over the remote tunnel's `api` channel too). Runs only while sound or the
 * microphone is on; reconnects with a growing pause when the connection fails.
 */
export class AudioLink {
  private pc: RTCPeerConnection | null = null;
  private session: string | null = null;
  private timer: unknown = null;
  private gen = 0;
  private failures = 0;
  private running = false;

  constructor(private d: AudioLinkDeps) {}

  start(): void {
    if (this.running) return;
    this.running = true;
    void this.connect();
  }

  stop(): void {
    this.running = false;
    this.teardown();
  }

  /** The page's sound was turned on or off while the connection runs. */
  setSound(on: boolean): void {
    if (this.session) void postSound(this.session, on, this.d.req);
  }

  private teardown(): void {
    this.gen++;
    if (this.timer !== null) this.d.clearTimer(this.timer);
    this.timer = null;
    const id = this.session;
    this.session = null;
    if (id) this.d.mic?.detach(id);
    if (id) void this.d.req(`/api/webrtc/session/${id}`, { method: 'DELETE', credentials: 'same-origin', keepalive: true }).catch(() => {});
    const pc = this.pc;
    this.pc = null;
    if (pc) {
      pc.ontrack = null;
      pc.oniceconnectionstatechange = null;
      pc.close();
    }
    this.d.track(null);
  }

  private retry(): void {
    if (!this.running) return;
    this.teardown();
    const ms = Math.min(30_000, 1000 * 2 ** Math.min(this.failures, 5));
    this.failures++;
    this.timer = this.d.setTimer(() => {
      this.timer = null;
      void this.connect();
    }, ms);
  }

  private async connect(): Promise<void> {
    const gen = ++this.gen;
    try {
      const pc = this.d.pc();
      this.pc = pc;
      const tr = pc.addTransceiver('audio', { direction: this.d.mic ? 'sendrecv' : 'recvonly' });
      pc.ontrack = (e) => {
        if (gen !== this.gen) return;
        lowDelay(e.receiver);
        this.d.track(e.track);
      };
      pc.oniceconnectionstatechange = () => {
        if (gen !== this.gen) return;
        const s = pc.iceConnectionState;
        if (s === 'connected' || s === 'completed') this.failures = 0;
        if (s === 'failed' || s === 'disconnected') this.retry();
      };
      const offer = await pc.createOffer();
      await pc.setLocalDescription({ type: 'offer', sdp: addStereo(offer.sdp ?? '') });
      const r = await this.d.req('/api/webrtc/offer', {
        method: 'POST',
        credentials: 'same-origin',
        headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify({ type: 'offer', sdp: pc.localDescription?.sdp, client_id: this.d.clientId }),
      });
      if (gen !== this.gen) return;
      if (!r.ok) throw new Error(`offer ${r.status}`);
      const a = (await r.json()) as { sdp: string; session_id: string };
      if (gen !== this.gen) return;
      this.session = a.session_id;
      await pc.setRemoteDescription({ type: 'answer', sdp: a.sdp });
      if (this.d.soundWanted?.() ?? true) await postSound(a.session_id, true, this.d.req);
      if (gen === this.gen && this.d.mic && tr) this.d.mic.attach({ sender: tr.sender, sessionId: a.session_id });
    } catch {
      if (gen === this.gen) this.retry();
    }
  }
}
