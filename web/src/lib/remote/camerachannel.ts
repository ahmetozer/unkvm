// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Ahmet OZER

// The tunnel's `camera` data channel (negotiated id 4) behind the WebSocket shape the page's camera
// sender uses (camera.ts), so direct and remote share one sender. Text goes as it is; each binary frame
// (the 24-byte camera header and the JPEG) is cut into chunks of at most 16 KiB with the 12-byte header
// of the `mjpeg` channel (mjpegchunk.ts), sent in order on this ordered, reliable channel. The chunk seq
// is the frame's own seq (its header, offset 8). The channel lives as long as the tunnel; a socket ends
// with `{"stop": true}` (closing equals stop), and the channel closing closes the socket.

import { MAX_MESSAGE, split } from './mjpegchunk';

/** What the camera sender needs of a WebSocket (a real one when direct, `CameraChannel.attach()` when remote). */
export interface CameraSocket {
  binaryType: string;
  readyState: number;
  /** Bytes queued to send (WebSocket or data channel). */
  readonly bufferedAmount: number;
  onopen: ((ev: unknown) => void) | null;
  onmessage: ((ev: { data: unknown }) => void) | null;
  onclose: ((ev: { code: number; reason: string }) => void) | null;
  onerror: ((ev: unknown) => void) | null;
  send(data: string | Uint8Array<ArrayBuffer>): void;
  close(): void;
}

/** The part of RTCDataChannel used here. */
export interface CameraChannelLike {
  readonly readyState: string;
  readonly bufferedAmount: number;
  binaryType?: string;
  send(data: string): void;
  send(data: Uint8Array<ArrayBuffer>): void;
  addEventListener(type: string, fn: (e: { data?: unknown }) => void): void;
  removeEventListener(type: string, fn: (e: { data?: unknown }) => void): void;
}

const OPEN = 1;
const CLOSED = 3;
/** Offset of the frame's seq in the camera frame header. */
const SEQ_AT = 8;

export class CameraChannel {
  private current: CameraAttached | null = null;

  constructor(
    private ch: CameraChannelLike,
    private maxMessage = MAX_MESSAGE,
  ) {
    ch.binaryType = 'arraybuffer';
    ch.addEventListener('message', this.onMessage);
    ch.addEventListener('close', this.onClose);
  }

  get bufferedAmount(): number {
    return this.ch.bufferedAmount;
  }

  /** A socket for the camera sender; a newer attach closes the older one. */
  attach(): CameraSocket {
    this.current?.closeFromChannel('replaced');
    const a = new CameraAttached(this, this.ch.readyState === 'open');
    this.current = a;
    setTimeout(() => {
      if (this.current !== a) return;
      if (a.readyState !== OPEN) a.closeFromChannel('the connection to the device is closed');
      else a.onopen?.({});
    }, 0);
    return a;
  }

  private raw(d: string | Uint8Array<ArrayBuffer>): void {
    if (this.ch.readyState !== 'open') return;
    try {
      if (typeof d === 'string') this.ch.send(d);
      else this.ch.send(d);
    } catch {
      /* closing */
    }
  }

  send(a: CameraAttached, d: string | Uint8Array<ArrayBuffer>): void {
    if (this.current !== a) return;
    if (typeof d === 'string') {
      this.raw(d);
      return;
    }
    const seq = d.length >= SEQ_AT + 4 ? new DataView(d.buffer, d.byteOffset, d.byteLength).getUint32(SEQ_AT, true) : 0;
    for (const c of split(seq, d, this.maxMessage)) this.raw(c);
  }

  detach(a: CameraAttached): void {
    if (this.current !== a) return;
    this.current = null;
    this.raw(JSON.stringify({ stop: true }));
  }

  private onMessage = (e: { data?: unknown }): void => {
    // The device sends text only (state, acks, stopped, error).
    if (typeof e.data === 'string' && this.current?.readyState === OPEN) this.current.onmessage?.({ data: e.data });
  };

  private onClose = (): void => {
    this.ch.removeEventListener('message', this.onMessage);
    this.ch.removeEventListener('close', this.onClose);
    const a = this.current;
    this.current = null;
    a?.closeFromChannel('the connection to the device was lost');
  };
}

class CameraAttached implements CameraSocket {
  readyState: number;
  binaryType = 'arraybuffer';
  onopen: ((ev: unknown) => void) | null = null;
  onmessage: ((ev: { data: unknown }) => void) | null = null;
  onclose: ((ev: { code: number; reason: string }) => void) | null = null;
  onerror: ((ev: unknown) => void) | null = null;
  private told = false;

  constructor(
    private owner: CameraChannel,
    open: boolean,
  ) {
    this.readyState = open ? OPEN : CLOSED;
  }

  get bufferedAmount(): number {
    return this.readyState === OPEN ? this.owner.bufferedAmount : 0;
  }

  send(data: string | Uint8Array<ArrayBuffer>): void {
    if (this.readyState === OPEN) this.owner.send(this, data);
  }

  /** Like WebSocket.close(): the device is told to stop, the channel stays. */
  close(): void {
    if (this.told) return;
    this.told = true;
    this.readyState = CLOSED;
    this.owner.detach(this);
    setTimeout(() => this.onclose?.({ code: 1000, reason: '' }), 0);
  }

  closeFromChannel(reason: string): void {
    if (this.told) return;
    this.told = true;
    this.readyState = CLOSED;
    this.owner.detach(this);
    this.onclose?.({ code: 1000, reason });
  }
}
