// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Ahmet OZER

// Chunks of the tunnel's `mjpeg` channel (docs/remote.md, "mjpeg channel"). The server cuts each MJPEG
// message (the 32-byte picture header of the WebSocket protocol and the JPEG) into data channel messages of
// at most 16 KiB, each with a 12-byte little-endian header: seq u32 | index u16 | count u16 | total u32.
// The channel is unordered: chunks arrive in any order, and a newer picture may complete before an older
// one. The Reassembler puts them back together and drops what is stale. Pure; pinned against the server
// (src/remote/chunk.rs) by src/remote/vectors.json.

export const CHUNK_HEADER = 12;
export const MAX_MESSAGE = 16 * 1024;
/** Largest message accepted: the server's largest JPEG (4 MiB) and its header. */
export const MAX_TOTAL = 4 * 1024 * 1024 + 256;
export const MAX_COUNT = 1024;
/** Pictures being reassembled at once; a further one ends the oldest. */
export const MAX_PENDING = 4;

export interface ChunkHeader {
  seq: number;
  index: number;
  count: number;
  total: number;
}

export function parseChunk(b: Uint8Array): { h: ChunkHeader; payload: Uint8Array } | null {
  if (b.length < CHUNK_HEADER) return null;
  const d = new DataView(b.buffer, b.byteOffset, b.byteLength);
  return {
    h: { seq: d.getUint32(0, true), index: d.getUint16(4, true), count: d.getUint16(6, true), total: d.getUint32(8, true) },
    payload: b.subarray(CHUNK_HEADER),
  };
}

/**
 * Every chunk of `message`, in order: at least one, each at most `maxMessage` bytes with its header.
 * The page cuts its camera frames this way (camerachannel.ts); for `mjpeg` the server is the sender.
 */
export function split(seq: number, message: Uint8Array, maxMessage = MAX_MESSAGE): Uint8Array<ArrayBuffer>[] {
  const stride = maxMessage - CHUNK_HEADER;
  const count = Math.max(1, Math.ceil(message.length / stride));
  const out: Uint8Array<ArrayBuffer>[] = [];
  for (let i = 0; i < count; i++) {
    const part = message.subarray(i * stride, Math.min(message.length, (i + 1) * stride));
    const c = new Uint8Array(CHUNK_HEADER + part.length);
    const d = new DataView(c.buffer);
    d.setUint32(0, seq >>> 0, true);
    d.setUint16(4, i, true);
    d.setUint16(6, count, true);
    d.setUint32(8, message.length, true);
    c.set(part, CHUNK_HEADER);
    out.push(c);
  }
  return out;
}

/** `a` is after `b` in u32 serial-number order (seq wraps). */
export const newer = (a: number, b: number): boolean => ((a - b) | 0) > 0;

export type ChunkOut = { kind: 'complete'; seq: number; data: Uint8Array<ArrayBuffer> } | { kind: 'discarded'; seq: number };

interface Partial {
  seq: number;
  count: number;
  total: number;
  chunks: (Uint8Array | undefined)[];
  have: number;
  bytes: number;
}

/**
 * The receiver. `discarded` messages will not be completed (superseded by a newer picture, too many in
 * progress, inconsistent or too large): ack them, so the server's window does not wait for them. Chunks of
 * a seq at or before the last completed (or given up) one are ignored.
 */
export class Reassembler {
  private last: number | null = null;
  private pending: Partial[] = [];

  get inProgress(): number {
    return this.pending.length;
  }

  push(msg: Uint8Array): ChunkOut[] {
    const out: ChunkOut[] = [];
    const c = parseChunk(msg);
    if (!c) return out;
    const { h, payload } = c;
    if (this.last !== null && !newer(h.seq, this.last)) return out;
    const bad = h.count === 0 || h.index >= h.count || h.count > MAX_COUNT || h.total > MAX_TOTAL;
    let i = this.pending.findIndex((p) => p.seq === h.seq);
    const consistent = i < 0 || (this.pending[i].count === h.count && this.pending[i].total === h.total);
    if (bad || !consistent) {
      if (i >= 0) this.pending.splice(i, 1);
      this.giveUp(h.seq, out);
      return out;
    }
    if (i < 0) {
      if (this.pending.length >= MAX_PENDING) {
        let oldest = 0;
        for (let k = 1; k < this.pending.length; k++) if (newer(this.pending[oldest].seq, this.pending[k].seq)) oldest = k;
        out.push({ kind: 'discarded', seq: this.pending.splice(oldest, 1)[0].seq });
      }
      this.pending.push({ seq: h.seq, count: h.count, total: h.total, chunks: new Array(h.count), have: 0, bytes: 0 });
      i = this.pending.length - 1;
    }
    const p = this.pending[i];
    if (p.chunks[h.index] !== undefined) return out; // a duplicate
    if (p.bytes + payload.length > p.total) {
      this.pending.splice(i, 1);
      this.giveUp(h.seq, out);
      return out;
    }
    p.chunks[h.index] = payload.slice();
    p.have++;
    p.bytes += payload.length;
    if (p.have < p.count) return out;
    this.pending.splice(i, 1);
    if (p.bytes !== p.total) {
      this.giveUp(p.seq, out);
      return out;
    }
    const data = new Uint8Array(p.total);
    let at = 0;
    for (const ch of p.chunks) {
      data.set(ch!, at);
      at += ch!.length;
    }
    // Older pictures still in progress are not wanted any more.
    const older = this.pending.filter((q) => !newer(q.seq, p.seq)).map((q) => q.seq);
    this.pending = this.pending.filter((q) => newer(q.seq, p.seq));
    older.sort((a, b) => (newer(a, b) ? 1 : -1));
    for (const s of older) out.push({ kind: 'discarded', seq: s });
    this.last = p.seq;
    out.push({ kind: 'complete', seq: p.seq, data });
    return out;
  }

  private giveUp(seq: number, out: ChunkOut[]): void {
    out.push({ kind: 'discarded', seq });
    if (this.last === null || newer(seq, this.last)) this.last = seq;
  }
}
