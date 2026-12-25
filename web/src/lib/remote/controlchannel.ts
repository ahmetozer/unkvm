// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Ahmet OZER

// The tunnel's `control` data channel (docs/remote.md, "control channel") behind the WebSocket shape the
// page's ControlClient uses: binary input messages out, JSON text state messages in. The channel lives as
// long as the tunnel; a ControlClient attaches and detaches. The server sends its initial state messages
// only once per login (when its loop starts), so the last of each is kept and replayed to a client that
// attaches later.

import type { ChannelLike } from './http';

/** The part of WebSocket the ControlClient uses. */
export interface SocketLike {
  readonly readyState: number;
  readonly bufferedAmount?: number;
  binaryType: string;
  send(data: BufferSource): void;
  close(): void;
  onopen: ((e: unknown) => void) | null;
  onmessage: ((e: { data: unknown }) => void) | null;
  onclose: ((e: unknown) => void) | null;
}

const OPEN = 1;
const CLOSED = 3;
/** Messages the server sends at the start of its loop; replayed to a client that attaches later. */
const KEEP = new Set(['hid', 'hid_stats', 'video', 'clients', 'input_stats']);
/** Largest client message (docs/remote.md). */
export const MAX_CONTROL_MESSAGE = 4096;

export class ControlChannel {
  private last = new Map<string, string>();
  private current: Attached | null = null;

  constructor(private ch: ChannelLike) {
    ch.addEventListener('message', this.onMessage);
    ch.addEventListener('close', this.onClose);
  }

  /** A socket for one ControlClient; a newer attach detaches the older one (it sees a close). */
  attach(): SocketLike {
    this.current?.closeFromChannel();
    const a = new Attached(this, this.ch.readyState === 'open');
    this.current = a;
    if (a.readyState === OPEN) {
      const replay = [...this.last.values()];
      setTimeout(() => {
        if (this.current !== a || a.readyState !== OPEN) return;
        a.onopen?.({});
        for (const m of replay) a.onmessage?.({ data: m });
      }, 0);
    } else setTimeout(() => a.closeFromChannel(), 0);
    return a;
  }

  /** The login ended (logout, new login on a new tunnel): nothing kept is current any more. */
  forget(): void {
    this.last.clear();
  }

  send(a: Attached, data: BufferSource): void {
    if (this.current !== a || this.ch.readyState !== 'open') return;
    const b = data instanceof ArrayBuffer ? new Uint8Array(data) : new Uint8Array(data.buffer, data.byteOffset, data.byteLength);
    if (b.length > MAX_CONTROL_MESSAGE) return;
    try {
      this.ch.send(b.slice() as Uint8Array<ArrayBuffer>);
    } catch {
      /* closing */
    }
  }

  get buffered(): number {
    return this.ch.bufferedAmount ?? 0;
  }

  detach(a: Attached): void {
    if (this.current === a) this.current = null;
  }

  private onMessage = (e: { data?: unknown }): void => {
    if (typeof e.data !== 'string') return;
    try {
      const m = JSON.parse(e.data) as { type?: string; code?: string };
      if (m.type && KEEP.has(m.type)) this.last.set(m.type, e.data);
      if (m.type === 'error' && m.code === 'login_required') this.last.clear();
    } catch {
      return;
    }
    this.current?.onmessage?.({ data: e.data });
  };

  private onClose = (): void => {
    this.ch.removeEventListener('message', this.onMessage);
    this.ch.removeEventListener('close', this.onClose);
    this.last.clear();
    this.current?.closeFromChannel();
    this.current = null;
  };
}

class Attached implements SocketLike {
  readyState: number;
  binaryType = 'arraybuffer';
  onopen: ((e: unknown) => void) | null = null;
  onmessage: ((e: { data: unknown }) => void) | null = null;
  onclose: ((e: unknown) => void) | null = null;

  constructor(
    private owner: ControlChannel,
    open: boolean,
  ) {
    this.readyState = open ? OPEN : CLOSED;
  }

  get bufferedAmount(): number {
    return this.owner.buffered;
  }

  send(data: BufferSource): void {
    if (this.readyState === OPEN) this.owner.send(this, data);
  }

  /** Like WebSocket.close(): this client is done; the channel stays for the tunnel. */
  close(): void {
    if (this.told) return;
    this.told = true;
    this.readyState = CLOSED;
    this.owner.detach(this);
    setTimeout(() => this.onclose?.({}), 0);
  }

  /** The channel ended (or a newer client took it): tell this client once, as a closed WebSocket would. */
  closeFromChannel(): void {
    if (this.told) return;
    this.told = true;
    this.readyState = CLOSED;
    this.owner.detach(this);
    this.onclose?.({});
  }
  private told = false;
}
