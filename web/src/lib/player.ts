// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Ahmet OZER

// WebRTC video player: one receive-only video track (H.264 or VP8) into a <video> element, and the target's sound
// (Opus) in the same PeerConnection, handed to the page's sound output (sound.ts).
// Signalling is one POST ; reconnection policy
// lives in reconnect.ts.

import { Reconnector, realTimers, type DownReason, type Phase, type Timers } from './reconnect';
import type { Reporter } from './report';
import { newClientId, offerBody, offerFailure } from './signalling';
import { computeStats, emptyStats, sampleOf, stallReport, type Sample, type VideoStats } from './stats';
import { Watchdog, watchdogDefaults, type Stall, type WatchdogOptions } from './watchdog';
import { request } from './link';
import { addStereo, lowDelay as lowDelayAny, postSound } from './sound';
import type { MicTarget } from './mic';

export interface PlayerState {
  phase: Phase;
  reason: DownReason | null;
  attempt: number;
  /** Frames are being shown. */
  playing: boolean;
  /** Last signalling error text, if any. */
  error: string | null;
  /** Connected without a picture: what the watchdog is doing (watchdog.ts). H.264 only. */
  stall?: Stall;
  /** Re-offers made without a picture. */
  stallAttempts?: number;
}

export interface PlayerEvents {
  state(s: PlayerState): void;
  stats?(s: VideoStats): void;
  /** The server said 401: the session is gone. */
  loggedOut?(): void;
  /** Sends a line to the device log (report.ts). */
  report?: Reporter;
}

export interface PlayerOptions {
  timers?: Timers;
  watchdog?: WatchdogOptions;
  /** Sound: the audio track goes to `track`; the device is told whether `wanted()`. */
  sound?: { wanted(): boolean; track(t: MediaStreamTrack | null): void };
  /** The page's microphone: sent on the audio transceiver (then `sendrecv`), see mic.ts. */
  mic?: { attach(t: MicTarget): void; detach(sessionId: string): void };
}

/** H.264 packetization-mode=1, Baseline or Constrained Baseline: what the hardware encoder sends. */
export function isServerH264(c: { mimeType: string; sdpFmtpLine?: string }): boolean {
  if (c.mimeType.toLowerCase() !== 'video/h264') return false;
  const f = c.sdpFmtpLine ?? '';
  return /packetization-mode=1/.test(f) && /profile-level-id=42(00|e0)/i.test(f);
}

/** VP8: what the software encoder sends. */
export function isServerVp8(c: { mimeType: string }): boolean {
  return c.mimeType.toLowerCase() === 'video/vp8';
}

/**
 * The browser's codec list reordered for the offer: the server's H.264 profiles, then VP8, then
 * the rest (RTX etc. must stay). The server answers both and sends whichever its encoder makes
 * (hardware H.264 when the device has one, else VP8).
 */
export function serverCodecsFirst<T extends { mimeType: string; sdpFmtpLine?: string }>(caps: T[]): T[] {
  const h264 = caps.filter(isServerH264);
  const vp8 = caps.filter(isServerVp8);
  return [...h264, ...vp8, ...caps.filter((c) => !h264.includes(c) && !vp8.includes(c))];
}

/** One id per page load: the server replaces a login's earlier session only when the id matches. */
/** This page's id in the offers; the server lists it per session. */
export const clientId = newClientId();

class SignallingError extends Error {
  constructor(msg: string, readonly status: number, readonly fatal = false) {
    super(msg);
  }
}

export class Player {
  private pc: RTCPeerConnection | null = null;
  private sessionId: string | null = null;
  private generation = 0;
  private statsTimer: ReturnType<typeof setInterval> | null = null;
  private prevSample: Sample | null = null;
  private st: PlayerState = { phase: 'idle', reason: null, attempt: 0, playing: false, error: null };
  private rc: Reconnector;
  private wd: Watchdog;
  /** Session ids whose "playing" the server has been told. */
  private told = new Set<string>();
  private onVideo = {
    playing: () => {
      this.patch({ playing: true });
      this.wd.playing();
      this.tellPlaying();
    },
    emptied: () => {
      this.patch({ playing: false });
      this.wd.notPlaying();
    },
  };

  private sound: PlayerOptions['sound'];
  private mic: PlayerOptions['mic'];

  constructor(
    private video: HTMLVideoElement,
    private ev: PlayerEvents,
    opts: PlayerOptions = {},
  ) {
    this.sound = opts.sound;
    this.mic = opts.mic;
    video.muted = true;
    video.playsInline = true;
    video.autoplay = true;
    video.addEventListener('playing', this.onVideo.playing);
    video.addEventListener('emptied', this.onVideo.emptied);
    const timers = opts.timers ?? realTimers;
    this.wd = new Watchdog(
      {
        report: (step, serious) => void this.report(step, serious),
        nudge: () => this.nudge(),
        reoffer: () => this.rc.down('no-video'),
        change: (s) => this.patch({ stall: s.stall, stallAttempts: s.attempts }),
      },
      timers,
      opts.watchdog ?? watchdogDefaults,
    );
    this.rc = new Reconnector(
      {
        start: () => void this.connect(),
        teardown: () => this.close(),
        change: (phase, reason, attempt) => {
          this.patch({ phase, reason, attempt, playing: phase === 'connected' ? this.st.playing : false });
          if (phase === 'connected' && !this.st.playing) this.wd.connected();
          else if (phase !== 'connected') this.wd.disconnected();
        },
      },
      timers,
    );
    document.addEventListener('visibilitychange', this.onVisible);
    window.addEventListener('online', this.onOnline);
    window.addEventListener('pagehide', this.onHide);
  }

  get state(): PlayerState {
    return this.st;
  }

  start(): void {
    this.rc.start();
    this.statsTimer = setInterval(() => void this.pollStats(), 1000);
  }

  destroy(): void {
    this.wd.stop();
    this.rc.stop();
    if (this.statsTimer) clearInterval(this.statsTimer);
    this.statsTimer = null;
    document.removeEventListener('visibilitychange', this.onVisible);
    window.removeEventListener('online', this.onOnline);
    window.removeEventListener('pagehide', this.onHide);
    this.video.removeEventListener('playing', this.onVideo.playing);
    this.video.removeEventListener('emptied', this.onVideo.emptied);
  }

  private patch(p: Partial<PlayerState>): void {
    this.st = { ...this.st, ...p };
    this.ev.state(this.st);
  }

  /** The user tapped "Tap to start video": play() inside the gesture, which iOS requires. */
  userStart(): void {
    this.tryPlay();
    this.wd.userStarted();
    this.ev.report?.('video', 'user tapped to start the video');
  }

  /** Sound turned on or off: tell the device (it sends audio only while some page wants it). */
  setSound(on: boolean): void {
    if (this.sessionId) void postSound(this.sessionId, on);
  }

  /** The user pressed Retry after the page gave up. */
  retry(): void {
    this.wd.retry();
  }

  /** play(), noting a refusal that needs a user gesture (iOS Low Power Mode, autoplay settings). */
  private tryPlay(): void {
    let p: Promise<void> | undefined;
    try {
      p = this.video.play();
    } catch (e) {
      this.wd.playRejected(e instanceof Error ? e.name : '');
      return;
    }
    // AbortError (a new srcObject replaced the old one) is harmless.
    void p?.catch((e: unknown) => this.wd.playRejected(e instanceof Error || e instanceof DOMException ? e.name : ''));
  }

  /** Watchdog step 1: play again, re-attach the stream, ask the device for a keyframe. */
  private nudge(): void {
    const track = this.pc?.getReceivers().find((r) => r.track?.kind === 'video')?.track;
    if (track) this.video.srcObject = new MediaStream([track]);
    this.tryPlay();
    const id = this.sessionId;
    if (id) void request(`/api/webrtc/session/${id}/keyframe`, { method: 'POST', credentials: 'same-origin' }).catch(() => {});
  }

  /** Tell the device that this session's video plays (its log shows time to first picture). */
  private tellPlaying(): void {
    const id = this.sessionId;
    if (!id || this.told.has(id)) return;
    this.told.add(id);
    void request(`/api/webrtc/session/${id}/playing`, { method: 'POST', credentials: 'same-origin' }).catch(() => {});
  }

  /** Watchdog report: the browser's statistics for the device log. */
  private async report(step: string, serious: boolean): Promise<void> {
    if (!this.ev.report) return;
    let stats = null;
    try {
      stats = this.pc ? sampleOf(await this.pc.getStats(), 0).stats : null;
    } catch {
      /* closed meanwhile */
    }
    const id = this.sessionId ? ` session ${this.sessionId.slice(0, 8)}` : '';
    this.ev.report(serious ? 'video-stall' : 'video', stallReport(`${step}${id}`, stats, this.video, document.visibilityState));
  }

  private onVisible = (): void => {
    if (document.visibilityState !== 'visible') {
      this.wd.setVisible(false);
      return;
    }
    if (this.rc.phase === 'connected' && this.pc && this.pc.connectionState !== 'connected') {
      this.rc.down('stale');
    }
    this.rc.nudge();
    this.tryPlay();
    this.wd.setVisible(true);
  };

  private onOnline = (): void => this.rc.nudge();

  private onHide = (): void => {
    // Free the server's session now rather than after its idle timeout.
    this.deleteSession();
  };

  private async connect(): Promise<void> {
    const gen = ++this.generation;
    try {
      const pc = new RTCPeerConnection({ iceServers: [] });
      this.pc = pc;
      this.prevSample = null;
      const tr = pc.addTransceiver('video', { direction: 'recvonly' });
      this.preferServerCodecs(tr);
      this.lowDelay(tr.receiver);
      // Sound rides along (the device sends only while the page has sound on). With a microphone
      // the transceiver is sendrecv from the start, without a track: turning the microphone on is
      // a replaceTrack, not a renegotiation.
      const atr = this.sound || this.mic ? pc.addTransceiver('audio', { direction: this.mic ? 'sendrecv' : 'recvonly' }) : null;
      pc.ontrack = (e) => {
        if (gen !== this.generation) return;
        if (e.track.kind === 'audio') {
          lowDelayAny(e.receiver);
          this.sound?.track(e.track);
          return;
        }
        this.lowDelay(e.receiver);
        this.video.srcObject = new MediaStream([e.track]);
        this.tryPlay();
      };
      const onIce = () => {
        if (gen !== this.generation) return;
        switch (pc.iceConnectionState) {
          case 'connected':
          case 'completed':
            this.rc.up();
            break;
          case 'disconnected':
            this.rc.down('ice-disconnected');
            break;
          case 'failed':
            this.rc.down('ice-failed');
            break;
        }
      };
      pc.oniceconnectionstatechange = onIce;
      const offer = await pc.createOffer();
      await pc.setLocalDescription({ type: 'offer', sdp: addStereo(offer.sdp ?? '') });
      const answer = await this.postOffer(pc.localDescription!);
      if (gen !== this.generation) return;
      this.sessionId = answer.session_id;
      await pc.setRemoteDescription({ type: 'answer', sdp: answer.sdp });
      this.patch({ error: null });
      if (this.sound?.wanted()) void postSound(answer.session_id, true);
      if (atr && this.mic) this.mic.attach({ sender: atr.sender, sessionId: answer.session_id });
    } catch (e) {
      if (gen !== this.generation) return;
      if (e instanceof SignallingError && e.status === 401) {
        this.rc.stop();
        this.ev.loggedOut?.();
        return;
      }
      if (e instanceof SignallingError && e.fatal) {
        // Session limit: retrying would only hammer the server. Stop, show why, wait for a reload.
        this.rc.stop();
        this.patch({ error: e.message });
        return;
      }
      this.patch({ error: e instanceof Error ? e.message : String(e) });
      this.rc.down('signalling');
    }
  }

  private async postOffer(d: RTCSessionDescription): Promise<{ sdp: string; session_id: string }> {
    let r: Response;
    try {
      r = await request('/api/webrtc/offer', {
        method: 'POST',
        credentials: 'same-origin',
        headers: { 'Content-Type': 'application/json' },
        body: offerBody(d, clientId),
      });
    } catch {
      throw new SignallingError('Cannot reach the device.', 0);
    }
    if (!r.ok) {
      const j = (await r.json().catch(() => ({}))) as { error?: string };
      const f = offerFailure(r.status, j.error);
      throw new SignallingError(f.message, r.status, f.fatal);
    }
    return r.json();
  }

  private preferServerCodecs(tr: RTCRtpTransceiver): void {
    try {
      const caps = RTCRtpReceiver.getCapabilities('video')?.codecs;
      if (!caps || !tr.setCodecPreferences) return;
      if (!caps.some(isServerH264) && !caps.some(isServerVp8)) return;
      tr.setCodecPreferences(serverCodecsFirst(caps));
    } catch {
      /* the server drops other codecs from the answer anyway */
    }
  }

  /**
   * Lowest delay where the browser offers a knob (Chrome 124+, Firefox 115+; not Safari).
   * The server also asks for at most `webrtc.playout_delay_max_ms` with the
   * playout-delay RTP header extension, for browsers that negotiate it.
   */
  private lowDelay(rx: RTCRtpReceiver): void {
    try {
      if ('jitterBufferTarget' in rx) (rx as RTCRtpReceiver & { jitterBufferTarget: number | null }).jitterBufferTarget = 0;
    } catch {
      /* ignore */
    }
  }

  private deleteSession(): void {
    const id = this.sessionId;
    this.sessionId = null;
    if (id) this.mic?.detach(id);
    if (id) void request(`/api/webrtc/session/${id}`, { method: 'DELETE', credentials: 'same-origin', keepalive: true }).catch(() => {});
  }

  private close(): void {
    this.generation++;
    this.deleteSession();
    const pc = this.pc;
    this.pc = null;
    if (pc) {
      pc.oniceconnectionstatechange = null;
      pc.ontrack = null;
      pc.close();
    }
    this.video.srcObject = null;
    this.sound?.track(null);
    this.patch({ playing: false });
    this.ev.stats?.({ ...emptyStats });
  }

  private async pollStats(): Promise<void> {
    const pc = this.pc;
    if (!pc || this.rc.phase !== 'connected' || !this.ev.stats) return;
    try {
      const cur = sampleOf(await pc.getStats(), performance.now());
      this.ev.stats(computeStats(this.prevSample, cur));
      this.prevSample = cur;
    } catch {
      /* closed meanwhile */
    }
  }
}
