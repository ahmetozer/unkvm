// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Ahmet OZER

import { describe, expect, it } from 'vitest';
import { defaultDsp, loadDsp, micConstraints, MIC_DSP_KEY, MIC_CONSTRAINTS, MicInput, micView, type MicState, type MicStatus } from './mic';

const tick = () => new Promise((r) => setTimeout(r, 0));

function fakeTrack(id: string) {
  const t = { id, kind: 'audio', stopped: false, stop() { t.stopped = true; }, addEventListener() {} };
  return t;
}

function rig(result: 'ok' | 'denied' | 'none' = 'ok', refuse?: string) {
  const calls: { url: string; body?: string }[] = [];
  const asked: MediaStreamConstraints[] = [];
  const tracks: ReturnType<typeof fakeTrack>[] = [];
  const req = (async (url: string, init?: RequestInit) => {
    calls.push({ url, body: init?.body as string | undefined });
    if (refuse && init?.body === '{"on":true}') return new Response(JSON.stringify({ error: refuse }), { status: 409 });
    return new Response(null, { status: 204 });
  }) as typeof fetch;
  const getUserMedia = async (c: MediaStreamConstraints) => {
    asked.push(c);
    if (result === 'denied') throw new DOMException('no', 'NotAllowedError');
    if (result === 'none') throw new DOMException('none', 'NotFoundError');
    const t = fakeTrack(`t${tracks.length}`);
    tracks.push(t);
    return { getAudioTracks: () => [t], getTracks: () => [t] } as unknown as MediaStream;
  };
  const m = new MicInput({ getUserMedia, req });
  const replaced: (string | null)[] = [];
  const sender = {
    replaceTrack: async (t: MediaStreamTrack | null) => {
      replaced.push(t ? t.id : null);
    },
  };
  return { m, calls, asked, tracks, replaced, sender };
}

describe('microphone voice processing', () => {
  it('defaults: echo cancellation and level control on, noise suppression off', () => {
    expect(loadDsp(null)).toEqual({ echoCancellation: true, noiseSuppression: false, autoGainControl: true });
    expect(micConstraints(defaultDsp).audio).toEqual({ echoCancellation: true, noiseSuppression: false, autoGainControl: true, channelCount: 1 });
  });
  it('loads what was saved, ignoring junk', () => {
    const mem = (v: string) => ({ getItem: () => v, setItem() {} });
    expect(loadDsp(mem('{"noiseSuppression":true,"echoCancellation":"x"}'))).toEqual({ echoCancellation: true, noiseSuppression: true, autoGainControl: true });
    expect(loadDsp(mem('nonsense'))).toEqual(defaultDsp);
  });
  it('a change is saved, applied to the live track and shown from getSettings', async () => {
    const store: Record<string, string> = {};
    const storage = { getItem: (k: string) => store[k] ?? null, setItem: (k: string, v: string) => void (store[k] = v) };
    const applied: MediaTrackConstraints[] = [];
    const asked: MediaStreamConstraints[] = [];
    const track = { id: 't', stop() {}, addEventListener() {}, applyConstraints: async (c: MediaTrackConstraints) => void applied.push(c), getSettings: () => ({ noiseSuppression: true, echoCancellation: true, autoGainControl: true }) };
    const getUserMedia = async (c: MediaStreamConstraints) => (asked.push(c), { getAudioTracks: () => [track], getTracks: () => [track] } as unknown as MediaStream);
    const m = new MicInput({ getUserMedia, storage, req: (async () => new Response(null, { status: 204 })) as typeof fetch });
    await m.setOn(true);
    expect((asked[0].audio as MediaTrackConstraints).noiseSuppression).toBe(false);
    m.setDsp('noiseSuppression', true);
    await tick();
    expect(applied).toEqual([{ echoCancellation: true, noiseSuppression: true, autoGainControl: true }]);
    expect(JSON.parse(store[MIC_DSP_KEY]).noiseSuppression).toBe(true);
    expect(m.current.effective).toEqual({ noiseSuppression: true, echoCancellation: true, autoGainControl: true });
    expect(loadDsp(storage).noiseSuppression).toBe(true);
  });
  it('restarts the capture, replacing the track, when applyConstraints fails', async () => {
    const mk = (id: string) => ({ id, stopped: false, stop() { this.stopped = true; }, addEventListener() {}, applyConstraints: async () => { throw new Error('no'); }, getSettings: () => ({}) });
    const tracks = [mk('a'), mk('b')];
    const asked: MediaStreamConstraints[] = [];
    const getUserMedia = async (c: MediaStreamConstraints) => {
      asked.push(c);
      const t = tracks[asked.length - 1];
      return { getAudioTracks: () => [t], getTracks: () => [t] } as unknown as MediaStream;
    };
    const replaced: string[] = [];
    const m = new MicInput({ getUserMedia, req: (async () => new Response(null, { status: 204 })) as typeof fetch });
    m.attach({ sessionId: 's', sender: { replaceTrack: async (t) => void replaced.push((t as unknown as { id: string }).id) } });
    await m.setOn(true);
    await tick();
    m.setDsp('autoGainControl', false);
    await tick();
    await tick();
    expect((asked[1].audio as MediaTrackConstraints).autoGainControl).toBe(false);
    expect(replaced).toEqual(['a', 'b']);
    expect(tracks[0].stopped).toBe(true);
  });
});

const ready: MicStatus = { source: 'helper', why: 'set', ready: true };

describe('microphone', () => {
  it('asks with echo cancellation, sends on the attached sender and tells the device', async () => {
    const r = rig();
    r.m.attach({ sender: r.sender, sessionId: 's1' });
    const wants: boolean[] = [];
    r.m.onWant = (w) => wants.push(w);
    const p = r.m.setOn(true);
    expect(r.m.current.phase).toBe('asking');
    await p;
    await tick();
    expect(r.asked[0]).toEqual(MIC_CONSTRAINTS);
    expect((MIC_CONSTRAINTS.audio as MediaTrackConstraints).echoCancellation).toBe(true);
    expect(r.m.current.phase).toBe('live');
    expect(r.replaced).toEqual(['t0']);
    expect(r.calls).toEqual([{ url: '/api/webrtc/session/s1/mic', body: '{"on":true}' }]);
    // A new connection (reconnect, mode switch) gets the track at once.
    r.m.detach('s1');
    r.m.attach({ sender: r.sender, sessionId: 's2' });
    await tick();
    expect(r.calls[1]).toEqual({ url: '/api/webrtc/session/s2/mic', body: '{"on":true}' });
    // Off: the track stops, the sender sends nothing, the device is told.
    await r.m.setOn(false);
    await tick();
    expect(r.tracks[0].stopped).toBe(true);
    expect(r.replaced[r.replaced.length - 1]).toBeNull();
    expect(r.calls[r.calls.length - 1]).toEqual({ url: '/api/webrtc/session/s2/mic', body: '{"on":false}' });
    expect(wants).toEqual([true, false]);
  });

  it('a connection the device refuses shows why and is not live', async () => {
    const r = rig('ok', 'this connection has no audio section');
    r.m.attach({ sender: r.sender, sessionId: 's1' });
    await r.m.setOn(true);
    for (let i = 0; i < 5; i++) await tick();
    expect(r.m.current.phase).toBe('live');
    expect(r.m.current.refused).toBe('this connection has no audio section');
    const v = micView({ ...r.m.current, status: ready });
    expect(v.title).toBe('Microphone on (not sent)');
    expect(v.detail).toContain('no audio section');
    await r.m.setOn(false);
    expect(r.m.current.refused).toBeNull();
  });

  it('a refusal shows as blocked, no microphone as an error', async () => {
    const r = rig('denied');
    await r.m.setOn(true);
    expect(r.m.current.phase).toBe('denied');
    expect(r.m.wanted).toBe(false);
    expect(micView(r.m.current).title).toBe('Microphone blocked');
    const n = rig('none');
    await n.m.setOn(true);
    expect(n.m.current.phase).toBe('error');
    expect(n.m.current.error).toContain('no microphone');
  });

  it('without a secure context there is no getUserMedia', async () => {
    const m = new MicInput({});
    await m.setOn(true);
    expect(m.current.phase).toBe('error');
    expect(m.current.error).toContain('secure context');
  });

  it('views: off, no destination, live, target not reading', () => {
    const s = (p: Partial<MicState>): MicState => ({ phase: 'off', dsp: defaultDsp, effective: null, status: ready, error: null, ...p });
    expect(micView(s({})).icon).toBe('off');
    expect(micView(s({})).usable).toBe(true);
    expect(micView(s({})).plain).toBe(true);
    const gone = micView(s({ status: { ...ready, ready: false, reason: 'USB helper not connected' } }));
    expect(gone.icon).toBe('none');
    expect(gone.usable).toBe(false);
    expect(gone.plain).toBeFalsy();
    expect(gone.detail).toContain('USB helper not connected');
    expect(micView(s({ status: { source: 'off', why: 'not here', ready: false } })).title).toBe('No microphone on the target');
    expect(micView(s({ phase: 'live' })).title).toBe('Microphone on');
    expect(micView(s({ phase: 'live', status: { ...ready, ready: false, reason: 'x' } })).title).toBe('Microphone on (no destination)');
    expect(micView(s({ phase: 'live', status: { ...ready, playout: { state: 'playing', host_reading: false } } })).detail).toContain('not recording');
  });
});

describe('microphone in the "Lowest latency" mode', () => {
  it('an audio-only connection for the microphone alone: sendrecv, no sound asked, sender attached', async () => {
    const { AudioLink } = await import('./sound');
    const made: { dirs: string[] } = { dirs: [] };
    const sender = { replaceTrack: async () => {} };
    class FakePc {
      local = '';
      ontrack: unknown = null;
      oniceconnectionstatechange: unknown = null;
      addTransceiver(_k: string, o: { direction: string }) {
        made.dirs.push(o.direction);
        return { sender };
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
      async setRemoteDescription() {}
      close() {}
    }
    const calls: string[] = [];
    const req = (async (url: string) => {
      calls.push(url);
      if (url === '/api/webrtc/offer') return new Response(JSON.stringify({ sdp: 'a', session_id: 's9' }), { status: 200 });
      return new Response(null, { status: 204 });
    }) as typeof fetch;
    const attached: string[] = [];
    const link = new AudioLink({
      pc: () => new FakePc() as unknown as RTCPeerConnection,
      req,
      clientId: 'p-audio',
      track: () => {},
      soundWanted: () => false,
      mic: { attach: (t) => attached.push(t.sessionId), detach: () => {} },
      setTimer: () => 0,
      clearTimer: () => {},
    });
    link.start();
    await tick();
    await tick();
    await tick();
    expect(made.dirs).toEqual(['sendrecv']);
    expect(attached).toEqual(['s9']);
    expect(calls).not.toContain('/api/webrtc/session/s9/audio');
    link.setSound(true);
    await tick();
    expect(calls).toContain('/api/webrtc/session/s9/audio');
    link.stop();
  });
});
