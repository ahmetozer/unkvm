// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Ahmet OZER

import { describe, expect, it } from 'vitest';
import { Reconnector, backoffDelay, defaults, type Timers, type Phase } from './reconnect';

function harness() {
  let now = 0;
  let nextId = 1;
  const pending = new Map<number, { at: number; fn: () => void }>();
  const timers: Timers = {
    set: (fn, ms) => {
      const id = nextId++;
      pending.set(id, { at: now + ms, fn });
      return id;
    },
    clear: (h) => void pending.delete(h as number),
  };
  const log: string[] = [];
  const phases: Phase[] = [];
  const r = new Reconnector(
    {
      start: (n) => log.push(`start${n}`),
      teardown: () => log.push('teardown'),
      change: (p) => phases.push(p),
    },
    timers,
    defaults,
  );
  const advance = (ms: number) => {
    const end = now + ms;
    for (;;) {
      const next = [...pending.entries()].filter(([, t]) => t.at <= end).sort((a, b) => a[1].at - b[1].at)[0];
      if (!next) break;
      pending.delete(next[0]);
      now = next[1].at;
      next[1].fn();
    }
    now = end;
  };
  return { r, log, phases, advance, pending };
}

describe('backoffDelay', () => {
  it('doubles and caps', () => {
    expect([0, 1, 2, 3, 4, 5, 9].map((n) => backoffDelay(n))).toEqual([500, 1000, 2000, 4000, 8000, 8000, 8000]);
  });
});

describe('Reconnector', () => {
  it('connects, and a failure tears down and retries after backoff', () => {
    const h = harness();
    h.r.start();
    expect(h.r.phase).toBe('connecting');
    h.r.up();
    expect(h.r.phase).toBe('connected');
    h.r.down('ice-failed');
    expect(h.r.phase).toBe('backoff');
    expect(h.log).toEqual(['start0', 'teardown']);
    h.advance(499);
    expect(h.r.phase).toBe('backoff');
    h.advance(1);
    expect(h.r.phase).toBe('connecting');
    expect(h.log).toEqual(['start0', 'teardown', 'start1']);
  });

  it('backs off longer on repeated failures and resets after success', () => {
    const h = harness();
    h.r.start();
    h.r.down('signalling'); // 500
    h.advance(500);
    h.r.down('signalling'); // 1000
    h.advance(999);
    expect(h.r.phase).toBe('backoff');
    h.advance(1);
    expect(h.r.phase).toBe('connecting');
    h.r.up();
    h.r.down('ice-failed');
    h.advance(500); // back to the base delay
    expect(h.r.phase).toBe('connecting');
  });

  it('a connect that never comes up times out', () => {
    const h = harness();
    h.r.start();
    h.advance(defaults.connectTimeoutMs);
    expect(h.r.phase).toBe('backoff');
    expect(h.r.reason).toBe('timeout');
  });

  it('ice-disconnected heals within the grace period', () => {
    const h = harness();
    h.r.start();
    h.r.up();
    h.r.down('ice-disconnected');
    expect(h.r.phase).toBe('connected');
    h.advance(1000);
    h.r.up(); // browser recovered
    h.advance(10000);
    expect(h.r.phase).toBe('connected');
    expect(h.log).toEqual(['start0']);
  });

  it('ice-disconnected that does not heal becomes a reconnect', () => {
    const h = harness();
    h.r.start();
    h.r.up();
    h.r.down('ice-disconnected');
    h.advance(defaults.disconnectGraceMs);
    expect(h.r.phase).toBe('backoff');
    expect(h.r.reason).toBe('ice-failed');
  });

  it('nudge retries at once, only from backoff', () => {
    const h = harness();
    h.r.start();
    h.r.up();
    h.r.nudge();
    expect(h.log).toEqual(['start0']);
    h.r.down('stale');
    h.r.nudge();
    expect(h.r.phase).toBe('connecting');
    expect(h.log).toEqual(['start0', 'teardown', 'start1']);
  });

  it('stop cancels everything and ignores later events', () => {
    const h = harness();
    h.r.start();
    h.r.down('ice-failed');
    h.r.stop();
    expect(h.r.phase).toBe('idle');
    expect(h.pending.size).toBe(0);
    h.r.down('ice-failed');
    h.r.up();
    h.advance(100000);
    expect(h.r.phase).toBe('idle');
  });
});
