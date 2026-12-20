// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Ahmet OZER

import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { ControlClient, PROBE_MS, STALE_MS } from './control';
import type { SocketLike } from './remote/controlchannel';

class FakeSocket {
  binaryType = 'blob';
  readyState = 0;
  onopen: (() => void) | null = null;
  onmessage: ((ev: { data: unknown }) => void) | null = null;
  onclose: ((ev: { code: number; reason: string }) => void) | null = null;
  onerror: (() => void) | null = null;
  send() {}
  close() {}
  open() {
    this.readyState = 1;
    this.onopen?.();
  }
  end() {
    this.readyState = 3;
    this.onclose?.({ code: 1006, reason: '' });
  }
}

function rig(session: () => 'ok' | 'login' | 'setup' | 'unreachable') {
  const sockets: FakeSocket[] = [];
  let loggedOut = 0;
  const c = new ControlClient({
    checkSession: async () => session(),
    onLoggedOut: () => loggedOut++,
    open: () => {
      const s = new FakeSocket();
      sockets.push(s);
      return s as unknown as SocketLike;
    },
  });
  return {
    c,
    sockets,
    get loggedOut() {
      return loggedOut;
    },
  };
}

beforeEach(() => {
  vi.stubGlobal('location', { protocol: 'https:', host: 'kvm.test' });
});

afterEach(() => {
  vi.useRealTimers();
  vi.unstubAllGlobals();
});

describe('ControlClient reconnect', () => {
  it('keeps the login and reconnects while the device restarts', async () => {
    vi.useFakeTimers();
    let state: 'ok' | 'unreachable' = 'unreachable';
    const r = rig(() => state);
    r.c.start();
    r.sockets[0].open();
    for (let i = 0; i < 5; i++) {
      r.sockets[r.sockets.length - 1].end();
      await vi.advanceTimersByTimeAsync(60_000);
    }
    expect(r.loggedOut).toBe(0);
    expect(r.sockets.length).toBe(6);
    // Back up, the saved login still valid: it connects again.
    state = 'ok';
    r.sockets[5].open();
    expect(r.loggedOut).toBe(0);
    r.c.stop();
  });

  it('a lost login is reported once and not retried', async () => {
    vi.useFakeTimers();
    const r = rig(() => 'login');
    r.c.start();
    r.sockets[0].open();
    r.sockets[0].end();
    await vi.advanceTimersByTimeAsync(60_000);
    expect(r.loggedOut).toBe(1);
    expect(r.sockets.length).toBe(1);
    r.c.stop();
  });
});

describe('ControlClient liveness', () => {
  it('drops a socket that stays open but delivers nothing, and connects again', async () => {
    vi.useFakeTimers();
    const r = rig(() => 'ok');
    let open = false;
    r.c.state.subscribe((s) => (open = s.open));
    r.c.start();
    r.sockets[0].open();
    // Answers flow: kept.
    for (let i = 0; i < 4; i++) {
      await vi.advanceTimersByTimeAsync(5000);
      r.sockets[0].onmessage?.({ data: '{"type":"pong","t":0}' });
    }
    expect(r.sockets.length).toBe(1);
    // Silence (the network under the socket is gone, no close event ever comes).
    await vi.advanceTimersByTimeAsync(STALE_MS + 5000);
    expect(open).toBe(false);
    await vi.advanceTimersByTimeAsync(60_000);
    expect(r.sockets.length).toBe(2);
    r.sockets[1].open();
    expect(open).toBe(true);
    r.c.stop();
  });

  it('a check (the page visible again) drops a socket whose ping is not answered', async () => {
    vi.useFakeTimers();
    const r = rig(() => 'ok');
    r.c.start();
    r.sockets[0].open();
    r.c.check();
    r.sockets[0].onmessage?.({ data: '{"type":"pong","t":0}' });
    await vi.advanceTimersByTimeAsync(PROBE_MS + 10);
    expect(r.sockets.length).toBe(1);
    r.c.check();
    await vi.advanceTimersByTimeAsync(PROBE_MS + 10);
    await vi.advanceTimersByTimeAsync(60_000);
    expect(r.sockets.length).toBe(2);
    r.c.stop();
  });
});
