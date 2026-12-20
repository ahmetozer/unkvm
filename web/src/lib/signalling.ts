// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Ahmet OZER

// Offer request details, kept pure so they can be unit-tested: the per-page client id and how an
// error response from /api/webrtc/offer is turned into a message and a retry decision.

/** A random id for this page load (1 to 64 chars). */
export function newClientId(c: Partial<Crypto> | undefined = globalThis.crypto): string {
  if (c?.randomUUID) {
    try {
      return c.randomUUID();
    } catch {
      /* not a secure context: fall through */
    }
  }
  const b = new Uint8Array(16);
  if (c?.getRandomValues) c.getRandomValues(b);
  else for (let i = 0; i < b.length; i++) b[i] = Math.floor(Math.random() * 256);
  return [...b].map((x) => x.toString(16).padStart(2, '0')).join('');
}

export function offerBody(d: { type: string; sdp?: string }, clientId: string): string {
  return JSON.stringify({ type: d.type, sdp: d.sdp, client_id: clientId });
}

export interface OfferFailure {
  message: string;
  /** Retrying automatically would only make things worse. */
  fatal: boolean;
}

/** HTTP 429: the server's session limit. Everything else keeps the normal backoff. */
export function offerFailure(status: number, serverMessage?: string): OfferFailure {
  if (status === 429) {
    return {
      fatal: true,
      message: `Too many video sessions are open (${serverMessage ?? 'limit reached'}). Close another tab or browser showing this device, then reload this page.`,
    };
  }
  return { fatal: false, message: serverMessage ?? `Video request failed (${status}).` };
}
