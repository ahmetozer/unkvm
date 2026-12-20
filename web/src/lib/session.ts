// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Ahmet OZER

// Glue: one player and one control socket for a view, exposed as stores.

import { writable, derived, type Readable } from 'svelte/store';
import { probeSession } from './api';
import { ControlClient, type ControlState, type Signal } from './control';
import { Player, clientId, type PlayerState } from './player';
import { serverReporter } from './report';
import { emptyStats, type VideoStats } from './stats';
import { loadLimits, saveLimits, type MjpegLimits } from './mjpegcap';
import { MjpegPlayer, browserDeps, emptyMjpegStats, type BitmapLike, type MjpegStats } from './mjpeg';
import { ModeController, type ModeState, type VideoMode } from './videomode';
import { openCamera, request, tunnelled } from './link';
import { AudioLink, SoundOutput, fetchAudioStatus, soundView, type SoundState, type SoundView } from './sound';
import { MicInput, fetchMicStatus, micView, type MicDsp, type MicState, type MicView } from './mic';
import { backgroundTimers } from './workertimer';
import {
  CameraInput,
  cameraView,
  fetchCameraStatus,
  videoEncoder,
  type CameraPrefs,
  type CameraState,
  type CameraStats,
  type CameraView,
} from './camera';

/** Buttons a message can carry: start playback (needs a tap), retry, switch to MJPEG. */
export type ScreenAction = 'start' | 'retry' | 'mjpeg';

export type Screen =
  | { kind: 'playing' }
  | { kind: 'message'; title: string; detail: string; busy: boolean; actions?: ScreenAction[] };

/** The corner hint over a still picture, or null. `stillS` is the server's `still_s`. */
export function stillHint(stillS: number | undefined, playing: boolean): string | null {
  if (!playing || !stillS || stillS < 10) return null;
  const t = stillS < 120 ? `${stillS} s` : stillS < 7200 ? `${Math.floor(stillS / 60)} min` : `${Math.floor(stillS / 3600)} h`;
  return `Picture has not changed for ${t} — the target may be asleep`;
}

/**
 * What to put over the remote screen, from the control state and the player state.
 * `mjpegAvailable`: the "Lowest latency" mode can be offered when H.264 shows nothing.
 * `mjpegActive`: that mode is playing, so the H.264 encoder's state does not matter here.
 */
export function describeScreen(p: PlayerState, c: ControlState, mjpegAvailable = false, mjpegActive = false): Screen {
  const sig = c.video?.signal;
  if (c.open && sig && sig !== 'ok') {
    const m = ({
      no_cable: ['No cable', 'The target is not connected to the capture input.'],
      no_device: ['No capture device', 'The video capture hardware was not found.'],
      lost: ['No signal', 'The target is off, asleep, or not sending video.'],
      unstable: ['Unstable signal', 'The video signal keeps dropping. Check the cable.'],
    } as Partial<Record<Signal, string[]>>)[sig];
    if (m) return { kind: 'message', title: m[0], detail: m[1], busy: false };
  }
  const encErr = c.open && !mjpegActive ? c.video?.encoder_error : undefined;
  if (encErr) {
    return {
      kind: 'message',
      title: 'Video encoder failed to start',
      detail: `${encErr}. The device keeps retrying; the device log has the details.`,
      busy: true,
    };
  }
  if (p.stall === 'blocked') {
    return {
      kind: 'message',
      title: 'Tap to start video',
      detail: 'The browser did not start the video by itself (for example in Low Power Mode).',
      busy: false,
      actions: ['start'],
    };
  }
  if (p.stall === 'failed') {
    const n = p.stallAttempts ?? 0;
    return {
      kind: 'message',
      title: 'No picture from the video stream',
      detail:
        `Connected, but this browser has shown no picture after ${n} attempt${n === 1 ? '' : 's'}. The device log has the details.` +
        (mjpegAvailable ? ' "Lowest latency" sends plain JPEG pictures instead of H.264/VP8 video and may work here.' : ''),
      busy: false,
      actions: mjpegAvailable ? ['retry', 'mjpeg'] : ['retry'],
    };
  }
  if (p.phase === 'connected' && p.playing) return { kind: 'playing' };
  if (p.phase === 'connected' && p.stall === 'recovering') {
    return {
      kind: 'message',
      title: 'Waiting for video',
      detail: `No picture yet; asking the device again (attempt ${(p.stallAttempts ?? 0) + 1}).`,
      busy: true,
    };
  }
  if (p.phase === 'connected') return { kind: 'message', title: 'Waiting for video', detail: '', busy: true };
  if (p.reason === 'no-video' && (p.phase === 'backoff' || p.phase === 'connecting')) {
    return { kind: 'message', title: 'Waiting for video', detail: 'No picture yet; reconnecting the video.', busy: true };
  }
  if (p.phase === 'backoff' || (p.phase === 'connecting' && p.attempt > 0)) {
    if (!c.open && c.rttMs === null && p.reason !== 'ice-failed' && p.reason !== 'timeout') {
      return { kind: 'message', title: 'Reconnecting', detail: 'Lost contact with the device.', busy: true };
    }
    if (c.open && (p.reason === 'ice-failed' || p.reason === 'timeout' || p.reason === 'ice-disconnected')) {
      return {
        kind: 'message',
        title: 'Cannot reach the device for video',
        detail:
          'The page loads, but video packets are not getting through. Likely a firewall or network blocking UDP (default port 8090) between this browser and the device. A VPN or a different network may help. Retrying.' +
          (mjpegAvailable ? ' "Lowest latency" sends its pictures over the connection the page already uses and may work here.' : ''),
        busy: true,
        ...(mjpegAvailable ? { actions: ['mjpeg' as ScreenAction] } : {}),
      };
    }
    const err = p.error ? ` ${p.error}` : '';
    return { kind: 'message', title: 'Reconnecting', detail: `Video connection lost.${err}`, busy: true };
  }
  if (p.phase === 'idle' && p.error) return { kind: 'message', title: 'Video not started', detail: p.error, busy: false };
  if (p.phase === 'idle') return { kind: 'message', title: 'Video stopped', detail: '', busy: false };
  return { kind: 'message', title: 'Connecting', detail: '', busy: true };
}

export interface VideoSession {
  control: ControlClient;
  playerState: Readable<PlayerState>;
  stats: Readable<VideoStats>;
  /** Figures of the "Lowest latency" mode while it runs. */
  mjpegStats: Readable<MjpegStats>;
  mode: Readable<ModeState>;
  /** Reached through the remote tunnel ("Lowest latency" then uses the tunnel's data channel). */
  remote: boolean;
  setMode(m: VideoMode): void;
  /** This viewer's caps for the "Lowest latency" mode (remembered in this browser). */
  mjpegLimits: Readable<MjpegLimits>;
  setMjpegLimits(l: MjpegLimits): void;
  dismissNotice(): void;
  /** A button on the video message was pressed (see `ScreenAction`). */
  act(a: ScreenAction): void;
  screen: Readable<Screen>;
  /** The target's sound: state, and the speaker button's view of it. */
  sound: Readable<SoundState & { view: SoundView }>;
  /** Turn sound on or off (call from a click: starting playback needs the gesture). */
  toggleSound(): void;
  /** The page's microphone towards the target: state, and the button's view of it. */
  mic: Readable<MicState & { view: MicView; echoHint: boolean }>;
  /** Change a browser voice-processing switch of the microphone (remembered; applied live). */
  setMicDsp(k: keyof MicDsp, v: boolean): void;
  /** Turn the microphone on (asks for permission) or off. */
  toggleMic(): void;
  /** The page's camera towards the target (a USB webcam it sees): state, and the button's view of it. */
  camera: Readable<CameraState & { view: CameraView }>;
  cameraStats: Readable<CameraStats>;
  /** Turn the camera on (asks for permission) or off. */
  toggleCamera(): void;
  setCameraPrefs(p: Partial<CameraPrefs>): void;
  /** Ask the device for the camera status now (Settings polls while open). */
  refreshCamera(): void;
  setVolume(v: number): void;
  destroy(): void;
}

/** Whether the server offers MJPEG passthrough (`mjpeg.available` in the settings). */
export async function fetchMjpegAvailable(): Promise<boolean> {
  try {
    const r = await request('/api/video/settings', { credentials: 'same-origin', cache: 'no-store' });
    if (!r.ok) return false;
    const j = (await r.json()) as { mjpeg?: { available?: boolean } };
    return j.mjpeg?.available === true;
  } catch {
    return false;
  }
}

/** Draw a decoded picture on the canvas, at its own size (CSS letterboxes it like the video). */
export function drawBitmap(canvas: HTMLCanvasElement, b: BitmapLike): void {
  if (canvas.width !== b.width || canvas.height !== b.height) {
    canvas.width = b.width;
    canvas.height = b.height;
  }
  canvas.getContext('2d')?.drawImage(b as unknown as CanvasImageSource, 0, 0);
}

function storage(): Storage | null {
  try {
    return window.localStorage;
  } catch {
    return null;
  }
}

export function createVideoSession(video: HTMLVideoElement, canvas: HTMLCanvasElement, onLoggedOut: () => void): VideoSession {
  const idle: PlayerState = { phase: 'idle', reason: null, attempt: 0, playing: false, error: null };
  const playerState = writable<PlayerState>({ ...idle, phase: 'connecting' });
  const stats = writable<VideoStats>({ ...emptyStats });
  const mjpegStats = writable<MjpegStats>({ ...emptyMjpegStats });
  const control = new ControlClient({ checkSession: probeSession, onLoggedOut });
  const remote = tunnelled();
  const reset = () => {
    stats.set({ ...emptyStats });
    mjpegStats.set({ ...emptyMjpegStats });
    canvas.width = 0;
    canvas.height = 0;
  };
  const mode = writable<ModeState>({ pref: 'h264', active: 'h264', available: null, notice: null });
  const report = serverReporter();
  const limits = writable<MjpegLimits>(loadLimits(storage()));
  let current: MjpegLimits = loadLimits(storage());
  let h264: Player | null = null;
  let mjpeg: MjpegPlayer | null = null;
  // The sound output: a hidden <audio> element fed by whichever connection carries the audio.
  const audioEl = document.createElement('audio');
  audioEl.hidden = true;
  audioEl.setAttribute('playsinline', '');
  document.body.appendChild(audioEl);
  const out = new SoundOutput({ el: audioEl, storage: storage(), stream: (t) => new MediaStream([t]) });
  const media = typeof navigator !== 'undefined' ? navigator.mediaDevices : undefined;
  const micIn = new MicInput({ storage: storage(), getUserMedia: media?.getUserMedia ? (c) => media.getUserMedia(c) : undefined });
  // "Lowest latency" has no PeerConnection: its sound and the microphone go over an audio-only one
  // while either is on.
  let audioLink: AudioLink | null = null;
  let mjpegActive = false;
  const syncAudioLink = () => {
    const want = mjpegActive && (out.wanted || micIn.wanted);
    if (want && !audioLink) {
      audioLink = new AudioLink({
        pc: () => new RTCPeerConnection({ iceServers: [] }),
        req: request,
        clientId: `${clientId}-audio`,
        track: (t) => out.setTrack(t),
        soundWanted: () => out.wanted,
        mic: micIn,
        setTimer: (fn, ms) => setTimeout(fn, ms),
        clearTimer: (t) => clearTimeout(t as ReturnType<typeof setTimeout>),
      });
      audioLink.start();
    } else if (!want && audioLink) {
      audioLink.stop();
      audioLink = null;
    }
  };
  out.onWant = (on) => {
    h264?.setSound(on);
    audioLink?.setSound(on);
    syncAudioLink();
  };
  micIn.onWant = () => syncAudioLink();
  // The camera has its own socket (WebSocket direct, the tunnel's `camera` channel remote).
  const camIn = new CameraInput({
    getUserMedia: media?.getUserMedia ? (c) => media.getUserMedia(c) : undefined,
    enumerateDevices: media?.enumerateDevices ? () => media.enumerateDevices() : undefined,
    open: () => openCamera(`${location.protocol === 'https:' ? 'wss' : 'ws'}://${location.host}/api/camera/stream`),
    makeEncoder: (st) => videoEncoder(st),
    now: () => performance.now(),
    clock: () => Math.floor(performance.timeOrigin + performance.now()),
    // Worker timers: the frame pacing keeps its rate while this tab is in the background.
    ...backgroundTimers(),
    storage: storage(),
    permission: async () => {
      try {
        const p = await navigator.permissions?.query({ name: 'camera' as PermissionName });
        return p ? p.state : 'unknown';
      } catch {
        return 'unknown'; // a browser that cannot be asked about the camera
      }
    },
  });
  // Read-only debugging and test hook (a headless test reads `stats`).
  Object.defineProperty(window, '__unkvmCamera', { value: camIn, writable: false, configurable: true });
  const refreshCamera = () => void fetchCameraStatus().then((s) => camIn.setStatus(s));
  const refreshAudio = () => {
    void fetchAudioStatus().then((s) => out.setStatus(s));
    void fetchMicStatus().then((s) => micIn.setStatus(s));
    refreshCamera();
  };
  refreshAudio();
  const audioTimer = setInterval(() => {
    if (document.visibilityState === 'visible') refreshAudio();
  }, 5000);
  const sound = derived(out.state, (s) => ({ ...s, view: soundView(s) }));
  const mic = derived([micIn.state, out.state], ([s, snd]) => ({ ...s, view: micView(s), echoHint: s.phase === 'live' && snd.pref.on }));
  const camera = derived(camIn.state, (s) => ({ ...s, view: cameraView(s) }));
  const mc = new ModeController({
    storage: storage(),
    change: (s) => mode.set(s),
    startH264() {
      reset();
      const p = new Player(
        video,
        {
          state: (s) => playerState.set(s),
          stats: (s) => stats.set(s),
          loggedOut: onLoggedOut,
          report,
        },
        { sound: { wanted: () => out.wanted, track: (t) => out.setTrack(t) }, mic: micIn },
      );
      h264 = p;
      p.start();
      return {
        stop: () => {
          p.destroy();
          if (h264 === p) h264 = null;
        },
      };
    },
    startMjpeg(fail) {
      reset();
      mjpegActive = true;
      syncAudioLink();
      const p = new MjpegPlayer(
        {
          state: (s) => playerState.set(s),
          stats: (s) => mjpegStats.set(s),
          draw: (b) => drawBitmap(canvas, b),
          loggedOut: onLoggedOut,
          failed: fail,
        },
        browserDeps(probeSession),
      );
      p.setLimits(current);
      mjpeg = p;
      p.start();
      return {
        stop: () => {
          p.destroy();
          if (mjpeg === p) mjpeg = null;
          mjpegActive = false;
          syncAudioLink();
        },
      };
    },
  });
  const screen = derived([playerState, control.state, mode], ([p, c, m]) => describeScreen(p, c, m.available === true, m.active === 'mjpeg'));
  const nudge = () => {
    if (document.visibilityState === 'visible') control.nudge();
  };
  document.addEventListener('visibilitychange', nudge);
  window.addEventListener('online', nudge);
  control.start();
  mc.start();
  // Over the tunnel the MJPEG mode uses the tunnel's `mjpeg` data channel (docs/remote.md).
  void fetchMjpegAvailable().then((a) => mc.setAvailable(a));
  return {
    control, playerState, stats, mjpegStats, screen, remote, sound,
    toggleSound: () => out.press(),
    mic,
    setMicDsp: (k, v) => micIn.setDsp(k, v),
    toggleMic: () => {
      micIn.toggle();
      // The status says right away whether there is a destination.
      void fetchMicStatus().then((s) => micIn.setStatus(s));
    },
    camera,
    cameraStats: camIn.statsStore,
    toggleCamera: () => {
      camIn.toggle();
      refreshCamera();
    },
    setCameraPrefs: (p) => camIn.setPrefs(p),
    refreshCamera,
    setVolume: (v) => out.setVolume(v),
    mode: { subscribe: mode.subscribe },
    setMode: (m) => mc.choose(m),
    mjpegLimits: { subscribe: limits.subscribe },
    setMjpegLimits(l) {
      current = { ...l };
      limits.set(current);
      saveLimits(storage(), current);
      mjpeg?.setLimits(current);
    },
    dismissNotice: () => mc.dismissNotice(),
    act(a) {
      if (a === 'start') h264?.userStart();
      else if (a === 'retry') h264?.retry();
      else if (a === 'mjpeg') {
        report('video', 'user switched to the MJPEG mode after no H.264 picture');
        mc.choose('mjpeg');
      }
    },
    destroy() {
      clearInterval(audioTimer);
      void micIn.setOn(false);
      void camIn.setOn(false);
      if ((window as { __unkvmCamera?: unknown }).__unkvmCamera === camIn) delete (window as { __unkvmCamera?: unknown }).__unkvmCamera;
      audioLink?.stop();
      audioLink = null;
      out.setTrack(null);
      audioEl.remove();
      document.removeEventListener('visibilitychange', nudge);
      window.removeEventListener('online', nudge);
      mc.stop();
      control.stop();
    },
  };
}
