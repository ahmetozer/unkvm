// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Ahmet OZER

import { describe, expect, it } from 'vitest';
import {
  AudioLink,
  SOUND_KEY,
  SoundOutput,
  addStereo,
  canSetVolume,
  loadSound,
  saveSound,
  soundView,
  type AudioElementLike,
  type AudioStatus,
  type SoundState,
  type StorageLike,
} from './sound';

function mem(init: Record<string, string> = {}): StorageLike & { m: Record<string, string> } {
  const m = { ...init };
  return { m, getItem: (k) => m[k] ?? null, setItem: (k, v) => void (m[k] = v) };
}

describe('sound preference', () => {
  it('is off at full volume by default and survives a reload', () => {
    const s = mem();
    expect(loadSound(s)).toEqual({ on: false, volume: 1 });
    saveSound(s, { on: true, volume: 0.4 });
    expect(loadSound(s)).toEqual({ on: true, volume: 0.4 });
  });

  it('ignores junk', () => {
    expect(loadSound(mem({ [SOUND_KEY]: 'nope' }))).toEqual({ on: false, volume: 1 });
    expect(loadSound(mem({ [SOUND_KEY]: '{"on":"yes","volume":7}' }))).toEqual({ on: false, volume: 1 });
    expect(loadSound(null)).toEqual({ on: false, volume: 1 });
  });
});

describe('addStereo', () => {
  const offer = 'v=0\r\nm=audio 9 UDP/TLS/RTP/SAVPF 111 63\r\na=rtpmap:111 opus/48000/2\r\na=fmtp:111 minptime=10;useinbandfec=1\r\na=rtpmap:63 red/48000/2\r\n';

  it('asks for stereo in the Opus fmtp', () => {
    const s = addStereo(offer);
    expect(s).toContain('a=fmtp:111 minptime=10;useinbandfec=1;stereo=1;sprop-stereo=1\r\n');
    expect(addStereo(s)).toBe(s);
  });

  it('adds an fmtp line when there is none and leaves other SDP alone', () => {
    const s = addStereo('m=audio 9 X 109\r\na=rtpmap:109 opus/48000/2\r\n');
    expect(s).toBe('m=audio 9 X 109\r\na=rtpmap:109 opus/48000/2\r\na=fmtp:109 stereo=1;sprop-stereo=1\r\n');
    expect(addStereo('m=video 9 X 96\r\n')).toBe('m=video 9 X 96\r\n');
  });

  it('replaces stereo=0', () => {
    expect(addStereo('a=rtpmap:111 opus/48000/2\r\na=fmtp:111 stereo=0;useinbandfec=1\r\n')).toContain('a=fmtp:111 useinbandfec=1;stereo=1;sprop-stereo=1');
  });
});

const ok: AudioStatus = { enabled: true, state: 'idle', device: '/dev/snd/pcmC1D0c', card: 'card 1 "VZ632"' };

function view(p: Partial<SoundState>) {
  return soundView({ pref: { on: false, volume: 1 }, status: ok, playback: 'off', volumeSettable: true, ...p });
}

describe('soundView', () => {
  it('says why there is no sound', () => {
    expect(view({ status: { enabled: false, state: 'off' } })).toMatchObject({ icon: 'none', usable: false, title: 'Sound is off on the device' });
    const v = view({ status: { enabled: true, state: 'no_device', error: 'auto: no sound card' } });
    expect(v).toMatchObject({ icon: 'none', usable: false, title: 'No audio source' });
    expect(v.detail).toContain('auto: no sound card');
  });

  it('follows the choice and the playback', () => {
    expect(view({})).toMatchObject({ icon: 'off', usable: true, title: 'Sound off', plain: true });
    expect(view({ pref: { on: true, volume: 1 }, playback: 'blocked' }).plain).toBeFalsy();
    expect(view({ pref: { on: true, volume: 1 }, playback: 'waiting' })).toMatchObject({ icon: 'on', title: 'Sound on (connecting)' });
    expect(view({ pref: { on: true, volume: 1 }, playback: 'playing' })).toMatchObject({ icon: 'on', title: 'Sound on' });
    expect(view({ pref: { on: true, volume: 1 }, playback: 'blocked' })).toMatchObject({ icon: 'blocked', usable: true });
    expect(view({ pref: { on: true, volume: 1 }, playback: 'playing', status: { enabled: true, state: 'error', error: 'busy' } }).detail).toContain('busy');
    // Status not known yet: the button works.
    expect(view({ status: null })).toMatchObject({ icon: 'off', usable: true });
  });
});

class FakeEl implements AudioElementLike {
  srcObject: MediaProvider | null = null;
  muted = false;
  private v = 1;
  fixedVolume = false;
  plays = 0;
  playResult: () => Promise<void> = () => Promise.resolve();
  paused = 0;
  private fns: Record<string, (() => void)[]> = {};
  get volume() {
    return this.v;
  }
  set volume(x: number) {
    if (!this.fixedVolume) this.v = x;
  }
  play() {
    this.plays++;
    return this.playResult();
  }
  pause() {
    this.paused++;
  }
  addEventListener(t: string, fn: () => void) {
    (this.fns[t] ??= []).push(fn);
  }
  fire(t: string) {
    this.fns[t]?.forEach((f) => f());
  }
}

const track = (id: string) => ({ id, kind: 'audio' }) as unknown as MediaStreamTrack;
const tick = () => new Promise((r) => setTimeout(r, 0));

describe('SoundOutput', () => {
  function rig(storage = mem(), el = new FakeEl()) {
    const wants: boolean[] = [];
    const out = new SoundOutput({ el, storage, stream: (t) => ({ t }) as unknown as MediaProvider });
    out.onWant = (on) => wants.push(on);
    return { out, el, storage, wants };
  }

  it('starts muted and off; a tap turns it on, plays and tells the device', async () => {
    const r = rig();
    expect(r.el.muted).toBe(true);
    r.out.setTrack(track('a'));
    expect(r.el.plays).toBe(0);
    r.out.toggle();
    expect(r.wants).toEqual([true]);
    expect(r.el.muted).toBe(false);
    expect(r.el.plays).toBe(1);
    await tick();
    expect(r.out.current.playback).toBe('playing');
    expect(loadSound(r.storage).on).toBe(true);
    r.out.toggle();
    expect(r.wants).toEqual([true, false]);
    expect(r.el.muted).toBe(true);
    expect(r.el.paused).toBe(1);
    expect(r.out.current.playback).toBe('off');
  });

  it('a remembered "on" plays when the track comes, and shows a blocked autoplay', async () => {
    const el = new FakeEl();
    el.playResult = () => Promise.reject(Object.assign(new Error('no'), { name: 'NotAllowedError' }));
    const r = rig(mem({ [SOUND_KEY]: '{"on":true,"volume":0.3}' }), el);
    expect(el.volume).toBe(0.3);
    expect(r.out.wanted).toBe(true);
    r.out.setTrack(track('a'));
    expect(el.srcObject).not.toBeNull();
    await tick();
    expect(r.out.current.playback).toBe('blocked');
    // The tap on "Tap to start sound" plays (inside the gesture), it does not turn sound off.
    el.playResult = () => Promise.resolve();
    r.out.press();
    await tick();
    expect(r.out.current.playback).toBe('playing');
    expect(r.out.wanted).toBe(true);
    expect(el.plays).toBe(2);
    // The connection goes away: waiting again.
    r.out.setTrack(null);
    expect(el.srcObject).toBeNull();
    expect(r.out.current.playback).toBe('waiting');
  });

  it('remembers the volume, and knows when the browser ignores it', () => {
    const r = rig();
    r.out.setVolume(0.25);
    expect(r.el.volume).toBe(0.25);
    expect(loadSound(r.storage).volume).toBe(0.25);
    r.out.setVolume(3);
    expect(r.el.volume).toBe(1);
    const ios = new FakeEl();
    ios.fixedVolume = true;
    expect(canSetVolume(ios)).toBe(false);
    expect(canSetVolume(new FakeEl())).toBe(true);
    expect(rig(mem(), ios).out.current.volumeSettable).toBe(false);
  });
});

describe('AudioLink ("Lowest latency" sound)', () => {
  class FakePc {
    static made: FakePc[] = [];
    transceivers: string[] = [];
    local = '';
    remote = '';
    closed = false;
    ontrack: ((e: unknown) => void) | null = null;
    oniceconnectionstatechange: (() => void) | null = null;
    iceConnectionState = 'new';
    constructor() {
      FakePc.made.push(this);
    }
    addTransceiver(kind: string, o: { direction: string }) {
      this.transceivers.push(`${kind}:${o.direction}`);
    }
    async createOffer() {
      return { type: 'offer', sdp: 'm=audio 9 X 111\r\na=rtpmap:111 opus/48000/2\r\n' };
    }
    async setLocalDescription(d: { sdp: string }) {
      this.local = d.sdp;
    }
    get localDescription() {
      return { sdp: this.local };
    }
    async setRemoteDescription(d: { sdp: string }) {
      this.remote = d.sdp;
    }
    close() {
      this.closed = true;
    }
  }

  function rig(fail = false) {
    FakePc.made = [];
    const calls: { url: string; body?: string; method?: string }[] = [];
    const tracks: (MediaStreamTrack | null)[] = [];
    const timers: (() => void)[] = [];
    const req = (async (url: string, init?: RequestInit) => {
      calls.push({ url, body: init?.body as string | undefined, method: init?.method });
      if (url === '/api/webrtc/offer') {
        if (fail) return new Response('{}', { status: 503 });
        return new Response(JSON.stringify({ type: 'answer', sdp: 'answer', session_id: 's1' }), { status: 200 });
      }
      return new Response(null, { status: 204 });
    }) as typeof fetch;
    const link = new AudioLink({
      pc: () => new FakePc() as unknown as RTCPeerConnection,
      req,
      clientId: 'page-audio',
      track: (t) => tracks.push(t),
      setTimer: (fn) => {
        timers.push(fn);
        return timers.length;
      },
      clearTimer: () => {},
    });
    return { link, calls, tracks, timers };
  }

  it('offers audio only with stereo, then turns the sound on for its session', async () => {
    const r = rig();
    r.link.start();
    await tick();
    await tick();
    const pc = FakePc.made[0];
    expect(pc.transceivers).toEqual(['audio:recvonly']);
    expect(pc.local).toContain('stereo=1');
    expect(pc.remote).toBe('answer');
    const offer = JSON.parse(r.calls[0].body!);
    expect(offer.client_id).toBe('page-audio');
    expect(r.calls[1]).toMatchObject({ url: '/api/webrtc/session/s1/audio', method: 'POST', body: '{"on":true}' });
    pc.ontrack?.({ track: track('x'), receiver: {} });
    expect(r.tracks.map((t) => t?.id)).toEqual(['x']);
    r.link.stop();
    expect(pc.closed).toBe(true);
    expect(r.calls[2]).toMatchObject({ url: '/api/webrtc/session/s1', method: 'DELETE' });
    expect(r.tracks[r.tracks.length - 1]).toBeNull();
  });

  it('retries after a failure, and a stop ends it', async () => {
    const r = rig(true);
    r.link.start();
    await tick();
    await tick();
    expect(FakePc.made[0].closed).toBe(true);
    expect(r.timers.length).toBe(1);
    r.timers[0]();
    await tick();
    await tick();
    expect(FakePc.made.length).toBe(2);
    r.link.stop();
    expect(FakePc.made[1].closed).toBe(true);
  });
});
