// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Ahmet OZER

import { describe, expect, it } from 'vitest';
import {
  FLAG_SIZE_CHANGED, GUARD_STARVED_S, GUARD_WINDOW_S, HEADER_LEN, KIND_FRAME, KIND_KEEPALIVE, MAX_RETRIES, MjpegPlayer,
  ReceiveWindow, ThroughputGuard, estimatedDelayMs, parseHeader, type BitmapLike, type Deps, type MjpegStats, type SocketLike,
} from './mjpeg';
import type { PlayerState } from './player';

function header(o: { kind?: number; seq: number; w?: number; h?: number; dropped?: number; c2s?: number; cap?: number; flags?: number }, jpeg = [0xff, 0xd8, 1, 2, 0xff, 0xd9]): ArrayBuffer {
  const b = new ArrayBuffer(HEADER_LEN + jpeg.length);
  const d = new DataView(b);
  d.setUint8(0, 1);
  d.setUint8(1, o.kind ?? KIND_FRAME);
  d.setUint16(2, HEADER_LEN, true);
  d.setUint32(4, o.seq, true);
  d.setFloat64(8, o.cap ?? 1000.5, true);
  d.setUint16(16, o.w ?? 1280, true);
  d.setUint16(18, o.h ?? 720, true);
  d.setUint32(20, o.dropped ?? 0, true);
  d.setFloat32(24, o.c2s ?? 3.5, true);
  d.setUint8(28, o.flags ?? 0);
  new Uint8Array(b, HEADER_LEN).set(jpeg);
  return b;
}

describe('parseHeader', () => {
  it('reads every field', () => {
    const h = parseHeader(header({ seq: 42, w: 1920, h: 1080, dropped: 7, c2s: 2.5, cap: 123456.25, flags: FLAG_SIZE_CHANGED }))!;
    expect(h).toEqual({
      kind: KIND_FRAME, flags: FLAG_SIZE_CHANGED, seq: 42, captureMs: 123456.25, width: 1920, height: 1080,
      dropped: 7, captureToSentMs: 2.5, headerLen: HEADER_LEN,
    });
  });
  it('rejects short, wrong-version and bad-length buffers', () => {
    expect(parseHeader(new ArrayBuffer(10))).toBeNull();
    const b = header({ seq: 1 });
    new DataView(b).setUint8(0, 9);
    expect(parseHeader(b)).toBeNull();
    const c = header({ seq: 1 });
    new DataView(c).setUint16(2, 4000, true);
    expect(parseHeader(c)).toBeNull();
  });
  it('honours a longer header from a newer server', () => {
    const b = new ArrayBuffer(40 + 2);
    const d = new DataView(b);
    d.setUint8(0, 1);
    d.setUint8(1, KIND_FRAME);
    d.setUint16(2, 40, true);
    expect(parseHeader(b)!.headerLen).toBe(40);
  });
});

describe('ReceiveWindow and delay estimate', () => {
  it('rates over the last second', () => {
    const w = new ReceiveWindow();
    w.add(0, 100_000, 10);
    w.add(500, 50_000, 20);
    w.add(1400, 50_000, 30);
    const r = w.read(1450);
    expect(r.fps).toBe(2);
    expect(r.kbps).toBe(800);
    expect(r.avgFrameBytes).toBe(50_000);
    expect(r.decodeMs).toBe(25);
    expect(new ReceiveWindow().read(0)).toEqual({ fps: 0, kbps: 0, avgFrameBytes: null, decodeMs: null });
  });
  it('delay = capture-to-sent + one network leg + decode', () => {
    expect(estimatedDelayMs({ captureToSentMs: 5, ackRttMs: 30, decodeMs: 10 })).toBe(5 + 10 + 10);
    expect(estimatedDelayMs({ captureToSentMs: null, ackRttMs: 30, decodeMs: 10 })).toBeNull();
  });
});

// ---- the player against a fake socket, decoder and clock

class FakeSocket implements SocketLike {
  binaryType = 'blob';
  readyState = 0;
  onopen: SocketLike['onopen'] = null;
  onmessage: SocketLike['onmessage'] = null;
  onclose: SocketLike['onclose'] = null;
  onerror: SocketLike['onerror'] = null;
  sent: string[] = [];
  closed = false;
  send(d: string) {
    this.sent.push(d);
  }
  close() {
    this.closed = true;
  }
  acks(): number[] {
    return this.sent.map((s) => JSON.parse(s).ack);
  }
  msg(data: unknown) {
    this.onmessage?.({ data });
  }
  end(code = 1006, reason = '') {
    this.onclose?.({ code, reason });
  }
}

class FakeTimers {
  t = 0;
  private q: { at: number; fn: () => void; id: number }[] = [];
  private n = 0;
  set = (fn: () => void, ms: number) => {
    const id = ++this.n;
    this.q.push({ at: this.t + ms, fn, id });
    return id;
  };
  clear = (h: unknown) => {
    this.q = this.q.filter((x) => x.id !== h);
  };
  advance(ms: number) {
    const end = this.t + ms;
    for (;;) {
      this.q.sort((a, b) => a.at - b.at);
      const next = this.q[0];
      if (!next || next.at > end) break;
      this.q.shift();
      this.t = next.at;
      next.fn();
    }
    this.t = end;
  }
}

const flush = () => new Promise((r) => setTimeout(r, 0));

function rig(opts: { session?: string; decodeFails?: boolean } = {}) {
  const sockets: FakeSocket[] = [];
  const timers = new FakeTimers();
  const drawn: BitmapLike[] = [];
  const closedBitmaps: BitmapLike[] = [];
  const states: PlayerState[] = [];
  const stats: MjpegStats[] = [];
  const failures: string[] = [];
  let loggedOut = 0;
  const pending: Array<() => void> = [];
  let holdDecode = false;
  const deps: Deps = {
    open: () => {
      const s = new FakeSocket();
      sockets.push(s);
      return s;
    },
    decode: () => {
      if (opts.decodeFails) return Promise.reject(new Error('bad'));
      const b: BitmapLike = { width: 1280, height: 720, close: () => closedBitmaps.push(b) };
      if (!holdDecode) return Promise.resolve(b);
      return new Promise((res) => pending.push(() => res(b)));
    },
    now: () => timers.t,
    timers,
    checkSession: async () => opts.session ?? 'ok',
    url: () => 'ws://kvm.test/api/video/mjpeg',
  };
  const p = new MjpegPlayer(
    {
      state: (s) => states.push(s),
      stats: (s) => stats.push(s),
      draw: (b) => drawn.push(b),
      loggedOut: () => loggedOut++,
      failed: (r) => failures.push(r),
    },
    deps,
  );
  return {
    p, sockets, timers, drawn, closedBitmaps, states, stats, failures, pending,
    get loggedOut() {
      return loggedOut;
    },
    hold(v: boolean) {
      holdDecode = v;
    },
    last: () => states[states.length - 1],
  };
}

describe('MjpegPlayer', () => {
  it('acks a frame after decoding it, draws it and closes the bitmap', async () => {
    const r = rig();
    r.p.start();
    const ws = r.sockets[0];
    expect(ws.binaryType).toBe('arraybuffer');
    r.hold(true);
    ws.msg(header({ seq: 1, flags: FLAG_SIZE_CHANGED }));
    await flush();
    expect(ws.acks()).toEqual([]); // not yet decoded: no ack
    r.pending.shift()!();
    await flush();
    expect(ws.acks()).toEqual([1]);
    expect(r.drawn.length).toBe(1);
    expect(r.closedBitmaps).toEqual(r.drawn);
    expect(r.last()).toMatchObject({ phase: 'connected', playing: true });
  });

  it('acks keepalives at once, without decoding', async () => {
    const r = rig();
    r.p.start();
    const ws = r.sockets[0];
    ws.msg(header({ kind: KIND_KEEPALIVE, seq: 5 }, []));
    expect(ws.acks()).toEqual([5]);
    expect(r.drawn.length).toBe(0);
  });

  it('reports received and server figures every second', async () => {
    const r = rig();
    r.p.start();
    const ws = r.sockets[0];
    for (let i = 1; i <= 3; i++) {
      ws.msg(header({ seq: i, dropped: i - 1 }));
      await flush();
      r.timers.advance(100);
    }
    ws.msg(JSON.stringify({ type: 'stats', ack_rtt_ms_median: 12, capture_to_sent_ms_median: 2, capture_to_sent_ms_max: 4, keepalives: 0 }));
    r.timers.advance(800);
    const s = r.stats[r.stats.length - 1];
    expect(s).toMatchObject({ fps: 3, dropped: 2, width: 1280, height: 720, ackRttMs: 12, captureToSentMs: 2, captureToSentMaxMs: 4, avgFrameBytes: 6 });
  });

  it('falls back when the socket never works (endpoint refused, 409/503)', async () => {
    const r = rig();
    r.p.start();
    r.sockets[0].end(1006);
    await flush();
    expect(r.failures.length).toBe(1);
    expect(r.sockets.length).toBe(1); // no retry
    r.timers.advance(10_000);
    expect(r.sockets.length).toBe(1);
  });

  it('falls back when no picture arrives in time', async () => {
    const r = rig();
    r.p.start();
    r.timers.advance(9000);
    await flush();
    expect(r.failures).toEqual(['no picture arrived']);
    expect(r.sockets[0].closed).toBe(true);
  });

  it('falls back when the browser cannot decode the pictures, acking each one', async () => {
    const r = rig({ decodeFails: true });
    r.p.start();
    const ws = r.sockets[0];
    for (let i = 1; i <= 5; i++) {
      ws.msg(header({ seq: i }));
      await flush();
    }
    await flush();
    expect(ws.acks()).toEqual([1, 2, 3, 4, 5]);
    expect(r.failures).toEqual(['this browser cannot decode the pictures']);
  });

  it('reconnects after a drop once it has worked, and gives up after the retries', async () => {
    const r = rig();
    r.p.start();
    r.sockets[0].msg(header({ seq: 1 }));
    await flush();
    r.sockets[0].end(1001, 'going away');
    await flush();
    expect(r.last()).toMatchObject({ phase: 'backoff', playing: false });
    r.timers.advance(600);
    expect(r.sockets.length).toBe(2);
    // The next ones fail without a picture.
    for (let i = 0; i < MAX_RETRIES; i++) {
      r.sockets[r.sockets.length - 1].end(1006);
      await flush();
      r.timers.advance(5000);
    }
    expect(r.failures.length).toBe(1);
    const n = r.sockets.length;
    r.timers.advance(20_000);
    expect(r.sockets.length).toBe(n);
  });

  it('a lost login ends it without a fallback', async () => {
    const r = rig({ session: 'login' });
    r.p.start();
    r.sockets[0].end(1006);
    await flush();
    expect(r.loggedOut).toBe(1);
    expect(r.failures).toEqual([]);
  });

  it('waits for a device that is restarting: no logout, no fallback', async () => {
    const r = rig({ session: 'unreachable' });
    r.p.start();
    r.sockets[0].msg(header({ seq: 1 }));
    await flush();
    for (let i = 0; i < MAX_RETRIES + 3; i++) {
      r.sockets[r.sockets.length - 1].end(1006);
      await flush();
      r.timers.advance(5000);
    }
    expect(r.loggedOut).toBe(0);
    expect(r.failures).toEqual([]);
    expect(r.sockets.length).toBe(MAX_RETRIES + 4);
  });

  it('destroy closes the socket and ignores late decodes', async () => {
    const r = rig();
    r.p.start();
    r.hold(true);
    const ws = r.sockets[0];
    ws.msg(header({ seq: 1 }));
    r.p.destroy();
    expect(ws.closed).toBe(true);
    r.pending.shift()!();
    await flush();
    expect(r.drawn.length).toBe(0);
    expect(r.closedBitmaps.length).toBe(1);
    expect(ws.acks()).toEqual([]);
    ws.end();
    await flush();
    expect(r.failures).toEqual([]);
  });

  describe('limits', () => {
    const msgs = (ws: FakeSocket) => ws.sent.map((x) => JSON.parse(x)).filter((m) => !('ack' in m));

    it('sends nothing without limits', async () => {
      const r = rig();
      r.p.start();
      r.sockets[0].onopen?.({});
      r.sockets[0].msg(header({ seq: 1 }));
      await flush();
      expect(msgs(r.sockets[0])).toEqual([]);
    });

    it('tells the server when the socket opens', () => {
      const r = rig();
      r.p.setLimits({ maxKbps: 500, maxFps: 10 });
      r.p.start();
      r.sockets[0].onopen?.({});
      expect(msgs(r.sockets[0])).toEqual([{ max_kbps: 500, max_fps: 10 }]);
    });

    it('also tells it at the first message when the open event was missed, once', async () => {
      const r = rig();
      r.p.setLimits({ maxKbps: 500, maxFps: 0 });
      r.p.start();
      r.sockets[0].msg(header({ seq: 1 }));
      r.sockets[0].msg(header({ seq: 2 }));
      await flush();
      expect(msgs(r.sockets[0])).toEqual([{ max_kbps: 500 }]);
    });

    it('applies a change at once, only the changed field, and removing a cap sends 0', () => {
      const r = rig();
      r.p.start();
      r.sockets[0].onopen?.({});
      r.p.setLimits({ maxKbps: 1000, maxFps: 0 });
      r.p.setLimits({ maxKbps: 1000, maxFps: 15 });
      r.p.setLimits({ maxKbps: 0, maxFps: 15 });
      r.p.setLimits({ maxKbps: 0, maxFps: 15 });
      expect(msgs(r.sockets[0])).toEqual([{ max_kbps: 1000 }, { max_fps: 15 }, { max_kbps: 0 }]);
    });

    it('repeats them on a new socket after a reconnect', async () => {
      const r = rig();
      r.p.start();
      r.sockets[0].onopen?.({});
      r.p.setLimits({ maxKbps: 300, maxFps: 5 });
      r.sockets[0].msg(header({ seq: 1 }));
      await flush();
      r.sockets[0].end(1001, 'going away');
      await flush();
      r.timers.advance(600);
      r.sockets[1].onopen?.({});
      expect(msgs(r.sockets[1])).toEqual([{ max_kbps: 300, max_fps: 5 }]);
    });

    it('a socket that is not open yet is told again once it opens', () => {
      const r = rig();
      r.p.start();
      const ws = r.sockets[0];
      ws.send = () => {
        throw new Error('InvalidStateError');
      };
      r.p.setLimits({ maxKbps: 300, maxFps: 0 });
      ws.send = FakeSocket.prototype.send;
      ws.onopen?.({});
      expect(msgs(ws)).toEqual([{ max_kbps: 300 }]);
    });

    it('reports the server cap figures', async () => {
      const r = rig();
      r.p.start();
      r.sockets[0].msg(header({ seq: 1 }));
      await flush();
      r.sockets[0].msg(JSON.stringify({ type: 'stats', max_kbps: 500, dropped_cap: 12 }));
      r.timers.advance(1000);
      const s = r.stats[r.stats.length - 1];
      expect(s.capKbps).toBe(500);
      expect(s.droppedCap).toBe(12);
    });
  });
});

describe('MjpegPlayer: pictures faster than the decoder (data channel)', () => {
  it('decodes one at a time; of those arriving meanwhile only the newest waits, the others are acked as dropped', async () => {
    const r = rig();
    r.p.start();
    const ws = r.sockets[0];
    r.hold(true);
    ws.msg(header({ seq: 1 }));
    ws.msg(header({ seq: 2 }));
    ws.msg(header({ seq: 3 }));
    ws.msg(header({ seq: 4 }));
    await flush();
    expect(r.pending.length).toBe(1); // only picture 1 is being decoded
    expect(ws.acks()).toEqual([2, 3]); // replaced while waiting
    r.pending.shift()!();
    await flush();
    expect(ws.acks()).toEqual([2, 3, 1]);
    expect(r.pending.length).toBe(1); // now picture 4
    r.pending.shift()!();
    await flush();
    expect(ws.acks()).toEqual([2, 3, 1, 4]);
    expect(r.drawn.length).toBe(2);
    r.timers.advance(1000);
    expect(r.stats[r.stats.length - 1].droppedHere).toBe(2);
  });

  it('shows the transport and the pictures dropped for a slow link from the server stats', async () => {
    const r = rig();
    r.p.start();
    r.sockets[0].msg(JSON.stringify({ type: 'stats', transport: 'datachannel', dropped_backpressure: 7, dropped_cap: 1 }));
    r.timers.advance(1000);
    expect(r.stats[r.stats.length - 1]).toMatchObject({ transport: 'datachannel', droppedBackpressure: 7, droppedCap: 1 });
  });

  it('switches to H.264 once when the tunnel is clearly too slow, not on a WebSocket', async () => {
    const r = rig();
    r.p.start();
    const ws = r.sockets[0];
    ws.msg(header({ seq: 1 }));
    await flush();
    for (let i = 0; i < 12; i++) {
      r.timers.advance(1000);
      ws.msg(JSON.stringify({ type: 'stats', transport: 'ws', dropped_backpressure: i * 10 }));
    }
    expect(r.failures).toEqual([]);
    for (let i = 0; i < GUARD_WINDOW_S + 1; i++) {
      r.timers.advance(1000);
      ws.msg(JSON.stringify({ type: 'stats', transport: 'datachannel', dropped_backpressure: i * 10, max_kbps: 0 }));
    }
    expect(r.failures.length).toBe(1);
    expect(r.failures[0]).toMatch(/too slow/);
    expect(ws.closed).toBe(true);
    ws.msg(JSON.stringify({ type: 'stats', transport: 'datachannel', dropped_backpressure: 999 }));
    expect(r.failures.length).toBe(1);
  });
});

describe('ThroughputGuard', () => {
  const dc = (bp: number, fps: number, kbps = 1000, cap = 0) => ({ transport: 'datachannel', droppedBackpressure: bp, fps, kbps, capKbps: cap });

  it('needs most of a window of starved seconds', () => {
    const g = new ThroughputGuard();
    let bp = 0;
    const out: (string | null)[] = [];
    for (let i = 0; i < 30; i++) {
      // Every third second is fine: 2 of 3 starved stays below 8 of 10.
      bp += i % 3 === 0 ? 0 : 5;
      out.push(g.update(dc(bp, 2)));
    }
    expect(out.every((x) => x === null)).toBe(true);
    const h = new ThroughputGuard();
    let n = 0;
    for (let i = 0; i < GUARD_STARVED_S + 2; i++) n = h.update(dc(i * 5, 2)) ? n + 1 : n;
    expect(n).toBe(1);
  });

  it('a still screen (no drops) or a fast enough link never counts', () => {
    const g = new ThroughputGuard();
    for (let i = 0; i < 20; i++) expect(g.update(dc(0, 0, 0))).toBeNull();
    const f = new ThroughputGuard();
    for (let i = 0; i < 20; i++) expect(f.update(dc(i * 3, 20, 20_000))).toBeNull();
  });

  it('with a cap: starved below half of it', () => {
    const g = new ThroughputGuard();
    let r: string | null = null;
    for (let i = 0; i < 12 && !r; i++) r = g.update(dc(i * 4, 3, 400, 2000));
    expect(r).toMatch(/400 of 2000 kbit\/s/);
    const ok = new ThroughputGuard();
    for (let i = 0; i < 20; i++) expect(ok.update(dc(i * 4, 3, 1500, 2000))).toBeNull();
  });
});
