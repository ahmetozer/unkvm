// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Ahmet OZER

// Mouse output: frame-coalesced sender and the virtual-cursor model that works with either HID mouse mode.
//
// The page drives EITHER the absolute or the relative pointer (`hid.mouse_absolute`: an MCU backend
// silently drops the other kind; the USB gadget has both and Settings > Input chooses), so we always
// pick the message type from that flag:
//
//   backend absolute: pointAt(p) sends the position; moveBy(d) moves a virtual cursor (normalised 0..1,
//                     kept here) by d / picture size and sends the new absolute position.
//   backend relative: moveBy(d) sends the delta converted to remote pixels
//                     (css px * remotePixelsPerCssPx); pointAt(p) has no meaning (no way to know where
//                     the target's cursor is) and is treated as "move from the last point to p",
//                     which is what desktop mice need when pointer lock is unavailable.
//
// The virtual cursor is tracked in both modes (in relative mode it is only an estimate that starts at the
// centre and is clamped to the picture) so the view can follow it and a mode switch continues from there.

import { Tuning } from './config';
import { type Bytes, encAbsolute, encButton, encRelative, encWheel, normToWire } from './protocol';
import { clientToNorm, pictureRect, type Pt, type Rect, type Size, type View } from './geometry';

export type Send = (msg: Bytes) => void;

export interface Frame { schedule(fn: () => void): unknown; cancel(h: unknown): void }
export const rafFrame: Frame = {
  schedule: (fn) => requestAnimationFrame(fn),
  cancel: (h) => cancelAnimationFrame(h as number),
};

/** Accumulates mouse motion and wheel and sends it at most once per frame; buttons flush first so order holds. */
export class MouseSender {
  private abs: Pt | null = null;
  private rx = 0;
  private ry = 0;
  private wheelAcc = 0;
  private handle: unknown = null;

  constructor(private send: Send, private frame: Frame = rafFrame) {}

  moveAbs(nx: number, ny: number): void {
    this.abs = { x: nx, y: ny };
    this.schedule();
  }
  /** Relative motion in remote pixels (fractions are carried over). */
  moveRel(dx: number, dy: number): void {
    this.rx += dx;
    this.ry += dy;
    this.schedule();
  }
  /** Wheel ticks, positive = up (USB HID convention), fractions are carried over. */
  wheel(ticks: number): void {
    this.wheelAcc += ticks;
    this.schedule();
  }
  button(button: number, down: boolean): void {
    this.flush();
    this.send(encButton(button, down));
  }

  private schedule(): void {
    if (this.handle === null) {
      this.handle = this.frame.schedule(() => {
        this.handle = null;
        this.flush();
      });
    }
  }

  /** Send everything pending now (also called before any key or button so order is kept). */
  flush(): void {
    if (this.handle !== null) {
      this.frame.cancel(this.handle);
      this.handle = null;
    }
    if (this.abs) {
      this.send(encAbsolute(normToWire(this.abs.x), normToWire(this.abs.y)));
      this.abs = null;
    }
    const ix = Math.trunc(this.rx);
    const iy = Math.trunc(this.ry);
    if (ix || iy) {
      this.rx -= ix;
      this.ry -= iy;
      for (const m of encRelative(ix, iy)) this.send(m);
    }
    const w = Math.trunc(this.wheelAcc);
    if (w) {
      this.wheelAcc -= w;
      let left = w;
      while (left) {
        const step = Math.max(-Tuning.REL_MAX_STEP, Math.min(Tuning.REL_MAX_STEP, left));
        this.send(encWheel(step));
        left -= step;
      }
    }
  }

  /** Forget pending motion (after release-all). */
  reset(): void {
    if (this.handle !== null) this.frame.cancel(this.handle);
    this.handle = null;
    this.abs = null;
    this.rx = this.ry = this.wheelAcc = 0;
  }
}

export interface Geometry { surface: Rect; video: Size; view: View }

export class MouseModel {
  /** Backend takes absolute positions (true) or relative moves (false). */
  absolute = true;
  /** Virtual cursor, normalised picture coordinates. */
  cursor: Pt = { x: 0.5, y: 0.5 };
  private lastClient: Pt | null = null;

  constructor(private out: MouseSender, private geo: () => Geometry) {}

  /** Move to a client-space point (desktop pointer, direct touch). */
  pointAt(p: Pt): void {
    const g = this.geo();
    const n = clientToNorm(p, g.surface, g.video, g.view, true);
    if (this.absolute) {
      this.cursor = n;
      this.lastClient = p;
      this.out.moveAbs(n.x, n.y);
    } else {
      // No way to place a relative cursor: move by the pointer's own travel.
      if (this.lastClient) {
        this.moveRemote((p.x - this.lastClient.x) * Tuning.REL_MOUSE_GAIN, (p.y - this.lastClient.y) * Tuning.REL_MOUSE_GAIN);
      }
      this.lastClient = p;
    }
  }

  /** Forget the last pointer position (pointer left the page or lock changed) so the next move is not a jump. */
  breakTrack(): void {
    this.lastClient = null;
  }

  /** Move by a delta in css px (touchpad, locked mouse). */
  moveBy(dx: number, dy: number): void {
    const g = this.geo();
    const r = pictureRect(g.surface, g.video, g.view);
    if (!(r.width > 0 && r.height > 0)) return;
    this.cursor = {
      x: Math.max(0, Math.min(1, this.cursor.x + dx / r.width)),
      y: Math.max(0, Math.min(1, this.cursor.y + dy / r.height)),
    };
    if (this.absolute) {
      this.out.moveAbs(this.cursor.x, this.cursor.y);
    } else {
      this.out.moveRel(dx * this.remotePerCss(r, g.video), dy * this.remotePerCss(r, g.video));
    }
  }

  /**
   * Relative backend, desktop mouse: move by `dx, dy` remote pixels as they are (1 css px of mouse travel = 1 remote
   * pixel, like a real mouse), independent of how small the picture is drawn. A no-op on an absolute backend.
   */
  moveRemote(dx: number, dy: number): void {
    if (this.absolute) return;
    const g = this.geo();
    const r = pictureRect(g.surface, g.video, g.view);
    const k = g.video.width > 0 && r.width > 0 ? r.width / g.video.width : 1;
    this.cursor = {
      x: Math.max(0, Math.min(1, this.cursor.x + (dx * k) / (r.width || 1))),
      y: Math.max(0, Math.min(1, this.cursor.y + (dy * k) / (r.height || 1))),
    };
    this.out.moveRel(dx, dy);
  }

  /** Remote pixels per css px of the displayed picture (1 when the remote size is unknown). */
  private remotePerCss(r: Rect, video: Size): number {
    return video.width > 0 ? video.width / r.width : 1;
  }
}

/** Touchpad pointer acceleration: slow movement is damped for precision, fast movement amplified. */
export function gainFor(speedPxPerMs: number): number {
  return Math.max(Tuning.GAIN_MIN, Math.min(Tuning.GAIN_MAX, Tuning.GAIN_MIN + speedPxPerMs * Tuning.GAIN_SLOPE));
}

/** Desktop wheel event to ticks (positive = up). deltaMode: 0 pixels, 1 lines, 2 pages. */
export function wheelTicks(deltaY: number, deltaMode: number): number {
  const perTick = deltaMode === 0 ? Tuning.WHEEL_PX_PER_TICK : Tuning.WHEEL_LINES_PER_TICK;
  const pages = deltaMode === 2 ? 10 : 1; // a page is about ten lines
  return (-deltaY * pages) / perTick;
}

/** DOM `button` (0 left, 1 middle, 2 right, 3 back, 4 forward) to the wire button, or null. */
export function wireButton(domButton: number): number | null {
  return ({ 0: 0, 1: 2, 2: 1, 3: 3, 4: 4 } as Record<number, number>)[domButton] ?? null;
}

/** DOM `buttons` bit (1 left, 2 right, 4 middle, 8 back, 16 forward) per wire button, in wire order. */
const BUTTON_BITS = [1, 2, 4, 8, 16];

/** DOM `buttons` mask to the wire buttons it holds. */
export function wireButtons(mask: number): Set<number> {
  const out = new Set<number>();
  BUTTON_BITS.forEach((bit, wire) => {
    if (mask & bit) out.add(wire);
  });
  return out;
}
