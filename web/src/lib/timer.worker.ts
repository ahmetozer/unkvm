// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Ahmet OZER

// Timers for a hidden page (workertimer.ts): a dedicated worker's timers are not throttled to
// once a second as a background tab's are. Messages: {id, ms} sets, {id, ms: null} clears;
// the worker answers with the id when a timer fires.
const timers = new Map<number, ReturnType<typeof setTimeout>>();
const out = self as unknown as { postMessage: (m: unknown) => void };

self.onmessage = (e: MessageEvent<{ id: number; ms: number | null }>) => {
  const { id, ms } = e.data;
  const old = timers.get(id);
  if (old !== undefined) {
    clearTimeout(old);
    timers.delete(id);
  }
  if (ms === null) return;
  timers.set(
    id,
    setTimeout(() => {
      timers.delete(id);
      out.postMessage(id);
    }, ms),
  );
};
