// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Ahmet OZER

// Touch gesture recognizer: Pointer Events (touch only) in, mouse/view actions out. No DOM.
//
// Touchpad mode
//   one finger drag ............ moveBy (with acceleration)
//   tap ........................ left click
//   double-tap, hold + drag .... left button held while dragging (second touch within DOUBLE_TAP_MS of a tap)
//   two-finger tap ............. right click
//   two-finger drag ............ scroll (vertical)
//   two-finger pinch ........... zoom the local view (nothing sent)
//   three-finger drag .......... pan the local view
// Direct mode
//   tap ........................ pointAt + left click where touched
//   long press (no movement) ... pointAt + right click
//   one finger drag ............ left button down at the touch point, follows the finger (select, move windows)
//   two-finger / three-finger .. as above
// Thresholds are in config.ts (Tuning).

import { Tuning, type TouchMode } from './config';
import { gainFor } from './mouse';

export interface GestureSink {
  moveBy(dx: number, dy: number): void;
  pointAt(x: number, y: number): void;
  button(button: number, down: boolean): void;
  /** Vertical finger travel in px, positive = fingers moved down. */
  scroll(dyPx: number): void;
  /** Zoom factor around a client point, plus the centroid's own travel (client px). */
  pinch(factor: number, ax: number, ay: number, panX: number, panY: number): void;
  pan(dx: number, dy: number): void;
  haptic?(ms: number): void;
}

export interface Env {
  setTimeout(fn: () => void, ms: number): unknown;
  clearTimeout(h: unknown): void;
}
const realEnv: Env = {
  setTimeout: (fn, ms) => setTimeout(fn, ms),
  clearTimeout: (h) => clearTimeout(h as ReturnType<typeof setTimeout>),
};

interface Finger { x0: number; y0: number; x: number; y: number; t0: number; lastT: number }

const LEFT = 0;
const RIGHT = 1;
const dist = (ax: number, ay: number, bx: number, by: number) => Math.hypot(ax - bx, ay - by);

type Phase = 'idle' | 'one' | 'two' | 'multi' | 'ignore';

export class GestureRecognizer {
  /** Mode for gestures that start from now on. */
  mode: TouchMode = 'touchpad';

  private fingers = new Map<number, Finger>();
  private phase: Phase = 'idle';
  private gmode: TouchMode = 'touchpad';
  private lastTap: { x: number; y: number; t: number } | null = null;

  // one finger
  private armed = false;
  private moved = false;
  private dragging = false;
  private longFired = false;
  private longTimer: unknown = null;
  // two fingers
  private joinOk = false;
  private tJoin = 0;
  private lock: 'scroll' | 'pinch' | null = null;
  private d0 = 0;
  private c0 = { x: 0, y: 0 };
  private lastC = { x: 0, y: 0 };
  private lastD = 0;

  constructor(private sink: GestureSink, private env: Env = realEnv) {}

  down(id: number, x: number, y: number, t: number): void {
    this.fingers.set(id, { x0: x, y0: y, x, y, t0: t, lastT: t });
    const n = this.fingers.size;
    if (this.phase === 'ignore') return;
    if (n === 1) {
      this.phase = 'one';
      this.gmode = this.mode;
      this.moved = false;
      this.longFired = false;
      this.armed =
        !!this.lastTap && t - this.lastTap.t <= Tuning.DOUBLE_TAP_MS &&
        dist(this.lastTap.x, this.lastTap.y, x, y) <= Tuning.DOUBLE_TAP_RADIUS;
      this.lastTap = null;
      if (this.gmode === 'direct') {
        this.longTimer = this.env.setTimeout(() => this.longPress(id), Tuning.LONG_PRESS_MS);
      }
    } else if (n === 2) {
      const first = [...this.fingers.values()][0];
      this.endOne();
      this.phase = 'two';
      this.joinOk = !this.movedBefore(first) && t - first.t0 <= Tuning.TWO_FINGER_JOIN_MS;
      this.tJoin = t;
      this.lock = null;
      const [a, b] = [...this.fingers.values()];
      this.d0 = this.lastD = dist(a.x, a.y, b.x, b.y);
      this.c0 = this.lastC = centroid([a, b]);
    } else {
      this.phase = 'multi';
      this.lastC = centroid([...this.fingers.values()]);
    }
  }

  move(id: number, x: number, y: number, t: number): void {
    const f = this.fingers.get(id);
    if (!f) return;
    const px = f.x;
    const py = f.y;
    const dt = Math.max(1, t - f.lastT);
    f.x = x;
    f.y = y;
    f.lastT = t;
    switch (this.phase) {
      case 'one':
        this.moveOne(f, px, py, dt);
        break;
      case 'two':
        this.moveTwo();
        break;
      case 'multi': {
        const c = centroid([...this.fingers.values()]);
        this.sink.pan(c.x - this.lastC.x, c.y - this.lastC.y);
        this.lastC = c;
        break;
      }
    }
  }

  up(id: number, t: number): void {
    const f = this.fingers.get(id);
    if (!f) return;
    const phase = this.phase;
    this.fingers.delete(id);
    if (phase === 'one') {
      this.finishOne(f, t);
      this.phase = 'idle';
    } else if (phase === 'two') {
      if (this.lock === null && this.joinOk && t - this.tJoin <= Tuning.TWO_FINGER_TAP_MAX_MS) {
        const rest = [...this.fingers.values()][0];
        const c = rest ? { x: (rest.x + f.x) / 2, y: (rest.y + f.y) / 2 } : { x: f.x, y: f.y };
        if (this.gmode === 'direct') this.sink.pointAt(c.x, c.y);
        this.sink.button(RIGHT, true);
        this.sink.button(RIGHT, false);
      }
      this.phase = 'ignore';
    } else if (phase === 'multi' && this.fingers.size < 3) {
      this.phase = 'ignore';
    }
    if (this.fingers.size === 0) this.phase = 'idle';
  }

  /** Every finger of the gesture in progress had its last event at or before `t` (false with none). */
  idleSince(t: number): boolean {
    if (this.fingers.size === 0) return false;
    for (const f of this.fingers.values()) if (f.lastT > t) return false;
    return true;
  }

  /** Fingers down and not yet up. */
  get size(): number {
    return this.fingers.size;
  }

  /** A finger of a gesture in progress (down and not yet up). */
  has(id: number): boolean {
    return this.fingers.has(id);
  }

  /** The system took the touch away (palm rejection, alert): drop everything, release a held button. */
  cancel(): void {
    this.endOne();
    this.fingers.clear();
    this.phase = 'idle';
    this.lastTap = null;
  }

  // --- one finger ---
  private moveOne(f: Finger, px: number, py: number, dt: number): void {
    if (this.longFired) return;
    if (!this.moved) {
      if (dist(f.x0, f.y0, f.x, f.y) <= Tuning.TAP_SLOP) return;
      this.moved = true;
      this.clearLong();
      if (this.gmode === 'touchpad') {
        if (this.armed) {
          this.sink.button(LEFT, true);
          this.dragging = true;
        }
        this.accel(f.x - f.x0, f.y - f.y0, dist(f.x0, f.y0, f.x, f.y) / Math.max(1, f.lastT - f.t0));
      } else {
        this.sink.pointAt(f.x0, f.y0);
        this.sink.button(LEFT, true);
        this.dragging = true;
        this.sink.pointAt(f.x, f.y);
      }
      return;
    }
    if (this.gmode === 'touchpad') {
      this.accel(f.x - px, f.y - py, dist(px, py, f.x, f.y) / dt);
    } else {
      this.sink.pointAt(f.x, f.y);
    }
  }

  private accel(dx: number, dy: number, speed: number): void {
    const g = gainFor(speed);
    this.sink.moveBy(dx * g, dy * g);
  }

  private finishOne(f: Finger, t: number): void {
    this.clearLong();
    if (this.dragging) {
      this.sink.button(LEFT, false);
      this.dragging = false;
      return;
    }
    if (!this.moved && !this.longFired && t - f.t0 <= Tuning.TAP_MAX_MS) {
      if (this.gmode === 'direct') this.sink.pointAt(f.x, f.y);
      this.sink.button(LEFT, true);
      this.sink.button(LEFT, false);
      this.lastTap = this.armed ? null : { x: f.x, y: f.y, t };
    }
  }

  private longPress(id: number): void {
    this.longTimer = null;
    const f = this.fingers.get(id);
    if (!f || this.phase !== 'one' || this.moved) return;
    this.longFired = true;
    this.sink.pointAt(f.x, f.y);
    this.sink.button(RIGHT, true);
    this.sink.button(RIGHT, false);
    if (Tuning.HAPTIC_MS > 0) this.sink.haptic?.(Tuning.HAPTIC_MS);
  }

  private clearLong(): void {
    if (this.longTimer !== null) this.env.clearTimeout(this.longTimer);
    this.longTimer = null;
  }

  /** Stop any one-finger gesture in progress (second finger arrived, cancel). */
  private endOne(): void {
    this.clearLong();
    if (this.dragging) this.sink.button(LEFT, false);
    this.dragging = false;
  }

  private movedBefore(f: Finger): boolean {
    return this.moved || this.longFired || dist(f.x0, f.y0, f.x, f.y) > Tuning.TAP_SLOP;
  }

  // --- two fingers ---
  private moveTwo(): void {
    const [a, b] = [...this.fingers.values()];
    if (!a || !b) return;
    const d = dist(a.x, a.y, b.x, b.y);
    const c = centroid([a, b]);
    if (this.lock === null) {
      const dd = Math.abs(d - this.d0) / Tuning.PINCH_SLOP;
      const dc = dist(c.x, c.y, this.c0.x, this.c0.y) / Tuning.SCROLL_SLOP;
      if (dd < 1 && dc < 1) return;
      this.lock = dd >= dc ? 'pinch' : 'scroll';
      this.lastD = this.d0;
      this.lastC = this.c0;
    }
    if (this.lock === 'scroll') {
      this.sink.scroll(c.y - this.lastC.y);
    } else if (this.lastD > 0) {
      this.sink.pinch(d / this.lastD, c.x, c.y, c.x - this.lastC.x, c.y - this.lastC.y);
    }
    this.lastC = c;
    this.lastD = d;
  }
}

function centroid(fs: Finger[]): { x: number; y: number } {
  let x = 0;
  let y = 0;
  for (const f of fs) {
    x += f.x;
    y += f.y;
  }
  return { x: x / fs.length, y: y / fs.length };
}
