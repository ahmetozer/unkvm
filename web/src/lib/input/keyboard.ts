// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Ahmet OZER

// Keyboard core: wire-level key state, sticky modifiers, chords and typed text. No DOM.
//
// Everything that goes to the target passes `key()`, which sends only changes (a key already
// down is not pressed again; an up for a key not down is dropped) and so always knows exactly what
// is held, which is what `releaseAll` and the sticky-modifier logic rely on.

import { type Bytes, encKey, encReleaseAll } from './protocol';
import { strokesFor, strokeFor } from './text';

export type Sticky = 'off' | 'once' | 'locked';
export const MODIFIERS = ['ControlLeft', 'AltLeft', 'MetaLeft', 'ShiftLeft'] as const;
const MOD_SET = new Set<string>([
  'ControlLeft', 'ControlRight', 'AltLeft', 'AltRight', 'MetaLeft', 'MetaRight', 'ShiftLeft', 'ShiftRight',
]);
export const isModifierCode = (c: string) => MOD_SET.has(c);

export type Send = (msg: Bytes) => void;

export class KeyboardCore {
  private ids = new Map<string, number>();
  private held = new Set<string>();
  private sticky = new Map<string, Sticky>();
  private listeners = new Set<(s: Record<string, Sticky>) => void>();

  constructor(private send: Send) {}

  /** `/api/keymap` keys array: index = wire id. */
  setKeymap(keys: string[]): void {
    this.ids = new Map(keys.map((k, i) => [k, i]));
  }
  hasKey(code: string): boolean {
    return this.ids.has(code);
  }
  heldCodes(): string[] {
    return [...this.held];
  }

  /** Subscribe to the sticky-modifier state (called at once and on every change). */
  subscribe(fn: (s: Record<string, Sticky>) => void): () => void {
    this.listeners.add(fn);
    fn(this.stickyState());
    return () => this.listeners.delete(fn);
  }
  stickyState(): Record<string, Sticky> {
    return Object.fromEntries(MODIFIERS.map((m) => [m, this.sticky.get(m) ?? 'off']));
  }
  private emit() {
    const s = this.stickyState();
    this.listeners.forEach((f) => f(s));
  }

  /** Raw press or release; true if something was sent. */
  key(code: string, down: boolean): boolean {
    const id = this.ids.get(code);
    if (id === undefined) return false;
    if (down === this.held.has(code)) return false;
    if (down) this.held.add(code);
    else this.held.delete(code);
    this.send(encKey(id, down));
    return true;
  }

  /** A key from a physical keyboard. Sticky "once" modifiers are used up by the next non-modifier key. */
  physical(code: string, down: boolean): boolean {
    if (code === 'CapsLock') {
      // Browsers report CapsLock down only when turning it on and up only when turning it off (macOS);
      // a full tap per event toggles the target's state the same way.
      if (!down) return false;
      this.key(code, true);
      this.key(code, false);
      return true;
    }
    const sent = this.key(code, down);
    if (!down && !isModifierCode(code)) this.useUpOnce();
    return sent;
  }

  /** macOS never sends keyup for other keys while Meta is held; call when Meta is released. */
  releaseNonModifiers(): void {
    for (const c of [...this.held]) if (!isModifierCode(c)) this.key(c, false);
  }

  /** Tap a modifier button: off -> once -> locked -> off. */
  tapModifier(code: string): void {
    const cur = this.sticky.get(code) ?? 'off';
    if (cur === 'off') {
      this.sticky.set(code, 'once');
      this.key(code, true);
    } else if (cur === 'once') {
      this.sticky.set(code, 'locked');
    } else {
      this.sticky.delete(code);
      this.key(code, false);
    }
    this.emit();
  }

  private useUpOnce(): void {
    let changed = false;
    for (const [c, s] of [...this.sticky]) {
      if (s === 'once') {
        this.sticky.delete(c);
        this.key(c, false);
        changed = true;
      }
    }
    if (changed) this.emit();
  }

  /** Tap one key (on-screen bar), with the sticky modifiers held around it. */
  press(code: string): void {
    this.key(code, true);
    this.key(code, false);
    this.useUpOnce();
  }

  /** Hold all of `codes` in order, release in reverse (Ctrl+Alt+Del). */
  chord(codes: string[]): void {
    for (const c of codes) this.key(c, true);
    for (const c of [...codes].reverse()) this.key(c, false);
    this.useUpOnce();
  }

  /** Type text (US layout). Uses Shift only when it is not already held. Returns characters skipped. */
  type(text: string): number {
    const { strokes, skipped } = strokesFor(text);
    for (const s of strokes) this.stroke(s.code, s.shift);
    return skipped;
  }

  /** Type one character from a soft keyboard; false if it is not on a US keyboard. */
  typeChar(ch: string): boolean {
    const s = strokeFor(ch);
    if (!s) return false;
    this.stroke(s.code, s.shift);
    return true;
  }

  private stroke(code: string, shift: boolean): void {
    const needShift = shift && !this.held.has('ShiftLeft') && !this.held.has('ShiftRight');
    if (needShift) this.key('ShiftLeft', true);
    this.key(code, true);
    this.key(code, false);
    if (needShift) this.key('ShiftLeft', false);
    this.useUpOnce();
  }

  /** Release everything (blur, tab hidden, socket lost). Also tells the server. */
  releaseAll(sendToServer = true): void {
    this.held.clear();
    const had = this.sticky.size > 0;
    this.sticky.clear();
    if (sendToServer) this.send(encReleaseAll());
    if (had) this.emit();
  }
}
