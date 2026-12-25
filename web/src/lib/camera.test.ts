// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Ahmet OZER

import { describe, expect, it } from 'vitest';
import {
  CameraInput,
  DEFAULT_PREFS,
  MAX_BUFFERED,
  ON_KEY,
  PREFS_KEY,
  RECONNECT_MS,
  SILENT_MS,
  cameraConstraints,
  cameraView,
  coverCrop,
  encodeFrameHeader,
  loadPrefs,
  type CameraState,
  type CameraStatus,
  type FrameEncoder,
} from './camera';
import type { CameraSocket } from './remote/camerachannel';
import { hex } from './remote/wire';

const tick = async (n = 3) => {
  for (let i = 0; i < n; i++) await new Promise((r) => setTimeout(r, 0));
};

class FakeSocket implements CameraSocket {
  binaryType = '';
  readyState = 0;
  bufferedAmount = 0;
  onopen: ((ev: unknown) => void) | null = null;
  onmessage: ((ev: { data: unknown }) => void) | null = null;
  onclose: ((ev: { code: number; reason: string }) => void) | null = null;
  onerror: ((ev: unknown) => void) | null = null;
  sent: (string | Uint8Array)[] = [];
  closed = false;
  send(d: string | Uint8Array): void {
    this.sent.push(d);
  }
  close(): void {
    this.closed = true;
    this.readyState = 3;
  }
  open(): void {
    this.readyState = 1;
    this.onopen?.({});
  }
  deliver(m: object): void {
    this.onmessage?.({ data: JSON.stringify(m) });
  }
  /** The device or the network ended it. */
  drop(): void {
    this.readyState = 3;
    this.onclose?.({ code: 1006, reason: '' });
  }
  texts(): unknown[] {
    return this.sent.filter((x): x is string => typeof x === 'string').map((x) => JSON.parse(x));
  }
  frames(): Uint8Array[] {
    return this.sent.filter((x): x is Uint8Array => typeof x !== 'string');
  }
}

function fakeTrack(id: string) {
  const fns: (() => void)[] = [];
  const t = {
    id,
    kind: 'video',
    stopped: false,
    stop() {
      t.stopped = true;
    },
    addEventListener(_: string, fn: () => void) {
      fns.push(fn);
    },
    end() {
      for (const f of fns) f();
    },
  };
  return t;
}

type Result = 'ok' | 'denied' | 'none';

function rig(opts: { result?: Result; jpegBytes?: number; storage?: Map<string, string>; permission?: 'granted' | 'denied' | 'prompt' | 'unknown' } = {}) {
  let now = 1000;
  let timers: { at: number; fn: () => void; id: number }[] = [];
  let nextId = 1;
  const asked: MediaStreamConstraints[] = [];
  const tracks: ReturnType<typeof fakeTrack>[] = [];
  const sockets: FakeSocket[] = [];
  const encodes: { w: number; h: number; q: number }[] = [];
  const pending: (() => void)[] = [];
  const enc = { bytes: opts.jpegBytes ?? 1000, hold: false, closed: 0 };
  const store = opts.storage ?? new Map<string, string>();
  const makeEncoder = (): FrameEncoder => ({
    encode(w, h, q) {
      encodes.push({ w, h, q });
      const out = new Uint8Array(enc.bytes).fill(0xab);
      if (!enc.hold) return Promise.resolve(out);
      return new Promise((r) => pending.push(() => r(out)));
    },
    close() {
      enc.closed++;
    },
  });
  const cam = new CameraInput({
    getUserMedia: async (c) => {
      asked.push(c);
      if (opts.result === 'denied') throw new DOMException('no', 'NotAllowedError');
      if (opts.result === 'none') throw new DOMException('none', 'NotFoundError');
      const t = fakeTrack(`v${tracks.length}`);
      tracks.push(t);
      return { getVideoTracks: () => [t], getTracks: () => [t] } as unknown as MediaStream;
    },
    enumerateDevices: async () =>
      [
        { kind: 'videoinput', deviceId: 'a', label: 'Front' },
        { kind: 'audioinput', deviceId: 'm', label: 'Mic' },
        { kind: 'videoinput', deviceId: 'b', label: '' },
      ] as MediaDeviceInfo[],
    open: () => {
      const s = new FakeSocket();
      sockets.push(s);
      return s;
    },
    makeEncoder,
    now: () => now,
    clock: () => 1_700_000_000_123,
    setTimer: (fn, ms) => {
      const id = nextId++;
      timers.push({ at: now + ms, fn, id });
      return id;
    },
    clearTimer: (id) => {
      timers = timers.filter((t) => t.id !== id);
    },
    storage: { getItem: (k) => store.get(k) ?? null, setItem: (k, v) => void store.set(k, v) },
    permission: opts.permission ? async () => opts.permission! : undefined,
  });
  /** Move the clock, running due timers in order. */
  const advance = async (ms: number) => {
    const end = now + ms;
    for (;;) {
      timers.sort((a, b) => a.at - b.at);
      const t = timers[0];
      if (!t || t.at > end) break;
      timers.shift();
      now = Math.max(now, t.at);
      t.fn();
      await tick();
    }
    now = end;
    await tick();
  };
  const ws = () => sockets[sockets.length - 1];
  /** On, socket open, the target streaming at 640×480 @ 30. */
  const live = async (state: object = {}) => {
    await cam.setOn(true);
    ws().open();
    ws().deliver({ type: 'state', ready: true, reason: null, streaming: true, width: 640, height: 480, fps: 30, max_bytes: 100_000, ...state });
    await tick();
  };
  const ack = async (seq: number) => {
    ws().deliver({ ack: seq });
    await tick();
  };
  return { cam, asked, tracks, sockets, ws, encodes, pending, enc, store, advance, live, ack, setNow: (n: number) => (now = n), get now() { return now; } };
}

const ready: CameraStatus = { source: 'local', why: 'gadget', ready: true };

describe('camera frame header', () => {
  it('is 24 little-endian bytes: version, kind, size, seq, capture time', () => {
    const b = encodeFrameHeader(1280, 720, 0x01020304, 0x0000_0123_4567_89ab);
    expect(hex(b)).toBe(
      '01' + '01' + '0005' + 'd002' + '0000' + '04030201' + '00000000' + 'ab896745' + '23010000',
    );
    expect(hex(encodeFrameHeader(640, 480, 1, 1_700_000_000_123))).toBe('0101' + '8002' + 'e001' + '0000' + '01000000' + '00000000' + '7b68e5cf' + '8b010000');
  });

  it('cover crop keeps the aspect, cuts the excess, centred', () => {
    expect(coverCrop(1280, 720, 640, 480)).toEqual({ sx: 160, sy: 0, sw: 960, sh: 720 });
    expect(coverCrop(640, 480, 1280, 720)).toEqual({ sx: 0, sy: 60, sw: 640, sh: 360 });
    expect(coverCrop(1280, 720, 640, 360)).toEqual({ sx: 0, sy: 0, sw: 1280, sh: 720 });
  });
});

describe('camera permission', () => {
  it('asks with the remembered choices, ideal only; goes live and opens the socket with start', async () => {
    const r = rig();
    const p = r.cam.setOn(true);
    expect(r.cam.current.phase).toBe('asking');
    await p;
    expect(r.asked[0]).toEqual({ video: { width: { ideal: 1280 }, height: { ideal: 720 }, frameRate: { ideal: 15 } }, audio: false });
    expect(r.cam.current.phase).toBe('live');
    expect(r.sockets.length).toBe(1);
    r.ws().open();
    expect(r.ws().texts()).toEqual([{ start: true }]);
    expect(r.cam.current.connected).toBe(true);
    // Labels after permission; only cameras.
    await tick();
    expect(r.cam.current.devices).toEqual([
      { id: 'a', label: 'Front' },
      { id: 'b', label: 'Camera 2' },
    ]);
  });

  it('a refusal shows as blocked, no camera as an error, no secure context as an error', async () => {
    const d = rig({ result: 'denied' });
    await d.cam.setOn(true);
    expect(d.cam.current.phase).toBe('denied');
    expect(d.cam.wanted).toBe(false);
    expect(d.sockets.length).toBe(0);
    expect(cameraView(d.cam.current).title).toBe('Camera blocked');
    const n = rig({ result: 'none' });
    await n.cam.setOn(true);
    expect(n.cam.current.phase).toBe('error');
    expect(n.cam.current.error).toBe('this computer has no camera');
    const s = new CameraInput({ open: () => new FakeSocket(), makeEncoder: () => ({ encode: async () => null, close() {} }), now: () => 0, clock: () => 0, setTimer: () => 0, clearTimer: () => {} });
    await s.setOn(true);
    expect(s.current.phase).toBe('error');
    expect(s.current.error).toContain('secure context');
  });

  it('off stops every track, sends stop and closes the socket; a track ending turns it off', async () => {
    const r = rig();
    await r.live();
    const s = r.ws();
    await r.cam.setOn(false);
    expect(r.tracks[0].stopped).toBe(true);
    expect(r.enc.closed).toBe(1);
    expect(s.texts().slice(-1)[0]).toEqual({ stop: true });
    expect(s.closed).toBe(true);
    expect(r.cam.current.phase).toBe('off');
    await r.cam.setOn(true);
    r.tracks[1].end();
    await tick();
    expect(r.cam.current.phase).toBe('off');
    expect(r.tracks[1].stopped).toBe(true);
  });

  it('prefs are remembered; device and resolution changes restart the track while live', async () => {
    const storage = new Map<string, string>();
    const r = rig({ storage });
    expect(r.cam.current.prefs).toEqual(DEFAULT_PREFS);
    await r.live();
    r.cam.setPrefs({ fps: 30, quality: 'high' });
    await tick();
    expect(r.tracks.length).toBe(1);
    r.cam.setPrefs({ deviceId: 'b', res: '640x480' });
    await tick();
    expect(r.tracks[0].stopped).toBe(true);
    expect(r.tracks.length).toBe(2);
    expect(r.asked[1]).toEqual(cameraConstraints({ deviceId: 'b', res: '640x480', fps: 30, quality: 'high' }));
    expect((r.asked[1].video as MediaTrackConstraints).deviceId).toEqual({ exact: 'b' });
    expect(r.sockets.length).toBe(1); // the socket stays
    expect(JSON.parse(storage.get(PREFS_KEY)!)).toEqual({ deviceId: 'b', res: '640x480', fps: 30, quality: 'high' });
    expect(loadPrefs({ getItem: () => '{"fps":7,"res":"9x9","quality":"x"}', setItem() {} })).toEqual(DEFAULT_PREFS);
  });
});

describe('camera frames', () => {
  it('only while the target streams, at its exact size, with the 24-byte header and seq from 1', async () => {
    const r = rig();
    await r.cam.setOn(true);
    r.ws().open();
    r.ws().deliver({ type: 'state', ready: true, reason: null, streaming: false, width: null, height: null, fps: null, max_bytes: 100_000 });
    await r.advance(500);
    expect(r.encodes.length).toBe(0);
    expect(r.ws().frames().length).toBe(0);
    r.ws().deliver({ type: 'state', ready: true, reason: null, streaming: true, width: 320, height: 240, fps: 30, max_bytes: 100_000 });
    await tick();
    expect(r.encodes[0]).toEqual({ w: 320, h: 240, q: 0.7 });
    const f = r.ws().frames();
    expect(f.length).toBe(1);
    expect(f[0].length).toBe(24 + 1000);
    expect(hex(f[0].subarray(0, 24))).toBe(hex(encodeFrameHeader(320, 240, 1, 1_700_000_000_123)));
    expect(f[0][24]).toBe(0xab);
    // Not ready (no destination): nothing.
    r.ws().deliver({ type: 'state', ready: false, reason: 'helper gone', streaming: true, width: 320, height: 240, fps: 30, max_bytes: 100_000 });
    await r.ack(1);
    await r.advance(1000);
    expect(r.ws().frames().length).toBe(1);
    expect(cameraView({ ...r.cam.current, status: ready }).title).toBe('Camera: no destination');
  });

  it('never more than 2 unacked: no picture is even taken until an ack', async () => {
    const r = rig();
    await r.live();
    await r.advance(100);
    expect(r.ws().frames().length).toBe(2);
    await r.advance(1000);
    expect(r.encodes.length).toBe(2);
    expect(r.cam.stats.unacked).toBe(2);
    await r.ack(1);
    expect(r.encodes.length).toBe(3);
    expect(r.ws().frames().length).toBe(3);
    expect(r.cam.stats.acked).toBe(1);
  });

  it('a full socket buffer holds the next picture back', async () => {
    const r = rig();
    await r.live();
    expect(r.encodes.length).toBe(1);
    r.ws().bufferedAmount = MAX_BUFFERED;
    await r.ack(1);
    await r.advance(500);
    expect(r.encodes.length).toBe(1);
    r.ws().bufferedAmount = 0;
    await r.advance(60);
    expect(r.encodes.length).toBe(2);
  });

  it('paces at min(user fps, target fps)', async () => {
    const r = rig();
    await r.live({ fps: 30 }); // user default 15 → 66.7 ms
    const acker = async () => {
      for (const f of r.ws().frames()) {
        const seq = new DataView(f.buffer, f.byteOffset).getUint32(8, true);
        r.ws().deliver({ ack: seq });
      }
      await tick();
    };
    for (let i = 0; i < 100; i++) {
      await r.advance(10);
      await acker();
    }
    // 1 s at 15 fps: the first at once, then every 66.7 ms.
    expect(r.encodes.length).toBeGreaterThanOrEqual(15);
    expect(r.encodes.length).toBeLessThanOrEqual(16);
    expect(r.cam.stats.fps).toBeGreaterThanOrEqual(14);
    const s = rig();
    await s.live({ fps: 5 });
    for (let i = 0; i < 100; i++) {
      await s.advance(10);
      for (const f of s.ws().frames()) s.ws().deliver({ ack: new DataView(f.buffer, f.byteOffset).getUint32(8, true) });
      await tick();
    }
    expect(s.encodes.length).toBe(6); // 0, 200, … 1000 ms
    expect(s.cam.stats.rttMs).not.toBeNull();
  });

  it('a picture larger than max_bytes is not sent and lowers the quality by 0.1, not below 0.3', async () => {
    const r = rig({ jpegBytes: 2000 });
    await r.live({ max_bytes: 1500 });
    expect(r.ws().frames().length).toBe(0);
    expect(r.cam.stats.tooLarge).toBe(1);
    expect(r.cam.quality).toBe(0.6);
    for (let i = 0; i < 10; i++) await r.advance(100);
    expect(r.cam.quality).toBe(0.3);
    expect(r.encodes.map((e) => e.q).slice(0, 6)).toEqual([0.7, 0.6, 0.5, 0.4, 0.3, 0.3]);
    r.enc.bytes = 1000;
    await r.advance(100);
    expect(r.ws().frames().length).toBeGreaterThanOrEqual(1);
    expect(r.ws().frames()[0].length).toBe(24 + 1000);
    // A new quality choice starts again from it.
    r.cam.setPrefs({ quality: 'high' });
    expect(r.cam.quality).toBe(0.85);
  });

  it('a frame of a size the target no longer asks for is dropped after encoding', async () => {
    const r = rig();
    r.enc.hold = true;
    await r.live();
    expect(r.encodes.length).toBe(1);
    r.ws().deliver({ type: 'state', ready: true, reason: null, streaming: true, width: 1280, height: 720, fps: 30, max_bytes: 100_000 });
    r.enc.hold = false;
    r.pending[0]();
    await r.advance(100);
    const f = r.ws().frames();
    expect(f.length).toBe(1);
    expect(new DataView(f[0].buffer, f[0].byteOffset).getUint16(2, true)).toBe(1280);
  });
});

describe('camera socket', () => {
  it('reconnects with backoff while wanted; seq starts at 1 on the new socket', async () => {
    const r = rig();
    await r.live();
    r.ws().drop();
    expect(r.cam.current.connected).toBe(false);
    await r.advance(999);
    expect(r.sockets.length).toBe(1);
    await r.advance(1);
    expect(r.sockets.length).toBe(2);
    r.ws().drop();
    await r.advance(1999);
    expect(r.sockets.length).toBe(2);
    await r.advance(1);
    expect(r.sockets.length).toBe(3);
    r.ws().drop();
    await r.advance(5000);
    expect(r.sockets.length).toBe(4);
    r.ws().open();
    r.ws().deliver({ type: 'state', ready: true, reason: null, streaming: true, width: 640, height: 480, fps: 30, max_bytes: 100_000 });
    await tick();
    const f = r.ws().frames();
    expect(new DataView(f[0].buffer, f[0].byteOffset).getUint32(8, true)).toBe(1);
    await r.cam.setOn(false);
    r.ws().drop();
    await r.advance(10_000);
    expect(r.sockets.length).toBe(4);
  });

  it('a socket that goes silent with frames unacked is given up and reconnected', async () => {
    const r = rig();
    await r.live();
    await r.advance(100);
    expect(r.ws().frames().length).toBe(2); // the window: two unacked, no ack ever comes
    expect(r.sockets.length).toBe(1);
    await r.advance(SILENT_MS + 1000);
    expect(r.cam.stats.silentReconnects).toBe(1);
    expect(r.cam.current.connected).toBe(false);
    await r.advance(RECONNECT_MS[0]);
    expect(r.sockets.length).toBe(2);
    r.ws().open();
    expect(r.ws().sent.some((m) => typeof m === 'string' && m.includes('start'))).toBe(true);
    // An idle socket (the target not streaming, nothing unacked) is not given up.
    r.ws().deliver({ type: 'state', ready: true, reason: null, streaming: false, width: null, height: null, fps: null, max_bytes: 1 });
    await r.advance(3 * SILENT_MS);
    expect(r.sockets.length).toBe(2);
  });

  it('a reloaded page resumes the camera when the browser already allows it', async () => {
    const store = new Map<string, string>();
    const a = rig({ storage: store, permission: 'granted' });
    await a.live();
    expect(store.get(ON_KEY)).toBe('1');
    // Reload: a new page with the same storage.
    const b = rig({ storage: store, permission: 'granted' });
    await tick(6);
    expect(b.cam.current.phase).toBe('live');
    expect(b.sockets.length).toBe(1);
    // Turned off by the user: the next page stays off.
    await b.cam.setOn(false);
    expect(store.get(ON_KEY)).toBe('0');
    const c = rig({ storage: store, permission: 'granted' });
    await tick(6);
    expect(c.cam.current.phase).toBe('off');
    expect(c.asked.length).toBe(0);
  });

  it('without the permission granted it does not ask on load: one click resumes', async () => {
    const store = new Map<string, string>([[ON_KEY, '1']]);
    for (const perm of ['prompt', 'unknown'] as const) {
      const r = rig({ storage: store, permission: perm });
      await tick(6);
      expect(r.asked.length).toBe(0);
      expect(r.cam.current.resumable).toBe(true);
      expect(cameraView(r.cam.current).title).toBe('Camera off (was on)');
      r.cam.toggle();
      await tick(6);
      expect(r.cam.current.phase).toBe('live');
      expect(r.cam.current.resumable).toBe(false);
    }
    store.set(ON_KEY, '1');
    const d = rig({ storage: store, permission: 'denied' });
    await tick(6);
    expect(d.asked.length).toBe(0);
    expect(d.cam.current.resumable).toBe(false);
    expect(store.get(ON_KEY)).toBe('0');
  });

  it('taken by another page: the track is released, a visible state, not an error; on again takes it back', async () => {
    const r = rig();
    await r.live();
    r.ws().deliver({ type: 'stopped', reason: 'taken' });
    await tick();
    expect(r.cam.current.phase).toBe('taken');
    expect(r.tracks[0].stopped).toBe(true);
    expect(r.ws().closed).toBe(true);
    expect(r.ws().texts()).not.toContainEqual({ stop: true });
    expect(cameraView(r.cam.current).title).toBe('Camera taken by another page');
    await r.advance(10_000);
    expect(r.sockets.length).toBe(1);
    r.cam.toggle();
    await tick();
    expect(r.cam.current.phase).toBe('live');
    expect(r.sockets.length).toBe(2);
  });

  it('a device error ends it with the reason', async () => {
    const r = rig();
    await r.live();
    r.ws().deliver({ type: 'error', code: 'off', error: 'no camera function' });
    await tick();
    expect(r.cam.current.phase).toBe('off');
    expect(r.tracks[0].stopped).toBe(true);
    const v = cameraView(r.cam.current);
    expect(v.title).toBe('Camera stopped');
    expect(v.detail).toBe('no camera function');
  });
});

describe('camera views', () => {
  const s = (p: Partial<CameraState>): CameraState => ({
    phase: 'off', status: ready, error: null, refused: null, host: null, connected: false, devices: [], prefs: DEFAULT_PREFS, resumable: false, ...p,
  });
  const host = { ready: true, reason: null, streaming: true, width: 640, height: 480, fps: 30, max_bytes: 1 };
  it('titles', () => {
    expect(cameraView(s({})).title).toBe('Camera off');
    expect(cameraView(s({})).usable).toBe(true);
    expect(cameraView(s({})).plain).toBe(true);
    expect(cameraView(s({ status: { source: 'off', why: 'not here', ready: false } })).title).toBe('No camera on the target');
    const gone = cameraView(s({ status: { ...ready, ready: false, reason: 'USB helper not connected' } }));
    expect(gone.title).toBe('Camera: no destination');
    expect(gone.usable).toBe(false);
    expect(gone.detail).toBe('USB helper not connected');
    expect(cameraView(s({ phase: 'asking' })).title).toBe('Camera: asking for permission');
    expect(cameraView(s({ phase: 'error', error: 'x' })).title).toBe('No camera');
    expect(cameraView(s({ phase: 'live', host })).title).toBe('Camera on');
    expect(cameraView(s({ phase: 'live', host })).detail).toContain('640×480');
    expect(cameraView(s({ phase: 'live', host: { ...host, streaming: false } })).title).toBe('Camera on (target not using it)');
    expect(cameraView(s({ phase: 'live', host: { ...host, ready: false, reason: 'r' } })).title).toBe('Camera: no destination');
  });
});
