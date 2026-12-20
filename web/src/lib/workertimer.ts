// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Ahmet OZER

// setTimeout/clearTimeout that keep their pace while the page is hidden. A background tab's
// timers run at most once a second (Chrome, Safari), which made the camera send one frame a
// second while the user looked at another window. The timers run in a dedicated worker
// (timer.worker.ts, same origin: the CSP allows it); without workers, or if the worker fails,
// the page's own timers are used.

export interface Timers {
  setTimer: (fn: () => void, ms: number) => unknown;
  clearTimer: (t: unknown) => void;
}

export interface WorkerLike {
  postMessage: (m: unknown) => void;
  onmessage: ((e: MessageEvent) => void) | null;
  onerror: ((e: Event) => void) | null;
}

export const pageTimers: Timers = {
  setTimer: (fn, ms) => setTimeout(fn, ms),
  clearTimer: (t) => clearTimeout(t as ReturnType<typeof setTimeout>),
};

/** Worker timers (`make` creates the worker; `fallback` is used without one). */
export function workerTimers(make: () => WorkerLike | null, fallback: Timers = pageTimers): Timers {
  let w: WorkerLike | null = null;
  try {
    w = make();
  } catch {
    w = null;
  }
  if (!w) return fallback;
  const worker = w;
  let broken = false;
  let next = 1;
  /** Pending timers: callback, due time, and the fallback timer once broken. */
  const pending = new Map<number, { fn: () => void; due: number; fb: unknown }>();
  worker.onmessage = (e: MessageEvent) => {
    const id = e.data as number;
    const p = pending.get(id);
    if (!p || p.fb !== null) return;
    pending.delete(id);
    p.fn();
  };
  worker.onerror = () => {
    if (broken) return;
    broken = true;
    const now = Date.now();
    for (const [id, p] of pending) {
      p.fb = fallback.setTimer(() => {
        pending.delete(id);
        p.fn();
      }, Math.max(0, p.due - now));
    }
  };
  return {
    setTimer: (fn, ms) => {
      const id = next++;
      if (broken) {
        const p = { fn, due: 0, fb: null as unknown };
        p.fb = fallback.setTimer(() => {
          pending.delete(id);
          fn();
        }, ms);
        pending.set(id, p);
        return id;
      }
      pending.set(id, { fn, due: Date.now() + ms, fb: null });
      worker.postMessage({ id, ms });
      return id;
    },
    clearTimer: (t) => {
      if (typeof t !== 'number') return;
      const p = pending.get(t);
      if (!p) return;
      pending.delete(t);
      if (p.fb !== null) fallback.clearTimer(p.fb);
      else worker.postMessage({ id: t, ms: null });
    },
  };
}

/** The page's worker timers (one worker, shared). */
let shared: Timers | null = null;
export function backgroundTimers(): Timers {
  if (!shared) {
    shared = workerTimers(() =>
      typeof Worker === 'function' ? (new Worker(new URL('./timer.worker.ts', import.meta.url), { type: 'module' }) as unknown as WorkerLike) : null,
    );
  }
  return shared;
}
