// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Ahmet OZER

// The viewer's microphone towards the target (docs/microphone.md). The page sends it as Opus on
// the audio transceiver it already has for the target's sound (created `sendrecv` with no track,
// so turning the microphone on or off is a `replaceTrack`, never a renegotiation). The device
// plays it into a USB microphone the target sees (its own USB gadget, or the USB helper's).
// Off by default and not remembered: every page load starts with the microphone off. The three
// browser voice-processing switches (echo cancellation, noise suppression, level control) are
// remembered per browser.

import { writable, type Readable } from 'svelte/store';
import { request } from './link';

/** `GET /api/mic`. */
export interface MicStatus {
  source: 'local' | 'helper' | 'off';
  why: string;
  /** The device has somewhere to play the microphone now. */
  ready: boolean;
  reason?: string | null;
  holder?: string | null;
  packets?: number;
  dropped?: number;
  /** Why packets of the holder were not played. */
  drops?: { no_destination: number; link_backlog: number; player_queue_full: number };
  playout?: {
    state: string;
    host_reading?: boolean;
    latency_ms_p50?: number | null;
    underruns?: number;
    concealed?: number;
    peak_dbfs?: number | null;
  } | null;
}

export async function fetchMicStatus(req: typeof request = request): Promise<MicStatus | null> {
  try {
    const r = await req('/api/mic', { credentials: 'same-origin', cache: 'no-store' });
    if (!r.ok) return null;
    return (await r.json()) as MicStatus;
  } catch {
    return null;
  }
}

/** What the page's microphone does. */
export type MicPhase = 'off' | 'asking' | 'live' | 'denied' | 'error';

/** The browser's voice processing on the microphone (Settings > Sound). */
export interface MicDsp {
  echoCancellation: boolean;
  noiseSuppression: boolean;
  autoGainControl: boolean;
}

/** Noise suppression is off: with the target's sound playing here, it pumps on the echo loop and mutes the voice. */
export const defaultDsp: MicDsp = { echoCancellation: true, noiseSuppression: false, autoGainControl: true };
export const MIC_DSP_KEY = 'unkvm.mic';
export const dspKeys: (keyof MicDsp)[] = ['echoCancellation', 'noiseSuppression', 'autoGainControl'];

export interface StorageLike {
  getItem(k: string): string | null;
  setItem(k: string, v: string): void;
}

export function loadDsp(s: StorageLike | null): MicDsp {
  const out = { ...defaultDsp };
  try {
    const j = JSON.parse(s?.getItem(MIC_DSP_KEY) ?? 'null') as Partial<MicDsp> | null;
    if (j && typeof j === 'object') for (const k of dspKeys) if (typeof j[k] === 'boolean') out[k] = j[k] as boolean;
  } catch {
    /* defaults */
  }
  return out;
}

export function saveDsp(s: StorageLike | null, d: MicDsp): void {
  try {
    s?.setItem(MIC_DSP_KEY, JSON.stringify(d));
  } catch {
    /* not remembered */
  }
}

/** The `getUserMedia` constraints for these settings (mono, no video). */
export function micConstraints(d: MicDsp): MediaStreamConstraints {
  return { audio: { ...d, channelCount: 1 }, video: false };
}

/** The part of the constraints `applyConstraints` changes on a live track. */
export function dspConstraints(d: MicDsp): MediaTrackConstraints {
  return { echoCancellation: d.echoCancellation, noiseSuppression: d.noiseSuppression, autoGainControl: d.autoGainControl };
}

/** The "target sound is on while the microphone is live" echo warning. */
export const ECHO_HINT = 'Use headphones, or mute sound, to avoid echo.';

export interface MicState {
  phase: MicPhase;
  /** The voice-processing settings (remembered in this browser). */
  dsp: MicDsp;
  /** What the browser really applies to the live track (`getSettings()`; it may ignore some). */
  effective: Partial<MicDsp> | null;
  status: MicStatus | null;
  /** Why the browser gave no microphone (phase `error`). */
  error: string | null;
  /** The device refused the microphone for this connection (it keeps the one holding it). */
  refused?: string | null;
}

export interface MicView {
  icon: 'off' | 'asking' | 'live' | 'denied' | 'none';
  title: string;
  detail: string;
  /** The button toggles (else it explains). */
  usable: boolean;
  /** The detail only repeats what the switch shows: the Settings panel leaves the line out. */
  plain?: boolean;
}

/** The microphone button's and the panel's text. */
export function micView(s: MicState): MicView {
  const st = s.status;
  const noDest = st !== null && !st.ready;
  if (s.phase === 'off') {
    if (st && st.source === 'off') {
      return { icon: 'none', title: 'No microphone on the target', detail: `The device has no microphone function for the target: ${st.why}.`, usable: false };
    }
    if (noDest) {
      return { icon: 'none', title: 'Microphone: no destination', detail: `The target's USB microphone is not available now: ${st?.reason ?? 'unknown'}.`, usable: false };
    }
    return { icon: 'off', title: 'Microphone off', detail: 'Microphone off. Turn it on to speak into the target computer through its USB microphone.', usable: true, plain: true };
  }
  if (s.phase === 'asking') return { icon: 'asking', title: 'Microphone: asking for permission', detail: 'Waiting for the browser\'s permission to use the microphone.', usable: true };
  if (s.phase === 'denied') {
    return {
      icon: 'denied',
      title: 'Microphone blocked',
      detail: 'The browser refused the microphone. Allow it for this site in the browser settings, then turn it on again.',
      usable: true,
    };
  }
  if (s.phase === 'error') return { icon: 'denied', title: 'No microphone', detail: `The browser gave no microphone: ${s.error ?? 'unknown error'}.`, usable: true };
  if (s.refused) {
    return { icon: 'none', title: 'Microphone on (not sent)', detail: `Your microphone is on, but the device does not take it on this connection: ${s.refused}.`, usable: true };
  }
  if (noDest) {
    return { icon: 'live', title: 'Microphone on (no destination)', detail: `Your microphone is on, but the target's USB microphone is not available: ${st?.reason ?? 'unknown'}.`, usable: true };
  }
  const reading = st?.playout?.host_reading === false ? ' The target is not recording from it right now.' : '';
  return { icon: 'live', title: 'Microphone on', detail: `Your microphone goes to the target computer.${reading}`, usable: true, plain: reading === '' };
}

/** What the device said to `postMic`: taken, or refused (409, why) or failed. */
export interface MicReply {
  ok: boolean;
  /** The device's reason when it refused (this connection cannot carry a microphone). */
  refused?: string;
}

/** Tell the device whether this session sends its microphone. */
export function postMic(sessionId: string, on: boolean, req: typeof request = request): Promise<MicReply> {
  return req(`/api/webrtc/session/${sessionId}/mic`, {
    method: 'POST',
    credentials: 'same-origin',
    headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify({ on }),
  })
    .then(async (r): Promise<MicReply> => {
      if (r.ok) return { ok: true };
      if (r.status === 409) {
        const j = (await r.json().catch(() => null)) as { error?: string } | null;
        return { ok: false, refused: j?.error ?? 'refused' };
      }
      return { ok: false };
    })
    .catch(() => ({ ok: false }));
}

/** The audio sender of the connection that carries the microphone now. */
export interface MicTarget {
  sender: Pick<RTCRtpSender, 'replaceTrack'>;
  sessionId: string;
}

export interface MicDeps {
  /** `navigator.mediaDevices.getUserMedia`; absent outside a secure context. */
  getUserMedia?: (c: MediaStreamConstraints) => Promise<MediaStream>;
  storage?: StorageLike | null;
  req?: typeof request;
}

/** Constraints with the default settings. */
export const MIC_CONSTRAINTS: MediaStreamConstraints = micConstraints(defaultDsp);

function readEffective(t: MediaStreamTrack): Partial<MicDsp> | null {
  const g = t.getSettings?.();
  if (!g) return null;
  const o: Partial<MicDsp> = {};
  for (const k of dspKeys) if (typeof g[k] === 'boolean') o[k] = g[k] as boolean;
  return o;
}

/** The page's microphone: permission, the track, and which connection sends it. */
export class MicInput {
  private st: MicState;
  private store;
  readonly state: Readable<MicState>;
  private track: MediaStreamTrack | null = null;
  private target: MicTarget | null = null;
  private gen = 0;
  /** Called when the wish changes (an audio-only connection may be needed). */
  onWant: ((on: boolean) => void) | null = null;

  constructor(private d: MicDeps) {
    this.st = { phase: 'off', dsp: loadDsp(d.storage ?? null), effective: null, status: null, error: null };
    this.store = writable(this.st);
    this.state = { subscribe: this.store.subscribe };
  }

  /** Change one voice-processing switch: remembered, and applied to the live track (or a clean restart of the capture). */
  setDsp(k: keyof MicDsp, v: boolean): void {
    const dsp = { ...this.st.dsp, [k]: v };
    saveDsp(this.d.storage ?? null, dsp);
    this.patch({ dsp });
    const t = this.track;
    if (!t) return;
    const gen = this.gen;
    const apply = t.applyConstraints ? t.applyConstraints(dspConstraints(dsp)) : Promise.reject(new Error('unsupported'));
    void Promise.resolve(apply).then(
      () => {
        if (this.track === t) this.patch({ effective: readEffective(t) });
      },
      () => void this.restart(gen),
    );
  }

  /** Capture again with the current settings; the sender gets the new track (no renegotiation). */
  private async restart(gen: number): Promise<void> {
    if (gen !== this.gen || !this.d.getUserMedia) return;
    const old = this.track;
    let stream: MediaStream;
    try {
      stream = await this.d.getUserMedia(micConstraints(this.st.dsp));
    } catch {
      return; // keep the old track as it is
    }
    const t = stream.getAudioTracks()[0] ?? null;
    if (gen !== this.gen || !t || this.track !== old) {
      for (const x of stream.getTracks()) x.stop();
      return;
    }
    this.adopt(t);
    old?.stop();
    this.send();
  }

  private adopt(t: MediaStreamTrack): void {
    this.track = t;
    t.addEventListener?.('ended', () => {
      if (this.track === t) void this.setOn(false);
    });
    this.patch({ effective: readEffective(t) });
  }

  get current(): MicState {
    return this.st;
  }

  /** The user wants the microphone (asking or live). */
  get wanted(): boolean {
    return this.st.phase === 'asking' || this.st.phase === 'live';
  }

  private patch(p: Partial<MicState>): void {
    this.st = { ...this.st, ...p };
    this.store.set(this.st);
  }

  setStatus(s: MicStatus | null): void {
    this.patch({ status: s });
  }

  toggle(): void {
    void this.setOn(!this.wanted);
  }

  async setOn(on: boolean): Promise<void> {
    const gen = ++this.gen;
    if (!on) {
      this.stopTrack();
      this.patch({ phase: 'off', error: null, refused: null });
      this.onWant?.(false);
      return;
    }
    if (!this.d.getUserMedia) {
      this.patch({ phase: 'error', error: 'this page is not in a secure context (HTTPS) or the browser has no microphone support' });
      return;
    }
    this.patch({ phase: 'asking', error: null });
    this.onWant?.(true);
    let stream: MediaStream;
    try {
      stream = await this.d.getUserMedia(micConstraints(this.st.dsp));
    } catch (e) {
      if (gen !== this.gen) return;
      const name = e instanceof Error || e instanceof DOMException ? e.name : '';
      const msg = e instanceof Error || e instanceof DOMException ? e.message : String(e);
      if (name === 'NotAllowedError' || name === 'SecurityError') this.patch({ phase: 'denied', error: null });
      else this.patch({ phase: 'error', error: name === 'NotFoundError' ? 'this computer has no microphone' : msg || name });
      this.onWant?.(false);
      return;
    }
    const t = stream.getAudioTracks()[0] ?? null;
    if (gen !== this.gen || !t) {
      for (const x of stream.getTracks()) x.stop();
      if (gen === this.gen) {
        this.patch({ phase: 'error', error: 'the browser gave no audio track' });
        this.onWant?.(false);
      }
      return;
    }
    this.adopt(t);
    this.patch({ phase: 'live' });
    this.send();
  }

  private stopTrack(): void {
    const t = this.track;
    this.track = null;
    this.patch({ effective: null });
    t?.stop();
    this.send();
  }

  /** Put the current track (or none) on the target's sender and tell the device. */
  private send(): void {
    const tg = this.target;
    if (!tg) return;
    const t = this.track;
    void Promise.resolve(tg.sender.replaceTrack(t))
      .catch(() => {})
      .then(() => postMic(tg.sessionId, t !== null, this.d.req ?? request))
      .then((r) => {
        if (this.target !== tg || this.track !== t) return;
        if (r.refused) this.patch({ refused: r.refused });
        else if (r.ok) this.patch({ refused: null });
      });
  }

  /** A connection with an audio sender is up: the microphone goes there from now on. */
  attach(t: MicTarget): void {
    this.target = t;
    if (this.track) this.send();
  }

  /** That connection is gone. */
  detach(sessionId: string): void {
    if (this.target?.sessionId === sessionId) this.target = null;
  }
}
