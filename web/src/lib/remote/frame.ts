// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Ahmet OZER

// Frames of the `api` channel (docs/remote.md, "api channel"): one per data channel message,
// `type u8 | flags u8 | id u32 big-endian | payload`. `src/remote/frame.rs` is the server's side.

export const HEADER = 6;
export const REQ = 0x01;
export const BODY = 0x02;
export const RES = 0x03;
export const RESET = 0x04;
/** Last frame of this direction of the request. */
export const END = 0x01;

/** Body bytes per frame (the server sends at most this; the browser should too). */
export const CHUNK = 16 * 1024;
/** Request head (JSON) limit. */
export const MAX_HEAD = 16 * 1024;
/** Request body limit per request. */
export const MAX_BODY = 1024 * 1024;
/** Requests in flight per tunnel; the server answers more with `busy`. */
export const MAX_IN_FLIGHT = 8;

export interface Frame {
  type: number;
  flags: number;
  id: number;
  payload: Uint8Array;
}

export function encode(type: number, flags: number, id: number, payload: Uint8Array = new Uint8Array(0)): Uint8Array {
  const b = new Uint8Array(HEADER + payload.length);
  b[0] = type;
  b[1] = flags;
  new DataView(b.buffer).setUint32(2, id >>> 0);
  b.set(payload, HEADER);
  return b;
}

/** null for a message shorter than the header. */
export function decode(data: ArrayBuffer | Uint8Array): Frame | null {
  const b = data instanceof Uint8Array ? data : new Uint8Array(data);
  if (b.length < HEADER) return null;
  return {
    type: b[0],
    flags: b[1],
    id: new DataView(b.buffer, b.byteOffset, b.byteLength).getUint32(2),
    payload: b.subarray(HEADER),
  };
}
