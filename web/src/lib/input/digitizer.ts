// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Ahmet OZER

// Pen and touch as the target's USB digitizer (docs/digitizer.md, "Wire contract"): the binary
// messages 8 (pen samples) and 9 (touch frames), the state behind them, and the sender. Pure: the
// DOM glue is index.ts, which also maps client positions to the picture.

import { Tuning, type TouchChoice, type TouchMode } from './config';
import { normToWire, type Bytes } from './protocol';
import type { Pt } from './geometry';

/** `hid.digitizer` of the control channel; null or absent: the device has no digitizer. */
export interface DigitizerCaps { pen: boolean; touch: boolean; contacts: number }

export const PenFlag = { tip: 1, barrel: 2, eraser: 4, inRange: 8, invert: 16 } as const;

export interface PenSample {
  flags: number;
  /** Wire position, -32768..32767 over the picture. */
  x: number;
  y: number;
  pressure: number;
  tiltX: number;
  tiltY: number;
}

export interface Contact { id: number; tip: boolean; x: number; y: number }

export const PEN_MAX_SAMPLES = 32;
export const TOUCH_MAX_CONTACTS = 10;

export function encPen(samples: PenSample[]): Bytes {
  const v = new DataView(new ArrayBuffer(1 + 9 * samples.length));
  v.setUint8(0, 8);
  samples.forEach((s, i) => {
    const at = 1 + 9 * i;
    v.setUint8(at, s.flags);
    v.setInt16(at + 1, s.x);
    v.setInt16(at + 3, s.y);
    v.setUint16(at + 5, s.pressure);
    v.setInt8(at + 7, s.tiltX);
    v.setInt8(at + 8, s.tiltY);
  });
  return new Uint8Array(v.buffer);
}

export function encTouch(contacts: Contact[]): Bytes {
  const v = new DataView(new ArrayBuffer(2 + 6 * contacts.length));
  v.setUint8(0, 9);
  v.setUint8(1, contacts.length);
  contacts.forEach((c, i) => {
    const at = 2 + 6 * i;
    v.setUint8(at, c.id);
    v.setUint8(at + 1, c.tip ? 1 : 0);
    v.setInt16(at + 2, c.x);
    v.setInt16(at + 4, c.y);
  });
  return new Uint8Array(v.buffer);
}

/** The fields of a pen PointerEvent that are used. */
export interface PenEventLike {
  clientX: number;
  clientY: number;
  buttons: number;
  pressure?: number;
  tiltX?: number;
  tiltY?: number;
  altitudeAngle?: number;
  azimuthAngle?: number;
}

const DEG = 180 / Math.PI;
const tiltClamp = (v: number) => Math.max(-90, Math.min(90, Math.round(v))) || 0;

/** tiltX/tiltY in degrees, from the event's tilt or else its altitude and azimuth angles. */
export function tiltOf(e: PenEventLike): { x: number; y: number } {
  const { tiltX = 0, tiltY = 0, altitudeAngle: alt, azimuthAngle: az = 0 } = e;
  // Browsers without the angles report an upright pen (altitude pi/2), which gives 0, 0.
  if (tiltX || tiltY || alt === undefined || alt >= Math.PI / 2 - 1e-3) return { x: tiltClamp(tiltX), y: tiltClamp(tiltY) };
  const t = Math.tan(Math.max(0, alt));
  // cos/sin of a right angle are not exactly 0: without this a flat pen would read 90 on both axes.
  const axis = (v: number) => (Math.abs(v) < 1e-6 ? 0 : Math.atan2(v, t) * DEG);
  return { x: tiltClamp(axis(Math.cos(az))), y: tiltClamp(axis(Math.sin(az))) };
}

/** One sample of a pen over the picture; `n` is the position normalised to the picture. */
export function penSample(e: PenEventLike, n: Pt): PenSample {
  const pressure = Math.max(0, Math.min(1, e.pressure ?? 0));
  const inverted = (e.buttons & 32) !== 0;
  let flags: number = PenFlag.inRange;
  if (e.buttons & 2) flags |= PenFlag.barrel;
  if (inverted) flags |= PenFlag.invert;
  // The eraser end: invert while it hovers, invert + eraser while it presses; the tip stays off.
  if (inverted && pressure > 0) flags |= PenFlag.eraser;
  if (!inverted && e.buttons & 1) flags |= PenFlag.tip;
  const tilt = tiltOf(e);
  return {
    flags,
    x: normToWire(n.x),
    y: normToWire(n.y),
    pressure: flags & PenFlag.tip || flags & PenFlag.eraser ? Math.round(pressure * 65535) : 0,
    tiltX: tilt.x,
    tiltY: tilt.y,
  };
}

/** The pen as the device knows it: in range or not, and where it was last. */
export class PenState {
  private last: PenSample | null = null;

  get inRange(): boolean {
    return this.last !== null;
  }

  /** The tip or the eraser is down. */
  get pressing(): boolean {
    return !!this.last && (this.last.flags & (PenFlag.tip | PenFlag.eraser)) !== 0;
  }

  /**
   * The samples to send for these pen events. `inside`: over the picture. A hovering pen off the
   * picture is out of range; a pressing one keeps its stroke, pinned to the edge.
   */
  samples(events: PenEventLike[], map: (e: PenEventLike) => { n: Pt; inside: boolean }): PenSample[] {
    const out: PenSample[] = [];
    for (const e of events) {
      const { n, inside } = map(e);
      if (!inside && !(e.buttons & 33)) out.push(...this.leave());
      else out.push((this.last = penSample(e, n)));
    }
    return out;
  }

  /** Out of range at the last position (nothing when it already is). */
  leave(): PenSample[] {
    const l = this.last;
    this.last = null;
    return l ? [{ flags: 0, x: l.x, y: l.y, pressure: 0, tiltX: 0, tiltY: 0 }] : [];
  }

  /** Forget without sending (the socket closed: the device lifts the pen itself). */
  reset(): void {
    this.last = null;
  }
}

export interface Frame {
  contacts: Contact[];
  /** A finger went down or up: the frame must not be merged away. */
  change: boolean;
}

/** Fingers by pointerId, each in the lowest free contact slot from down to up. */
export class TouchState {
  private fingers = new Map<number, Contact>();

  get size(): number {
    return this.fingers.size;
  }
  has(pointerId: number): boolean {
    return this.fingers.has(pointerId);
  }

  private all(): Contact[] {
    return [...this.fingers.values()].map((c) => ({ ...c }));
  }

  /** `max`: the contacts the device reports; a finger beyond that is ignored until it lifts. */
  down(pointerId: number, x: number, y: number, max: number): Frame[] {
    // The same pointerId again: its lift was lost.
    const out = this.up(pointerId);
    if (this.fingers.size >= Math.min(max, TOUCH_MAX_CONTACTS)) return out;
    const used = new Set([...this.fingers.values()].map((c) => c.id));
    let id = 0;
    while (used.has(id)) id++;
    this.fingers.set(pointerId, { id, tip: true, x, y });
    out.push({ contacts: this.all(), change: true });
    return out;
  }

  move(pointerId: number, x: number, y: number): Frame[] {
    const c = this.fingers.get(pointerId);
    if (!c || (c.x === x && c.y === y)) return [];
    c.x = x;
    c.y = y;
    return [{ contacts: this.all(), change: false }];
  }

  /** The finger lifted (or was cancelled): it appears once more with tip off. */
  up(pointerId: number, x?: number, y?: number): Frame[] {
    const c = this.fingers.get(pointerId);
    if (!c) return [];
    this.fingers.delete(pointerId);
    const lifted = { id: c.id, tip: false, x: x ?? c.x, y: y ?? c.y };
    return [{ contacts: [...this.all(), lifted], change: true }];
  }

  /**
   * Every finger up, each listed once with tip off (one frame), and the pointerIds they had (to
   * ignore until they lift). Nothing when none is down.
   */
  liftEach(): { frames: Frame[]; pointerIds: number[] } {
    if (this.fingers.size === 0) return { frames: [], pointerIds: [] };
    const pointerIds = [...this.fingers.keys()];
    const contacts = this.all().map((c) => ({ ...c, tip: false }));
    this.fingers.clear();
    return { frames: [{ contacts, change: true }], pointerIds };
  }

  /** Every finger up at once (nothing when none is down). */
  liftAll(): Frame[] {
    if (this.fingers.size === 0) return [];
    this.fingers.clear();
    return [{ contacts: [], change: true }];
  }

  reset(): void {
    this.fingers.clear();
  }
}

/**
 * Palm rejection for the touchscreen: while the pen is near (in range or touching), and for a
 * grace period after it leaves, fingers that come down are ignored, and they stay ignored until
 * they lift, even when the grace period ends first (a palm resting on the screen does not start
 * a touch in the middle of the next stroke). Fingers already down when the pen arrives are to be
 * lifted by the caller (`pen()` says when) and are ignored from then on too.
 */
export class PalmRejection {
  enabled = true;
  private near = false;
  private lastPenAt = -Infinity;
  private leftAt = -Infinity;
  private ignored = new Set<number>();

  constructor(
    private now: () => number = () => performance.now(),
    private graceMs: number = Tuning.PALM_GRACE_MS,
    private staleMs: number = Tuning.PALM_PEN_STALE_MS,
  ) {}

  private penNear(t: number): boolean {
    return this.near && t < this.lastPenAt + this.staleMs;
  }

  /** Touch is held off now: the pen is near or left less than the grace period ago. */
  get blocking(): boolean {
    if (!this.enabled) return false;
    const t = this.now();
    // A stale pen left when it fell silent.
    const gone = this.near ? this.lastPenAt + this.staleMs : this.leftAt;
    return this.penNear(t) || t < gone + this.graceMs;
  }

  /**
   * A pen event; `near`: in range or touching. True when the pen just came near and rejection is
   * on: the fingers down now are to be lifted (and passed to `ignore`).
   */
  pen(near: boolean): boolean {
    const t = this.now();
    const was = this.penNear(t);
    if (near) {
      this.near = true;
      this.lastPenAt = t;
    } else if (this.near) {
      this.near = false;
      this.leftAt = Math.min(t, this.lastPenAt + this.staleMs);
    }
    return this.enabled && near && !was;
  }

  /** A finger came down: true to send it, false to ignore it until it lifts. */
  down(pointerId: number): boolean {
    this.ignored.delete(pointerId); // the same id again: its lift was lost
    if (!this.blocking) return true;
    this.ignored.add(pointerId);
    return false;
  }

  /** Ignore these fingers until they lift (they were lifted on the target when the pen came). */
  ignore(pointerIds: number[]): void {
    for (const id of pointerIds) this.ignored.add(id);
  }

  ignores(pointerId: number): boolean {
    return this.ignored.has(pointerId);
  }

  /** The finger lifted; true when it was ignored (nothing to send). */
  up(pointerId: number): boolean {
    return this.ignored.delete(pointerId);
  }

  /** Forget the ignored fingers (every finger was lifted or lost). */
  forgetFingers(): void {
    this.ignored.clear();
  }

  /** Forget the pen and the fingers (release-all, socket closed). */
  reset(): void {
    this.ignored.clear();
    this.near = false;
    this.lastPenAt = -Infinity;
    this.leftAt = -Infinity;
  }
}

type Queued = { pen: PenSample } | { frame: Frame };

export interface DigitizerLink {
  send(msg: Bytes): void;
  /** The socket still has earlier bytes to send. */
  backlogged(): boolean;
}

/**
 * Sends at once. Only while the socket is backlogged do samples wait, and moves merge: the newest
 * wins. A change of the pen's flags and a finger going down or up are always kept, in order.
 */
export class DigitizerSender {
  private queue: Queued[] = [];
  private sentPenFlags = 0;
  private timer: ReturnType<typeof setTimeout> | null = null;

  constructor(private link: DigitizerLink) {}

  private waiting(): boolean {
    return this.timer !== null || this.link.backlogged();
  }

  pen(samples: PenSample[]): void {
    const waiting = this.waiting();
    for (const s of samples) {
      const n = this.queue.length;
      const last = this.queue[n - 1];
      if (waiting && last && 'pen' in last && last.pen.flags === s.flags && this.penFlagsBefore(n - 1) === s.flags) {
        this.queue[n - 1] = { pen: s };
      } else this.queue.push({ pen: s });
    }
    this.pump();
  }

  touch(frames: Frame[]): void {
    const waiting = this.waiting();
    for (const f of frames) {
      const last = this.queue[this.queue.length - 1];
      if (waiting && !f.change && last && 'frame' in last && !last.frame.change) {
        this.queue[this.queue.length - 1] = { frame: f };
      } else this.queue.push({ frame: f });
    }
    this.pump();
  }

  private penFlagsBefore(i: number): number {
    for (let j = i - 1; j >= 0; j--) {
      const q = this.queue[j];
      if ('pen' in q) return q.pen.flags;
    }
    return this.sentPenFlags;
  }

  private pump(): void {
    if (this.timer !== null) return;
    if (this.queue.length === 0) return;
    if (this.link.backlogged()) {
      this.timer = setTimeout(() => {
        this.timer = null;
        this.pump();
      }, Tuning.DIGI_BACKLOG_RETRY_MS);
      return;
    }
    this.flush();
  }

  /** Send everything waiting now, backlogged or not (before a release-all). */
  flush(): void {
    if (this.timer !== null) clearTimeout(this.timer);
    this.timer = null;
    let pens: PenSample[] = [];
    const sendPens = () => {
      if (!pens.length) return;
      this.sentPenFlags = pens[pens.length - 1].flags;
      this.link.send(encPen(pens));
      pens = [];
    };
    for (const q of this.queue.splice(0)) {
      if ('pen' in q) {
        pens.push(q.pen);
        if (pens.length === PEN_MAX_SAMPLES) sendPens();
      } else {
        sendPens();
        this.link.send(encTouch(q.frame.contacts));
      }
    }
    sendPens();
  }

  /** Forget what waits. */
  reset(): void {
    if (this.timer !== null) clearTimeout(this.timer);
    this.timer = null;
    this.queue = [];
    this.sentPenFlags = 0;
  }
}

/**
 * What touch does: the chosen mode, or what the device allows. Touchscreen needs a touch
 * digitizer (else `fallback`); Direct needs an absolute pointer (else it acts as Touchpad).
 */
export function effectiveTouch(choice: TouchChoice, fallback: TouchMode, caps: DigitizerCaps | null | undefined, absolute: boolean): TouchChoice {
  if (choice === 'touchscreen' && caps?.touch) return 'touchscreen';
  if (!absolute) return 'touchpad';
  return choice === 'touchscreen' ? fallback : choice;
}
