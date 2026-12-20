// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Ahmet OZER

// Tell the device about problems only the browser can see, so its log names them
// (POST /api/client-log). Best effort: never throws, never awaits.

import { request } from './link';

export type ReportKind = 'input-attach' | 'window-error' | 'touch' | 'pointer' | 'video-stall' | 'video';
export type Reporter = (kind: ReportKind, message: string) => void;

/** One line for an exception: `Name: message`, then the first stack frame if there is one. */
export function errorText(e: unknown): string {
  if (e instanceof Error) {
    const frame = (e.stack ?? '')
      .split('\n')
      .map((l) => l.trim())
      .find((l) => l && !l.startsWith(`${e.name}:`) && l !== e.message);
    return `${e.name}: ${e.message}${frame ? ` (${frame})` : ''}`;
  }
  try {
    return String(e);
  } catch {
    return 'unknown error';
  }
}

/** Posts to the device. `maxPerPage` caps how many reports one page load sends. */
export function serverReporter(maxPerPage = 20, post: typeof fetch = (input, init) => request(String(input), init)): Reporter {
  let sent = 0;
  return (kind, message) => {
    if (sent >= maxPerPage) return;
    sent++;
    try {
      void post('/api/client-log', {
        method: 'POST',
        credentials: 'same-origin',
        keepalive: true,
        headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify({ kind, message: message.slice(0, 1000) }),
      }).catch(() => {});
    } catch {
      /* fetch itself missing or throwing: nothing else to do */
    }
  };
}
