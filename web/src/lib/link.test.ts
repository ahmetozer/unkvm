// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Ahmet OZER

import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { BACKOFF_MS, HOME_TIMEOUT_MS, Link, defaultHomeCheck, type LinkDeps, type LinkState } from './link';
import { DialError, type Tunnel } from './remote/dial';
import type { StoredRecord } from './remote/record';

const REC = { version: 1, candidates: [{ protocol: 'udp', ip: '203.0.113.7', port: 1 }] } as unknown as StoredRecord;

function fakeTunnel() {
  let close: ((why: string) => void) | null = null;
  let alive = true;
  const t = {
    api: { fetch: vi.fn(async () => new Response('tunnel')) },
    control: { attach: vi.fn() },
    openedAt: 0,
    alive: () => alive,
    onClose: (cb: (why: string) => void) => {
      close = cb;
      return () => {};
    },
    close: vi.fn(() => {
      alive = false;
      close?.('Closed.');
    }),
  };
  return { t: t as unknown as Tunnel, drop: () => ((alive = false), close?.('The connection to the device was lost.')), raw: t };
}

function setup(o: { home?: boolean[]; record?: StoredRecord | null; dials?: (() => Promise<Tunnel>)[]; status?: { enabled: boolean; reason: string | null; checkedAt?: number } } = {}) {
  const home = [...(o.home ?? [false])];
  const dials = [...(o.dials ?? [])];
  const noted: { ok: boolean; detail: string }[] = [];
  let visible = true;
  const deps: LinkDeps = {
    homeCheck: vi.fn(async () => (home.length > 1 ? home.shift()! : home[0])),
    loadRecord: vi.fn(async () => (o.record === undefined ? REC : o.record)),
    serverStatus: vi.fn(async () => (o.status ? { checkedAt: 0, ...o.status } : null)),
    dial: vi.fn(async () => {
      const d = dials.length > 1 ? dials.shift()! : dials[0];
      if (!d) throw new DialError('timeout', 'The device did not answer.');
      return d();
    }),
    noteDial: (r) => void noted.push(r),
    now: () => Date.now(),
    setTimer: (fn, ms) => setTimeout(fn, ms),
    clearTimer: (t) => clearTimeout(t as ReturnType<typeof setTimeout>),
    visible: () => visible,
  };
  const l = new Link(deps);
  const states: LinkState[] = [];
  l.state.subscribe((s) => states.push(s));
  return { l, deps, noted, states, setVisible: (v: boolean) => (visible = v) };
}

const flush = async () => {
  for (let i = 0; i < 10; i++) await Promise.resolve();
};

describe('transport selection', () => {
  beforeEach(() => {
    vi.useFakeTimers();
  });
  afterEach(() => {
    vi.useRealTimers();
  });

  it('home answers: direct, no dial; request() is plain fetch', async () => {
    const { l, deps } = setup({ home: [true] });
    const f = vi.spyOn(globalThis, 'fetch').mockResolvedValue(new Response('direct'));
    l.start();
    expect((await l.settled()).kind).toBe('direct');
    expect(deps.dial).not.toHaveBeenCalled();
    expect(await (await l.request('/api/x')).text()).toBe('direct');
    f.mockRestore();
  });

  it('home silent: dials the record; request() goes through the tunnel', async () => {
    const tun = fakeTunnel();
    const { l, deps, noted } = setup({ dials: [async () => tun.t] });
    l.start();
    const s = await l.settled();
    expect(s.kind).toBe('remote');
    expect(s.tunnelEpoch).toBe(1);
    expect(deps.homeCheck).toHaveBeenCalledOnce();
    expect(await (await l.request('/api/session')).text()).toBe('tunnel');
    expect(noted[0].ok).toBe(true);
  });

  it('no record: unreachable with the reason; disabled when the device said remote access is off', async () => {
    const a = setup({ record: null });
    a.l.start();
    const s = await a.l.settled();
    expect([s.kind, s.reason]).toEqual(['unreachable', 'no-record']);
    expect(a.deps.dial).not.toHaveBeenCalled();
    const b = setup({ record: null, status: { enabled: false, reason: 'remote.enabled is false' } });
    b.l.start();
    const t = await b.l.settled();
    expect(t.reason).toBe('disabled');
    expect(t.detail).toContain('remote.enabled is false');
  });

  it('a failed dial after remote access was turned off (newer STATUS): reason disabled, still retrying', async () => {
    const rec = { ...REC, savedAt: 1000 } as StoredRecord;
    const a = setup({ record: rec, status: { enabled: false, reason: 'turned off in Settings', checkedAt: 2000 } });
    a.l.start();
    const s = await a.l.settled();
    expect(a.deps.dial).toHaveBeenCalledTimes(1);
    expect([s.kind, s.reason]).toEqual(['unreachable', 'disabled']);
    expect(s.detail).toContain('turned off in Settings');
    expect(s.retryAt).not.toBeNull();
    // an older "off" (the record was saved after it) is not believed: the dial failed for another reason
    const b = setup({ record: rec, status: { enabled: false, reason: 'x', checkedAt: 500 } });
    b.l.start();
    expect((await b.l.settled()).reason).toBe('failed');
  });

  it('a failing dial retries after 1, 3, 10, 30, 60, 60 s, home first each time', async () => {
    const { l, deps, noted } = setup();
    l.start();
    await l.settled();
    expect(l.current.reason).toBe('failed');
    const waits: number[] = [];
    for (let i = 0; i < 6; i++) {
      const at = l.current.retryAt! - Date.now();
      waits.push(at);
      await vi.advanceTimersByTimeAsync(at);
      await flush();
    }
    expect(waits).toEqual([...BACKOFF_MS, 60_000]);
    expect(deps.homeCheck).toHaveBeenCalledTimes(7);
    expect(deps.dial).toHaveBeenCalledTimes(7);
    expect(noted.every((n) => !n.ok)).toBe(true);
  });

  it('Retry resets the backoff; a hidden page waits until shown', async () => {
    const tun = fakeTunnel();
    let n = 0;
    const { l, deps, setVisible } = setup({
      dials: [
        async () => {
          n++;
          if (n < 3) throw new DialError('timeout', 'no');
          return tun.t;
        },
      ],
    });
    l.start();
    await l.settled();
    setVisible(false);
    await vi.advanceTimersByTimeAsync(BACKOFF_MS[0]);
    expect(deps.dial).toHaveBeenCalledTimes(1); // hidden: no dial
    setVisible(true);
    l.retryNow();
    await flush();
    await l.settled();
    expect(deps.dial).toHaveBeenCalledTimes(2);
    expect(l.current.retryAt! - Date.now()).toBe(BACKOFF_MS[0]); // reset to the first step
    l.retryNow();
    expect((await l.settled()).kind).toBe('remote');
  });

  it('the tunnel drops: connecting, a new dial at once, a new epoch (a new login)', async () => {
    const one = fakeTunnel();
    const two = fakeTunnel();
    const { l, states } = setup({ dials: [async () => one.t, async () => two.t] });
    l.start();
    await l.settled();
    one.drop();
    expect(l.current.kind).toBe('connecting');
    expect(l.current.detail).toContain('lost');
    const s = await l.settled();
    expect(s.kind).toBe('remote');
    expect(s.tunnelEpoch).toBe(2);
    expect(l.tunnel).toBe(two.t);
    expect(states.map((x) => x.kind)).toContain('connecting');
  });

  it('back home after a drop: direct, the tunnel is not redialled', async () => {
    const one = fakeTunnel();
    const { l, deps } = setup({ home: [false, true], dials: [async () => one.t] });
    l.start();
    await l.settled();
    one.drop();
    expect((await l.settled()).kind).toBe('direct');
    expect(deps.dial).toHaveBeenCalledTimes(1);
    expect(l.tunnel).toBeNull();
  });

  it('direct, then the origin stops answering (left home): recheck dials', async () => {
    const tun = fakeTunnel();
    const { l } = setup({ home: [true, false], dials: [async () => tun.t] });
    l.start();
    expect((await l.settled()).kind).toBe('direct');
    l.recheck();
    expect((await l.settled()).kind).toBe('remote');
  });

  it('no WebRTC: unreachable and no retry timer', async () => {
    const { l } = setup({
      dials: [
        async () => {
          throw new DialError('no-webrtc', 'This browser has no WebRTC.');
        },
      ],
    });
    l.start();
    const s = await l.settled();
    expect(s.reason).toBe('no-webrtc');
    expect(s.retryAt).toBeNull();
  });

  it('stop closes the tunnel and does nothing more', async () => {
    const tun = fakeTunnel();
    const { l, deps } = setup({ dials: [async () => tun.t] });
    l.start();
    await l.settled();
    l.stop();
    expect(tun.raw.close).toHaveBeenCalled();
    l.retryNow();
    await vi.advanceTimersByTimeAsync(120_000);
    expect(deps.dial).toHaveBeenCalledTimes(1);
  });

  it('network change with a dead tunnel redials', async () => {
    const one = fakeTunnel();
    const two = fakeTunnel();
    const { l } = setup({ dials: [async () => one.t, async () => two.t] });
    l.start();
    await l.settled();
    (one.raw as { alive: () => boolean }).alive = () => false;
    l.networkChanged();
    expect((await l.settled()).tunnelEpoch).toBe(2);
  });

  it('home check: any answer below 500 counts; a hang counts as no after the timeout', async () => {
    const f = vi.spyOn(globalThis, 'fetch');
    f.mockResolvedValueOnce(new Response('', { status: 401 }));
    expect(await defaultHomeCheck(new AbortController().signal)).toBe(true);
    f.mockResolvedValueOnce(new Response('', { status: 502 }));
    expect(await defaultHomeCheck(new AbortController().signal)).toBe(false);
    f.mockImplementationOnce(
      (_u, init) =>
        new Promise((_, reject) => (init!.signal as AbortSignal).addEventListener('abort', () => reject(new DOMException('aborted', 'AbortError')))),
    );
    const p = defaultHomeCheck(new AbortController().signal);
    await vi.advanceTimersByTimeAsync(HOME_TIMEOUT_MS);
    expect(await p).toBe(false);
    f.mockRestore();
  });
});
