// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Ahmet OZER

import { describe, expect, it, vi } from 'vitest';
import { workerTimers, type Timers, type WorkerLike } from './workertimer';

class FakeWorker implements WorkerLike {
  sent: { id: number; ms: number | null }[] = [];
  onmessage: ((e: MessageEvent) => void) | null = null;
  onerror: ((e: Event) => void) | null = null;
  postMessage(m: unknown) {
    this.sent.push(m as { id: number; ms: number | null });
  }
  fire(id: number) {
    this.onmessage?.({ data: id } as MessageEvent);
  }
}

describe('worker timers', () => {
  it('run callbacks when the worker says, and clear in the worker', () => {
    const w = new FakeWorker();
    const t = workerTimers(() => w);
    const a = vi.fn();
    const b = vi.fn();
    const ida = t.setTimer(a, 66);
    const idb = t.setTimer(b, 1000);
    expect(w.sent).toEqual([
      { id: ida, ms: 66 },
      { id: idb, ms: 1000 },
    ]);
    w.fire(ida as number);
    expect(a).toHaveBeenCalledTimes(1);
    w.fire(ida as number); // once only
    expect(a).toHaveBeenCalledTimes(1);
    t.clearTimer(idb);
    expect(w.sent[2]).toEqual({ id: idb, ms: null });
    w.fire(idb as number);
    expect(b).not.toHaveBeenCalled();
  });

  it('fall back to the page timers without a worker or when it fails', () => {
    const fb: Timers & { calls: [() => void, number][] } = {
      calls: [],
      setTimer(fn, ms) {
        this.calls.push([fn, ms]);
        return this.calls.length;
      },
      clearTimer: vi.fn(),
    };
    expect(workerTimers(() => null, fb)).toBe(fb);
    expect(
      workerTimers(() => {
        throw new Error('CSP');
      }, fb),
    ).toBe(fb);
    const w = new FakeWorker();
    const t = workerTimers(() => w, fb);
    const a = vi.fn();
    t.setTimer(a, 50);
    w.onerror?.(new Event('error'));
    expect(fb.calls.length).toBe(1);
    fb.calls[0][0]();
    expect(a).toHaveBeenCalledTimes(1);
    const b = vi.fn();
    const idb = t.setTimer(b, 10);
    expect(fb.calls.length).toBe(2);
    t.clearTimer(idb);
    expect(fb.clearTimer).toHaveBeenCalledWith(2);
  });
});
