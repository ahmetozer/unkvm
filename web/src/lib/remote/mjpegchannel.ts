// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Ahmet OZER

// The tunnel's `mjpeg` data channel (docs/remote.md, "mjpeg channel") behind the WebSocket shape the
// MjpegPlayer uses, so both ways of getting pictures share one decode-and-draw path (mjpeg.ts). The server
// cuts each picture into chunks (mjpegchunk.ts); here they are put back together and handed on as one
// message, header and JPEG, exactly as a WebSocket message. A picture that will not be completed (a newer
// one came first) is acked here, so the server's window does not wait for it. `{"start": true}` begins
// the stream when a player attaches, `{"stop": true}` ends it when it detaches; the channel itself lives
// as long as the tunnel. The reassembler too: seq numbers carry on across streams on one tunnel.

import type { SocketLike } from '../mjpeg';

/** The part of RTCDataChannel used here. */
export interface TextChannelLike {
  readonly readyState: string;
  binaryType?: string;
  send(data: string): void;
  addEventListener(type: string, fn: (e: { data?: unknown }) => void): void;
  removeEventListener(type: string, fn: (e: { data?: unknown }) => void): void;
}
import { Reassembler } from './mjpegchunk';

const OPEN = 1;
const CLOSED = 3;

export class MjpegChannel {
  private re = new Reassembler();
  private current: Attached | null = null;

  constructor(private ch: TextChannelLike) {
    ch.binaryType = 'arraybuffer';
    ch.addEventListener('message', this.onMessage);
    ch.addEventListener('close', this.onClose);
  }

  /** A socket for one MjpegPlayer; a newer attach detaches the older one (it sees a close). */
  attach(): SocketLike {
    this.current?.closeFromChannel('replaced');
    const a = new Attached(this, this.ch.readyState === 'open');
    this.current = a;
    setTimeout(() => {
      if (this.current !== a) return;
      if (a.readyState !== OPEN) {
        a.closeFromChannel('the connection to the device is closed');
        return;
      }
      this.sendRaw(JSON.stringify({ start: true }));
      a.onopen?.({});
    }, 0);
    return a;
  }

  /** Text to the device (acks, limits, start and stop). */
  sendRaw(s: string): void {
    if (this.ch.readyState !== 'open') return;
    try {
      this.ch.send(s);
    } catch {
      /* closing */
    }
  }

  send(a: Attached, s: string): void {
    if (this.current === a) this.sendRaw(s);
  }

  detach(a: Attached): void {
    if (this.current !== a) return;
    this.current = null;
    this.sendRaw(JSON.stringify({ stop: true }));
  }

  private ack(seq: number): void {
    this.sendRaw(JSON.stringify({ ack: seq }));
  }

  private onMessage = (e: { data?: unknown }): void => {
    const d = e.data;
    if (typeof d === 'string') {
      this.onText(d);
      return;
    }
    const bytes = d instanceof ArrayBuffer ? new Uint8Array(d) : ArrayBuffer.isView(d) ? new Uint8Array(d.buffer, d.byteOffset, d.byteLength) : null;
    if (!bytes) return;
    for (const o of this.re.push(bytes)) {
      if (o.kind === 'discarded') this.ack(o.seq);
      else if (this.current?.readyState === OPEN) this.current.onmessage?.({ data: o.data.buffer });
      else this.ack(o.seq); // nobody watches: let the server's window move on until it hears the stop
    }
  };

  private onText(t: string): void {
    let m: { type?: string; code?: string; error?: string };
    try {
      m = JSON.parse(t);
    } catch {
      return;
    }
    const a = this.current;
    if (!a) return;
    if (m.type === 'stopped') a.closeFromChannel('the device ended the stream');
    else if (m.type === 'error') a.closeFromChannel(m.code === 'login_required' ? 'login required' : (m.error ?? m.code ?? 'refused by the device'));
    else a.onmessage?.({ data: t });
  }

  private onClose = (): void => {
    this.ch.removeEventListener('message', this.onMessage);
    this.ch.removeEventListener('close', this.onClose);
    this.current?.closeFromChannel('the connection to the device was lost');
    this.current = null;
  };
}

class Attached implements SocketLike {
  readyState: number;
  binaryType = 'arraybuffer';
  onopen: ((ev: unknown) => void) | null = null;
  onmessage: ((ev: { data: unknown }) => void) | null = null;
  onclose: ((ev: { code: number; reason: string }) => void) | null = null;
  onerror: ((ev: unknown) => void) | null = null;
  private told = false;

  constructor(
    private owner: MjpegChannel,
    open: boolean,
  ) {
    this.readyState = open ? OPEN : CLOSED;
  }

  send(data: string): void {
    if (this.readyState === OPEN) this.owner.send(this, data);
  }

  /** Like WebSocket.close(): this player is done; the device is told to stop, the channel stays. */
  close(): void {
    if (this.told) return;
    this.told = true;
    this.readyState = CLOSED;
    this.owner.detach(this);
    setTimeout(() => this.onclose?.({ code: 1000, reason: '' }), 0);
  }

  /** The stream or the channel ended: tell this player once, as a closed WebSocket would. */
  closeFromChannel(reason: string): void {
    if (this.told) return;
    this.told = true;
    this.readyState = CLOSED;
    this.owner.detach(this);
    this.onclose?.({ code: 1000, reason });
  }
}
