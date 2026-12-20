// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Ahmet OZER

import { describe, expect, it } from 'vitest';
import { Tuning } from './config';
import { GestureRecognizer, type Env, type GestureSink } from './gestures';
import { MouseModel, MouseSender, gainFor, type Frame } from './mouse';
import { identityView } from './geometry';

// Manual clock and timers; a "finger" helper drives synthetic pointer sequences.
function rig(mode: 'touchpad' | 'direct' = 'touchpad') {
  let now = 0;
  const timers: { at: number; fn: () => void; id: number }[] = [];
  let nid = 1;
  const env: Env = {
    setTimeout: (fn, ms) => {
      const id = nid++;
      timers.push({ at: now + ms, fn, id });
      return id;
    },
    clearTimeout: (h) => {
      const i = timers.findIndex((t) => t.id === h);
      if (i >= 0) timers.splice(i, 1);
    },
  };
  const log: string[] = [];
  const r2 = (n: number) => Math.round(n * 100) / 100;
  const sink: GestureSink = {
    moveBy: (dx, dy) => log.push(`move ${r2(dx)},${r2(dy)}`),
    pointAt: (x, y) => log.push(`at ${x},${y}`),
    button: (b, d) => log.push(`btn${b}${d ? '+' : '-'}`),
    scroll: (dy) => log.push(`scroll ${r2(dy)}`),
    pinch: (f, ax, ay) => log.push(`pinch ${r2(f)} @${r2(ax)},${r2(ay)}`),
    pan: (dx, dy) => log.push(`pan ${r2(dx)},${r2(dy)}`),
    haptic: () => log.push('haptic'),
  };
  const rec = new GestureRecognizer(sink, env);
  rec.mode = mode;
  const advance = (ms: number) => {
    const end = now + ms;
    for (;;) {
      timers.sort((a, b) => a.at - b.at);
      const t = timers[0];
      if (!t || t.at > end) break;
      timers.shift();
      now = t.at;
      t.fn();
    }
    now = end;
  };
  return {
    rec, log, advance, now: () => now,
    down: (id: number, x: number, y: number) => rec.down(id, x, y, now),
    move: (id: number, x: number, y: number) => rec.move(id, x, y, now),
    up: (id: number) => rec.up(id, now),
  };
}

describe('touchpad gestures', () => {
  it('tap is a left click', () => {
    const g = rig();
    g.down(1, 100, 100); g.advance(80); g.up(1);
    expect(g.log).toEqual(['btn0+', 'btn0-']);
  });
  it('a touch held too long without moving is not a tap', () => {
    const g = rig();
    g.down(1, 100, 100); g.advance(Tuning.TAP_MAX_MS + 50); g.up(1);
    expect(g.log).toEqual([]);
  });
  it('small jitter still taps', () => {
    const g = rig();
    g.down(1, 100, 100); g.advance(20); g.move(1, 104, 103); g.advance(20); g.up(1);
    expect(g.log).toEqual(['btn0+', 'btn0-']);
  });
  it('drag moves the cursor, no click on lift', () => {
    const g = rig();
    g.down(1, 100, 100);
    for (let i = 1; i <= 5; i++) { g.advance(16); g.move(1, 100 + i * 10, 100); }
    g.up(1);
    expect(g.log.every((l) => l.startsWith('move'))).toBe(true);
    expect(g.log.length).toBe(4); // the first 10 px stay inside the tap slop
    const total = g.log.reduce((s, l) => s + Number(l.split(' ')[1].split(',')[0]), 0);
    expect(total).toBeGreaterThan(50 * Tuning.GAIN_MIN - 1); // gain applied
  });
  it('faster movement is amplified more than slow movement', () => {
    const slow = rig(); const fast = rig();
    slow.down(1, 0, 0); slow.advance(100); slow.move(1, 40, 0); slow.advance(100); slow.move(1, 80, 0);
    fast.down(1, 0, 0); fast.advance(10); fast.move(1, 40, 0); fast.advance(10); fast.move(1, 80, 0);
    const last = (l: string[]) => Number(l.at(-1)!.split(' ')[1].split(',')[0]);
    expect(last(fast.log)).toBeGreaterThan(last(slow.log) * 1.5);
  });
  it('double-tap-and-drag holds the left button', () => {
    const g = rig();
    g.down(1, 50, 50); g.advance(60); g.up(1);
    g.advance(100);
    g.down(1, 52, 51); g.advance(30); g.move(1, 80, 60); g.advance(16); g.move(1, 120, 70); g.advance(16);
    g.up(1);
    expect(g.log[0]).toBe('btn0+'); expect(g.log[1]).toBe('btn0-'); // first tap click
    expect(g.log[2]).toBe('btn0+'); // drag begins
    expect(g.log.slice(3, -1).every((l) => l.startsWith('move'))).toBe(true);
    expect(g.log.at(-1)).toBe('btn0-');
  });
  it('double-tap without moving is a second click', () => {
    const g = rig();
    g.down(1, 50, 50); g.advance(50); g.up(1); g.advance(100);
    g.down(1, 50, 50); g.advance(50); g.up(1);
    expect(g.log).toEqual(['btn0+', 'btn0-', 'btn0+', 'btn0-']);
  });
  it('a second touch after the window is a plain drag, not a held button', () => {
    const g = rig();
    g.down(1, 50, 50); g.advance(50); g.up(1); g.advance(Tuning.DOUBLE_TAP_MS + 50);
    g.down(1, 50, 50); g.advance(16); g.move(1, 100, 50); g.up(1);
    expect(g.log.filter((l) => l === 'btn0+').length).toBe(1);
  });
  it('a second touch far from the first tap does not arm a drag', () => {
    const g = rig();
    g.down(1, 50, 50); g.advance(50); g.up(1); g.advance(100);
    g.down(1, 400, 400); g.advance(16); g.move(1, 450, 400); g.up(1);
    expect(g.log.filter((l) => l === 'btn0+').length).toBe(1);
  });
  it('touchpad has no long press', () => {
    const g = rig();
    g.down(1, 10, 10); g.advance(Tuning.LONG_PRESS_MS + 100); g.up(1);
    expect(g.log).toEqual([]);
  });
});

describe('two fingers', () => {
  it('two-finger tap is a right click', () => {
    const g = rig();
    g.down(1, 100, 100); g.advance(30); g.down(2, 160, 100); g.advance(60); g.up(1); g.up(2);
    expect(g.log).toEqual(['btn1+', 'btn1-']);
  });
  it('fingers landing far apart in time are not a right click', () => {
    const g = rig();
    g.down(1, 100, 100); g.advance(Tuning.TWO_FINGER_JOIN_MS + 50); g.down(2, 160, 100); g.advance(60); g.up(1); g.up(2);
    expect(g.log).toEqual([]);
  });
  it('two-finger tap held too long is nothing', () => {
    const g = rig();
    g.down(1, 100, 100); g.down(2, 160, 100); g.advance(Tuning.TWO_FINGER_TAP_MAX_MS + 50); g.up(1); g.up(2);
    expect(g.log).toEqual([]);
  });
  it('two-finger vertical drag scrolls, from the start point, with no click', () => {
    const g = rig();
    g.down(1, 100, 100); g.down(2, 160, 100); g.advance(16);
    g.move(1, 100, 112); g.move(2, 160, 112); g.advance(16);
    g.move(1, 100, 130); g.move(2, 160, 130);
    g.up(1); g.up(2);
    const scrolls = g.log.filter((l) => l.startsWith('scroll')).map((l) => Number(l.split(' ')[1]));
    expect(scrolls.length).toBeGreaterThan(0);
    expect(scrolls.reduce((a, b) => a + b, 0)).toBeCloseTo(30, 5);
    expect(g.log.some((l) => l.startsWith('btn'))).toBe(false);
    expect(g.log.some((l) => l.startsWith('pinch'))).toBe(false);
  });
  it('pinch out zooms the view and sends nothing to the target', () => {
    const g = rig();
    g.down(1, 100, 100); g.down(2, 160, 100); g.advance(16);
    g.move(2, 200, 100); g.advance(16); g.move(2, 260, 100);
    g.up(1); g.up(2);
    const pinches = g.log.filter((l) => l.startsWith('pinch'));
    expect(pinches.length).toBeGreaterThan(0);
    const prod = pinches.reduce((p, l) => p * Number(l.split(' ')[1]), 1);
    expect(prod).toBeCloseTo(160 / 60, 1);
    expect(g.log.every((l) => l.startsWith('pinch'))).toBe(true);
  });
  it('pinch in gives factors below one', () => {
    const g = rig();
    g.down(1, 100, 100); g.down(2, 300, 100); g.advance(16);
    g.move(2, 200, 100);
    expect(Number(g.log[0].split(' ')[1])).toBeLessThan(1);
  });
  it('once locked to scroll, changing finger distance does not zoom', () => {
    const g = rig();
    g.down(1, 100, 100); g.down(2, 160, 100); g.advance(16);
    g.move(1, 100, 125); g.move(2, 160, 125);
    g.move(2, 260, 140);
    expect(g.log.some((l) => l.startsWith('pinch'))).toBe(false);
  });
  it('lifting one finger ends the gesture; the other finger does not move the cursor', () => {
    const g = rig();
    g.down(1, 100, 100); g.down(2, 160, 100); g.advance(16);
    g.move(1, 100, 140); g.move(2, 160, 140);
    g.up(1);
    const n = g.log.length;
    g.move(2, 200, 200); g.up(2);
    expect(g.log.length).toBe(n);
    // and a fresh touch works again
    g.advance(500); g.down(3, 5, 5); g.advance(20); g.up(3);
    expect(g.log.slice(n)).toEqual(['btn0+', 'btn0-']);
  });
  it('three-finger drag pans the view', () => {
    const g = rig();
    g.down(1, 100, 100); g.down(2, 160, 100); g.down(3, 220, 100); g.advance(16);
    g.move(1, 110, 110); g.move(2, 170, 110); g.move(3, 230, 110);
    expect(g.log.some((l) => l.startsWith('pan'))).toBe(true);
    expect(g.log.some((l) => l.startsWith('btn'))).toBe(false);
  });
  it('a second finger during a held double-tap drag releases the button', () => {
    const g = rig();
    g.down(1, 50, 50); g.advance(50); g.up(1); g.advance(80);
    g.down(1, 50, 50); g.advance(16); g.move(1, 100, 50);
    g.down(2, 200, 200);
    expect(g.log.at(-1)).toBe('btn0-');
  });
});

describe('direct mode', () => {
  it('tap clicks where touched', () => {
    const g = rig('direct');
    g.down(1, 300, 200); g.advance(70); g.up(1);
    expect(g.log).toEqual(['at 300,200', 'btn0+', 'btn0-']);
  });
  it('long press is a right click at the touch point, once, with haptics', () => {
    const g = rig('direct');
    g.down(1, 300, 200); g.advance(Tuning.LONG_PRESS_MS + 10);
    expect(g.log).toEqual(['at 300,200', 'btn1+', 'btn1-', 'haptic']);
    g.advance(300); g.up(1);
    expect(g.log.length).toBe(4); // no left click on lift
  });
  it('moving cancels the long press and drags with the left button from the touch point', () => {
    const g = rig('direct');
    g.down(1, 300, 200); g.advance(100); g.move(1, 340, 200); g.advance(16); g.move(1, 360, 210);
    g.advance(Tuning.LONG_PRESS_MS + 100);
    g.up(1);
    expect(g.log).toEqual(['at 300,200', 'btn0+', 'at 340,200', 'at 360,210', 'btn0-']);
  });
  it('two-finger tap right-clicks at the centre', () => {
    const g = rig('direct');
    g.down(1, 100, 100); g.advance(20); g.down(2, 200, 100); g.advance(50); g.up(1); g.up(2);
    expect(g.log).toEqual(['at 150,100', 'btn1+', 'btn1-']);
  });
  it('a second finger cancels a drag in progress', () => {
    const g = rig('direct');
    g.down(1, 100, 100); g.advance(10); g.move(1, 150, 100);
    g.down(2, 300, 300);
    expect(g.log.at(-1)).toBe('btn0-');
  });
  it('the long-press timer is cleared on lift (no late click)', () => {
    const g = rig('direct');
    g.down(1, 10, 10); g.advance(100); g.up(1); g.advance(2000);
    expect(g.log).toEqual(['at 10,10', 'btn0+', 'btn0-']);
  });
  it('cancel (palm rejection) releases a held button and forgets fingers', () => {
    const g = rig('direct');
    g.down(1, 100, 100); g.advance(10); g.move(1, 150, 100);
    g.rec.cancel();
    expect(g.log.at(-1)).toBe('btn0-');
    g.advance(2000);
    expect(g.log.filter((l) => l.startsWith('btn1')).length).toBe(0);
  });
  it('mode is read when a gesture starts, not mid-gesture', () => {
    const g = rig('touchpad');
    g.down(1, 100, 100); g.rec.mode = 'direct'; g.advance(20); g.up(1);
    expect(g.log).toEqual(['btn0+', 'btn0-']);
  });
});

// End to end: gestures -> sink -> MouseModel/MouseSender -> wire bytes.
describe('gestures through the mouse model', () => {
  function wire(absolute: boolean) {
    const sent: number[][] = [];
    const frames: (() => void)[] = [];
    const frame: Frame = { schedule: (fn) => (frames.push(fn), frames.length), cancel: () => frames.pop() };
    const out = new MouseSender((m) => sent.push([...m]), frame);
    const surface = { left: 0, top: 0, width: 1000, height: 500 };
    const model = new MouseModel(out, () => ({ surface, video: { width: 2000, height: 1000 }, view: identityView }));
    model.absolute = absolute;
    const sink: GestureSink = {
      moveBy: (dx, dy) => model.moveBy(dx, dy),
      pointAt: (x, y) => model.pointAt({ x, y }),
      button: (b, d) => out.button(b, d),
      scroll: (dy) => out.wheel(dy / Tuning.SCROLL_PX_PER_TICK),
      pinch() {}, pan() {},
    };
    return { sent, out, model, sink, frames };
  }

  it('direct tap on an absolute backend: position then click, in order, centre = 0', () => {
    const w = wire(true);
    const rec = new GestureRecognizer(w.sink); rec.mode = 'direct';
    rec.down(1, 500, 250, 0); rec.up(1, 50);
    expect(w.sent).toEqual([[3, 0, 0, 0, 0], [2, 0, 1], [2, 0, 0]]);
  });
  it('touchpad drag on an absolute backend moves the virtual cursor and sends one message per frame', () => {
    const w = wire(true);
    const rec = new GestureRecognizer(w.sink);
    rec.down(1, 100, 100, 0);
    rec.move(1, 150, 100, 100); rec.move(1, 200, 100, 200);
    expect(w.sent).toEqual([]); // nothing until the frame
    w.frames[0]();
    expect(w.sent.length).toBe(1);
    expect(w.sent[0][0]).toBe(3);
    expect(w.model.cursor.x).toBeGreaterThan(0.5);
    expect(w.model.cursor.y).toBeCloseTo(0.5, 6);
  });
  it('touchpad drag on a relative backend sends relative deltas in remote pixels', () => {
    const w = wire(false);
    const rec = new GestureRecognizer(w.sink);
    rec.down(1, 100, 100, 0);
    rec.move(1, 150, 100, 1000);
    w.out.flush();
    const rel = w.sent.filter((m) => m[0] === 4);
    expect(rel.length).toBe(1);
    // 50 css px * gain(0.05 px/ms) * (2000 remote / 1000 css) = 70 remote px
    expect(rel[0].slice(1, 3)).toEqual([Math.trunc(50 * gainFor(0.05) * 2), 0]);
    expect(w.sent.some((m) => m[0] === 3)).toBe(false);
  });
  it('two-finger scroll sends wheel ticks, fingers down = wheel up', () => {
    const w = wire(true);
    const rec = new GestureRecognizer(w.sink);
    rec.down(1, 100, 100, 0); rec.down(2, 160, 100, 0);
    rec.move(1, 100, 100 + 3 * Tuning.SCROLL_PX_PER_TICK, 50); rec.move(2, 160, 100 + 3 * Tuning.SCROLL_PX_PER_TICK, 50);
    w.out.flush();
    const wheel = w.sent.filter((m) => m[0] === 5);
    expect(wheel.length).toBeGreaterThan(0);
    expect(wheel.reduce((s, m) => s + ((m[1] << 24) >> 24), 0)).toBeGreaterThanOrEqual(2);
  });
});

describe('stale fingers', () => {
  it('idleSince and size follow the fingers down', () => {
    const rec = new GestureRecognizer({ moveBy() {}, pointAt() {}, button() {}, scroll() {}, pinch() {}, pan() {} });
    expect(rec.idleSince(1e9)).toBe(false);
    rec.down(1, 0, 0, 100);
    rec.move(1, 50, 0, 200);
    expect(rec.size).toBe(1);
    expect(rec.idleSince(199)).toBe(false);
    expect(rec.idleSince(200)).toBe(true);
    rec.up(1, 300);
    expect(rec.size).toBe(0);
  });
});
