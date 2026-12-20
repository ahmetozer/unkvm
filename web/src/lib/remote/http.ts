// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Ahmet OZER

// HTTP over the tunnel's `api` data channel (docs/remote.md, "api channel"): `fetch()` with the same
// signature and a real `Response`, so the page's callers do not care which way a request went.
// Request bodies are collected and sent in 16 KiB frames (at most 1 MiB, as the server allows);
// response bodies stream into the Response as their frames arrive.

import { BODY, CHUNK, END, MAX_BODY, MAX_HEAD, MAX_IN_FLIGHT, REQ, RES, RESET, decode, encode } from './frame';

/** What the client needs of an RTCDataChannel. */
export interface ChannelLike {
  readonly readyState: string;
  readonly bufferedAmount: number;
  bufferedAmountLowThreshold: number;
  send(data: Uint8Array<ArrayBuffer>): void;
  addEventListener(type: string, fn: (e: { data?: unknown }) => void): void;
  removeEventListener(type: string, fn: (e: { data?: unknown }) => void): void;
}

/**
 * A request that failed without an HTTP answer: like `fetch`, a `TypeError`, so callers that treat a
 * rejected fetch as "cannot reach the device" keep doing so. `code`: the server's RESET code
 * (`bad_request`, `busy`, `too_large`, `internal`), or `closed` (the tunnel ended) and `too_large`
 * (refused here before sending).
 */
export class TunnelError extends TypeError {
  constructor(
    readonly code: string,
    message: string,
  ) {
    super(message);
    this.name = 'TunnelError';
  }
}

/** Above this much queued in the channel, body frames wait (the server's own limit is 1 MiB unprocessed). */
const HIGH_WATER = 256 * 1024;
const NULL_BODY = new Set([101, 103, 204, 205, 304]);

interface Pending {
  resolve(r: Response): void;
  reject(e: unknown): void;
  /** The response head arrived: body frames go here. */
  body: ReadableStreamDefaultController<Uint8Array> | null;
  /** Status without a body (204...): frames are drained. */
  drain: boolean;
  done(): void;
}

function abortError(): DOMException {
  return new DOMException('The request was aborted.', 'AbortError');
}

/** Path and query of a same-origin URL or a path. */
export function pathOf(input: string | URL | Request, base = 'https://unkvm.tunnel'): string {
  const raw = typeof input === 'string' ? input : input instanceof URL ? input.href : input.url;
  const u = new URL(raw, typeof location !== 'undefined' ? location.href : base);
  return u.pathname + u.search;
}

/** The body of `init` as bytes, and the content type fetch would send with it. */
async function bodyBytes(init: RequestInit): Promise<{ bytes: Uint8Array | null; type: string | null }> {
  if (init.body == null) return { bytes: null, type: null };
  const r = new Request('https://unkvm.tunnel/', { method: 'POST', body: init.body, headers: init.headers });
  return { bytes: new Uint8Array(await r.arrayBuffer()), type: r.headers.get('content-type') };
}

export class ApiClient {
  private pending = new Map<number, Pending>();
  private nextId = 1;
  private inFlight = 0;
  private waiting: (() => void)[] = [];
  private closedWith: string | null = null;

  constructor(private ch: ChannelLike) {
    ch.bufferedAmountLowThreshold = HIGH_WATER / 2;
    ch.addEventListener('message', this.onMessage);
    ch.addEventListener('close', this.onClose);
  }

  get closed(): boolean {
    return this.closedWith !== null;
  }

  /** Ends every request in flight (the tunnel is gone). */
  close(why = 'The remote connection closed.'): void {
    if (this.closedWith !== null) return;
    this.closedWith = why;
    this.ch.removeEventListener('message', this.onMessage);
    this.ch.removeEventListener('close', this.onClose);
    const err = new TunnelError('closed', why);
    for (const p of [...this.pending.values()]) {
      p.reject(err);
      try {
        p.body?.error(err);
      } catch {
        /* already closed */
      }
    }
    this.pending.clear();
    this.waiting.splice(0).forEach((w) => w());
  }

  async fetch(input: string | URL | Request, init: RequestInit = {}): Promise<Response> {
    const signal = init.signal ?? undefined;
    if (signal?.aborted) throw abortError();
    if (this.closedWith !== null) throw new TunnelError('closed', this.closedWith);
    const { bytes, type } = await bodyBytes(init);
    if (bytes && bytes.length > MAX_BODY) {
      throw new TunnelError('too_large', `The request body is ${bytes.length} bytes; the remote connection takes at most ${MAX_BODY}.`);
    }
    const headers: [string, string][] = [];
    new Headers(init.headers).forEach((v, k) => headers.push([k, v]));
    if (type && !headers.some(([k]) => k === 'content-type')) headers.push(['content-type', type]);
    const method = (init.method ?? (input instanceof Request ? input.method : 'GET')).toUpperCase();
    const head = new TextEncoder().encode(JSON.stringify({ method, path: pathOf(input), headers }));
    if (head.length > MAX_HEAD) throw new TunnelError('too_large', 'The request head is too large for the remote connection.');

    await this.slot();
    if (this.closedWith !== null) {
      this.release();
      throw new TunnelError('closed', this.closedWith);
    }
    if (signal?.aborted) {
      this.release();
      throw abortError();
    }
    const id = this.takeId();
    return new Promise<Response>((resolve, reject) => {
      let finished = false;
      const onAbort = () => {
        if (finished) return;
        this.send(encode(RESET, 0, id));
        const e = abortError();
        const p = this.pending.get(id);
        p?.reject(e);
        try {
          p?.body?.error(e);
        } catch {
          /* closed */
        }
        p?.done();
      };
      const p: Pending = {
        resolve,
        reject,
        body: null,
        drain: false,
        done: () => {
          if (finished) return;
          finished = true;
          signal?.removeEventListener('abort', onAbort);
          if (this.pending.get(id) === p) this.pending.delete(id);
          this.release();
        },
      };
      this.pending.set(id, p);
      signal?.addEventListener('abort', onAbort, { once: true });
      this.send(encode(REQ, bytes && bytes.length ? 0 : END, id, head));
      if (bytes && bytes.length) void this.sendBody(id, bytes, () => finished);
    });
  }

  private async sendBody(id: number, bytes: Uint8Array, gone: () => boolean): Promise<void> {
    for (let at = 0; at < bytes.length; at += CHUNK) {
      if (gone() || this.closedWith !== null) return;
      await this.roomToSend();
      if (gone() || this.closedWith !== null) return;
      const end = Math.min(at + CHUNK, bytes.length);
      this.send(encode(BODY, end === bytes.length ? END : 0, id, bytes.subarray(at, end)));
    }
  }

  private roomToSend(): Promise<void> {
    if (this.ch.bufferedAmount <= HIGH_WATER) return Promise.resolve();
    return new Promise((resolve) => {
      const go = () => {
        this.ch.removeEventListener('bufferedamountlow', go);
        this.ch.removeEventListener('close', go);
        resolve();
      };
      this.ch.addEventListener('bufferedamountlow', go);
      this.ch.addEventListener('close', go);
    });
  }

  private send(b: Uint8Array): void {
    if (this.ch.readyState !== 'open') return;
    try {
      this.ch.send(b as Uint8Array<ArrayBuffer>);
    } catch {
      /* closing: the close event ends the requests */
    }
  }

  private takeId(): number {
    while (this.pending.has(this.nextId)) this.nextId = (this.nextId % 0xffffffff) + 1;
    const id = this.nextId;
    this.nextId = (this.nextId % 0xffffffff) + 1;
    return id;
  }

  private slot(): Promise<void> {
    if (this.inFlight < MAX_IN_FLIGHT) {
      this.inFlight++;
      return Promise.resolve();
    }
    return new Promise((resolve) => this.waiting.push(() => resolve()));
  }

  /** A finished request's slot goes to the next waiting one, or back to the pool. */
  private release(): void {
    const next = this.waiting.shift();
    if (next) next();
    else this.inFlight = Math.max(0, this.inFlight - 1);
  }

  private onClose = (): void => this.close();

  private onMessage = (e: { data?: unknown }): void => {
    if (!(e.data instanceof ArrayBuffer) && !(e.data instanceof Uint8Array)) return;
    const f = decode(e.data);
    if (!f) return;
    const p = this.pending.get(f.id);
    if (!p) return;
    switch (f.type) {
      case RES: {
        if (p.body || p.drain) return;
        let head: { status?: number; headers?: [string, string][] };
        try {
          head = JSON.parse(new TextDecoder().decode(f.payload));
        } catch {
          head = {};
        }
        const status = Number(head.status);
        const headers = new Headers();
        for (const [k, v] of head.headers ?? []) {
          try {
            headers.append(k, v);
          } catch {
            /* a header the browser does not allow */
          }
        }
        const okStatus = status >= 200 && status <= 599;
        if (!okStatus || NULL_BODY.has(status)) {
          p.drain = true;
          if (!okStatus) {
            p.reject(new TunnelError('bad_response', `The device sent status ${head.status}.`));
            return;
          }
          p.resolve(new Response(null, { status, headers }));
          return;
        }
        const stream = new ReadableStream<Uint8Array>({
          start: (c) => {
            p.body = c;
          },
        });
        p.resolve(new Response(stream, { status, headers }));
        return;
      }
      case BODY: {
        if (p.body) {
          if (f.payload.length) p.body.enqueue(f.payload.slice());
          if (f.flags & END) {
            p.body.close();
            p.done();
          }
        } else if (p.drain && f.flags & END) p.done();
        return;
      }
      case RESET: {
        let j: { code?: string; error?: string } = {};
        try {
          j = JSON.parse(new TextDecoder().decode(f.payload));
        } catch {
          /* no detail */
        }
        const err = new TunnelError(j.code ?? 'reset', j.error ?? `The device refused the request (${j.code ?? 'reset'}).`);
        if (p.body) {
          try {
            p.body.error(err);
          } catch {
            /* closed */
          }
        } else p.reject(err);
        p.done();
        return;
      }
    }
  };
}
