// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Ahmet OZER

// A data channel for tests: what the page sends is handed to `peer`, and `deliver` plays the device.

import type { ChannelLike } from './http';

type Fn = (e: { data?: unknown }) => void;

export class FakeChannel implements ChannelLike {
  readyState = 'open';
  bufferedAmount = 0;
  bufferedAmountLowThreshold = 0;
  sent: (Uint8Array | string)[] = [];
  private fns = new Map<string, Set<Fn>>();
  /** Called with every message the page sends. */
  peer: ((data: Uint8Array) => void) | null = null;

  binaryType = 'arraybuffer';
  send(data: Uint8Array | string): void {
    if (this.readyState !== 'open') throw new Error('not open');
    if (typeof data === 'string') {
      this.sent.push(data);
      return;
    }
    const copy = data.slice();
    this.sent.push(copy);
    this.peer?.(copy);
  }
  addEventListener(type: string, fn: Fn): void {
    if (!this.fns.has(type)) this.fns.set(type, new Set());
    this.fns.get(type)!.add(fn);
  }
  removeEventListener(type: string, fn: Fn): void {
    this.fns.get(type)?.delete(fn);
  }
  emit(type: string, e: { data?: unknown } = {}): void {
    for (const f of [...(this.fns.get(type) ?? [])]) f(e);
  }
  /** A message from the device. */
  deliver(data: Uint8Array | string): void {
    this.emit('message', { data: typeof data === 'string' ? data : (data.slice().buffer as ArrayBuffer) });
  }
  close(): void {
    this.readyState = 'closed';
    this.emit('close');
  }
  listeners(type: string): number {
    return this.fns.get(type)?.size ?? 0;
  }
}
