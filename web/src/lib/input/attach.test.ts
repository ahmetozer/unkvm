// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Ahmet OZER

// attachInput against a minimal fake DOM: synthetic Pointer/Keyboard/Wheel events dispatched on the
// surface and window, bytes captured where ControlClient.send would put them on the socket.
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { writable } from 'svelte/store';
import { attachInput, type InputController } from './index';

class FakeEl extends EventTarget {
  style: Record<string, string> = {};
  attrs: Record<string, string> = {};
  value = '';
  rows = 1;
  videoWidth = 1920;
  videoHeight = 1080;
  focused = false;
  tagName = 'DIV';
  setAttribute(k: string, v: string) { this.attrs[k] = v; }
  setPointerCapture() {}
  getBoundingClientRect() { return { left: 0, top: 0, width: 960, height: 540 }; }
  focus() { this.focused = true; this.dispatchEvent(new Event('focus')); }
  blur() { this.focused = false; this.dispatchEvent(new Event('blur')); }
  remove() {}
  appendChild() {}
}

const KEYS = ['KeyA', 'KeyC', 'ControlLeft', 'MetaLeft', 'Delete', 'AltLeft', 'ShiftLeft', 'Backspace'];

function ev(type: string, props: Record<string, unknown> = {}) {
  const e = new Event(type, { cancelable: true, bubbles: true });
  Object.assign(e, props);
  return e;
}
const ptr = (type: string, p: Record<string, unknown>) => ev(type, { pointerId: 1, button: 0, ...p });

let sent: number[][];
let win: FakeEl;
let doc: FakeEl & Record<string, unknown>;
let surface: FakeEl;
let video: FakeEl;
let state: ReturnType<typeof writable<any>>;
let input: InputController;
let frames: (() => void)[];

beforeEach(() => {
  sent = [];
  frames = [];
  win = Object.assign(new FakeEl(), { innerHeight: 600, visualViewport: null });
  doc = Object.assign(new FakeEl(), {
    hidden: false,
    body: new FakeEl(),
    createElement: () => new FakeEl(),
    activeElement: null,
    pointerLockElement: null,
    fullscreenElement: null,
  }) as any;
  surface = new FakeEl();
  video = new FakeEl();
  vi.stubGlobal('window', win);
  vi.stubGlobal('document', doc);
  vi.stubGlobal('localStorage', { getItem: () => null, setItem() {} });
  vi.stubGlobal('screen', { width: 390, height: 844 });
  vi.stubGlobal('navigator', {});
  vi.stubGlobal('requestAnimationFrame', (fn: () => void) => frames.push(fn));
  vi.stubGlobal('cancelAnimationFrame', () => {});
  vi.stubGlobal('ResizeObserver', class { observe() {} disconnect() {} });
  vi.stubGlobal('fetch', async () => ({ ok: true, json: async () => ({ keys: KEYS }) }));
  state = writable({ open: true, hid: { mouse_absolute: true, online: true, leds: {} } });
  const control = { state, send: (m: Uint8Array) => (sent.push([...m]), true) };
  input = attachInput({ surface: surface as any, video: video as any, control: control as any });
});
afterEach(() => {
  input.destroy();
  vi.unstubAllGlobals();
});

const flush = async () => {
  await new Promise((r) => setTimeout(r, 0)); // keymap fetch
  frames.splice(0).forEach((f) => f());
};

describe('attachInput', () => {
  it('attaches while the control socket is still closed (its state at page load), then a tap is sent once it opens', async () => {
    input.destroy();
    sent = [];
    state = writable({ open: false, rttMs: null, video: null, hid: null, hidStats: null, clients: null });
    const control = { state, send: (m: Uint8Array) => (sent.push([...m]), true) };
    input = attachInput({ surface: surface as any, video: video as any, control: control as any });
    state.set({ open: true, hid: { mouse_absolute: true, online: true, leds: {} } });
    await flush();
    input.setTouchMode('direct');
    surface.dispatchEvent(ptr('pointerdown', { pointerType: 'touch', clientX: 480, clientY: 270 }));
    surface.dispatchEvent(ptr('pointerup', { pointerType: 'touch', clientX: 480, clientY: 270 }));
    expect(sent).toEqual([[3, 0, 0, 0, 0], [2, 0, 1], [2, 0, 0]]);
  });
  it('keyboard: keydown/keyup map through the keymap; repeats are dropped; defaults prevented', async () => {
    await flush();
    const d = ev('keydown', { code: 'KeyA', key: 'a', repeat: false });
    win.dispatchEvent(d);
    win.dispatchEvent(ev('keydown', { code: 'KeyA', key: 'a', repeat: true }));
    win.dispatchEvent(ev('keyup', { code: 'KeyA', key: 'a' }));
    expect(d.defaultPrevented).toBe(true);
    expect(sent).toEqual([[1, 0, 1], [1, 0, 0]]);
  });
  it('setPaused (the Settings panel is open): releases what is held, then keyboard, mouse, wheel and on-screen keys send nothing', async () => {
    await flush();
    win.dispatchEvent(ev('keydown', { code: 'ControlLeft', key: 'Control' }));
    sent.length = 0;
    input.setPaused(true);
    expect(sent).toEqual([[6]]);
    sent.length = 0;
    const k = ev('keydown', { code: 'KeyA', key: 'a' });
    win.dispatchEvent(k);
    win.dispatchEvent(ev('keyup', { code: 'KeyA', key: 'a' }));
    // The panel's own keys (Tab, Escape, arrows) keep their browser meaning.
    expect(k.defaultPrevented).toBe(false);
    surface.dispatchEvent(ptr('pointerdown', { pointerType: 'mouse', clientX: 480, clientY: 270 }));
    surface.dispatchEvent(ptr('pointermove', { pointerType: 'mouse', clientX: 960, clientY: 540, buttons: 1 }));
    surface.dispatchEvent(ptr('pointerup', { pointerType: 'mouse', clientX: 960, clientY: 540 }));
    surface.dispatchEvent(ptr('pointerdown', { pointerType: 'touch', clientX: 100, clientY: 100 }));
    surface.dispatchEvent(ptr('pointerup', { pointerType: 'touch', clientX: 100, clientY: 100 }));
    surface.dispatchEvent(ev('wheel', { deltaY: -200, deltaMode: 0 }));
    input.press('KeyA');
    input.chord(['ControlLeft', 'KeyC']);
    input.click(0);
    await flush();
    expect(sent).toEqual([]);
    input.setPaused(false);
    win.dispatchEvent(ev('keydown', { code: 'KeyA', key: 'a' }));
    win.dispatchEvent(ev('keyup', { code: 'KeyA', key: 'a' }));
    expect(sent).toEqual([[1, 0, 1], [1, 0, 0]]);
  });
  it('blur, hidden tab and pagehide release everything', async () => {
    await flush();
    win.dispatchEvent(ev('keydown', { code: 'ControlLeft', key: 'Control' }));
    win.dispatchEvent(ev('blur'));
    expect(sent.at(-1)).toEqual([6]);
    sent.length = 0;
    win.dispatchEvent(ev('keydown', { code: 'KeyC', key: 'c' }));
    (doc as any).hidden = true;
    doc.dispatchEvent(ev('visibilitychange'));
    expect(sent.at(-1)).toEqual([6]);
    win.dispatchEvent(ev('pagehide'));
    expect(sent.at(-1)).toEqual([6]);
    // a stale keyup after release sends nothing
    sent.length = 0;
    win.dispatchEvent(ev('keyup', { code: 'KeyC', key: 'c' }));
    expect(sent).toEqual([]);
  });
  it('socket closing forgets held keys without sending', async () => {
    await flush();
    win.dispatchEvent(ev('keydown', { code: 'KeyA', key: 'a' }));
    sent.length = 0;
    state.set({ open: false, hid: null });
    win.dispatchEvent(ev('keyup', { code: 'KeyA', key: 'a' }));
    expect(sent).toEqual([]);
  });
  it('desktop mouse on an absolute backend: move, press, release, wheel', async () => {
    await flush();
    surface.dispatchEvent(ptr('pointerdown', { pointerType: 'mouse', clientX: 480, clientY: 270 }));
    surface.dispatchEvent(ptr('pointermove', { pointerType: 'mouse', clientX: 960, clientY: 540, buttons: 1 }));
    surface.dispatchEvent(ptr('pointerup', { pointerType: 'mouse', clientX: 960, clientY: 540 }));
    frames.splice(0).forEach((f) => f());
    expect(sent).toEqual([[3, 0, 0, 0, 0], [2, 0, 1], [3, 0x7f, 0xff, 0x7f, 0xff], [2, 0, 0]]);
    sent.length = 0;
    const w = ev('wheel', { deltaY: -200, deltaMode: 0 });
    surface.dispatchEvent(w);
    frames.splice(0).forEach((f) => f());
    expect(w.defaultPrevented).toBe(true);
    expect(sent).toEqual([[5, 2]]);
  });
  it('right button maps to wire button 1', async () => {
    await flush();
    surface.dispatchEvent(ptr('pointerdown', { pointerType: 'mouse', button: 2, clientX: 10, clientY: 10 }));
    surface.dispatchEvent(ptr('pointerup', { pointerType: 'mouse', button: 2, clientX: 10, clientY: 10 }));
    expect(sent.filter((m) => m[0] === 2)).toEqual([[2, 1, 1], [2, 1, 0]]);
  });
  it('pen hover moves the pointer without a button', async () => {
    await flush();
    surface.dispatchEvent(ptr('pointermove', { pointerType: 'pen', clientX: 480, clientY: 270, buttons: 0 }));
    frames.splice(0).forEach((f) => f());
    expect(sent).toEqual([[3, 0, 0, 0, 0]]);
  });
  it('touch tap in direct mode = absolute move + left click; with a relative backend it is touchpad (no absolute)', async () => {
    await flush();
    input.setTouchMode('direct');
    surface.dispatchEvent(ptr('pointerdown', { pointerType: 'touch', clientX: 480, clientY: 270 }));
    surface.dispatchEvent(ptr('pointerup', { pointerType: 'touch', clientX: 480, clientY: 270 }));
    expect(sent).toEqual([[3, 0, 0, 0, 0], [2, 0, 1], [2, 0, 0]]);
    sent.length = 0;
    state.set({ open: true, hid: { mouse_absolute: false, online: true, leds: {} } });
    surface.dispatchEvent(ptr('pointerdown', { pointerType: 'touch', clientX: 100, clientY: 100 }));
    surface.dispatchEvent(ptr('pointermove', { pointerType: 'touch', clientX: 160, clientY: 100 }));
    surface.dispatchEvent(ptr('pointerup', { pointerType: 'touch', clientX: 160, clientY: 100 }));
    frames.splice(0).forEach((f) => f());
    expect(sent.some((m) => m[0] === 3)).toBe(false);
    expect(sent.some((m) => m[0] === 4)).toBe(true);
  });
  it('touch drag in touchpad mode (default on this 390px screen) sends absolute positions on an absolute backend', async () => {
    await flush();
    surface.dispatchEvent(ptr('pointerdown', { pointerType: 'touch', clientX: 100, clientY: 100 }));
    surface.dispatchEvent(ptr('pointermove', { pointerType: 'touch', clientX: 200, clientY: 100 }));
    surface.dispatchEvent(ptr('pointerup', { pointerType: 'touch', clientX: 200, clientY: 100 }));
    frames.splice(0).forEach((f) => f());
    expect(sent.length).toBe(1);
    expect(sent[0][0]).toBe(3);
    expect(sent.some((m) => m[0] === 2)).toBe(false);
  });
  it('pinch changes the local view only and sends nothing', async () => {
    await flush();
    const p = (id: number, x: number) => ({ pointerId: id, pointerType: 'touch', clientX: x, clientY: 200 });
    surface.dispatchEvent(ptr('pointerdown', p(1, 300)));
    surface.dispatchEvent(ptr('pointerdown', p(2, 400)));
    surface.dispatchEvent(ptr('pointermove', p(2, 500)));
    surface.dispatchEvent(ptr('pointermove', p(2, 600)));
    frames.splice(0).forEach((f) => f());
    expect(sent).toEqual([]);
    expect(video.style.transform).toMatch(/scale\(/);
    surface.dispatchEvent(ptr('pointerup', p(1, 300)));
    surface.dispatchEvent(ptr('pointerup', p(2, 600)));
    input.resetView();
    expect(video.style.transform).toBe('');
  });
  it('soft keyboard: a character from keydown with no code is typed; text input events are typed once', async () => {
    await flush();
    const d = ev('keydown', { code: '', key: 'c', keyCode: 0 });
    win.dispatchEvent(d);
    expect(d.defaultPrevented).toBe(true);
    expect(sent).toEqual([[1, 1, 1], [1, 1, 0]]);
  });
  it('sticky Ctrl from the bar then a hardware key', async () => {
    await flush();
    input.tapModifier('ControlLeft');
    win.dispatchEvent(ev('keydown', { code: 'KeyC', key: 'c' }));
    win.dispatchEvent(ev('keyup', { code: 'KeyC', key: 'c' }));
    expect(sent).toEqual([[1, 2, 1], [1, 1, 1], [1, 1, 0], [1, 2, 0]]);
  });
  it('order: pending mouse motion is flushed before a key', async () => {
    await flush();
    surface.dispatchEvent(ptr('pointermove', { pointerType: 'mouse', clientX: 480, clientY: 270 }));
    win.dispatchEvent(ev('keydown', { code: 'KeyA', key: 'a' }));
    expect(sent[0][0]).toBe(3);
    expect(sent[1]).toEqual([1, 0, 1]);
  });
  it('context menu is suppressed on the surface', async () => {
    const c = ev('contextmenu');
    surface.dispatchEvent(c);
    expect(c.defaultPrevented).toBe(true);
  });
});

describe('attachInput on fragile browsers (iPad Safari findings)', () => {
  const touch = (type: string, x = 480, y = 270) => ptr(type, { pointerType: 'touch', clientX: x, clientY: y });
  const control = () => ({ state, send: (m: Uint8Array) => (sent.push([...m]), true) }) as any;

  it('a throwing setPointerCapture does not stop a tap from clicking, and is reported', async () => {
    vi.useFakeTimers();
    try {
      const reports: [string, string][] = [];
      surface.setPointerCapture = () => {
        throw new DOMException('pointer is not active', 'NotFoundError');
      };
      input.destroy();
      sent.length = 0;
      input = attachInput({ surface: surface as any, video: video as any, control: control(), report: (k, m) => reports.push([k, m]) });
      input.setTouchMode('direct');
      surface.dispatchEvent(touch('pointerdown'));
      surface.dispatchEvent(touch('pointerup'));
      expect(sent).toEqual([[3, 0, 0, 0, 0], [2, 0, 1], [2, 0, 0]]);
      vi.advanceTimersByTime(5000);
      expect(reports).toHaveLength(1);
      expect(reports[0][0]).toBe('touch');
      expect(reports[0][1]).toMatch(/1 down, 1 up, 0 cancelled by the browser, 1 pointer-capture failures; mode direct; control socket open/);
    } finally {
      vi.useRealTimers();
    }
  });

  it('pointercancel is counted and reported, and sends no click', async () => {
    vi.useFakeTimers();
    try {
      const reports: [string, string][] = [];
      input.destroy();
      sent.length = 0;
      input = attachInput({ surface: surface as any, video: video as any, control: control(), report: (k, m) => reports.push([k, m]) });
      input.setTouchMode('direct');
      surface.dispatchEvent(touch('pointerdown'));
      surface.dispatchEvent(touch('pointercancel'));
      expect(sent.some((m) => m[0] === 2)).toBe(false);
      expect(reports).toEqual([]);
      vi.advanceTimersByTime(5000);
      expect(reports[0][1]).toMatch(/1 down, 0 up, 1 cancelled by the browser/);
    } finally {
      vi.useRealTimers();
    }
  });

  it.each(['mouse', 'pen'])('a %s pointercancel (button -1) releases what the pointer held', async (pointerType) => {
    await flush();
    surface.dispatchEvent(ptr('pointerdown', { pointerType, clientX: 100, clientY: 100, button: 0, buttons: 1 }));
    surface.dispatchEvent(ptr('pointercancel', { pointerType, clientX: 100, clientY: 100, button: -1, buttons: 0 }));
    expect(sent.filter((m) => m[0] === 2)).toEqual([[2, 0, 1], [2, 0, 0]]);
    // The pointerup that may still follow sends nothing more.
    sent.length = 0;
    surface.dispatchEvent(ptr('pointerup', { pointerType, clientX: 100, clientY: 100, button: 0, buttons: 0 }));
    expect(sent).toEqual([]);
  });

  it('chorded buttons: a press or release while another is held comes as a move and is sent', async () => {
    await flush();
    const m = (type: string, button: number, buttons: number) =>
      ptr(type, { pointerType: 'mouse', clientX: 100, clientY: 100, button, buttons });
    surface.dispatchEvent(m('pointerdown', 0, 1)); // left
    surface.dispatchEvent(m('pointermove', 2, 3)); // right as well
    surface.dispatchEvent(m('pointermove', 0, 2)); // left released first
    surface.dispatchEvent(m('pointerup', 2, 0)); // then right
    expect(sent.filter((x) => x[0] === 2)).toEqual([[2, 0, 1], [2, 1, 1], [2, 0, 0], [2, 1, 0]]);
  });

  it('a release that names another button still releases what `buttons` says is up', async () => {
    await flush();
    surface.dispatchEvent(ptr('pointerdown', { pointerType: 'mouse', clientX: 10, clientY: 10, button: 0, buttons: 1 }));
    surface.dispatchEvent(ptr('pointerup', { pointerType: 'mouse', clientX: 10, clientY: 10, button: 2, buttons: 0 }));
    expect(sent.filter((x) => x[0] === 2)).toEqual([[2, 0, 1], [2, 0, 0]]);
  });

  it('a move with a button held from a press that began off the picture presses nothing', async () => {
    await flush();
    surface.dispatchEvent(ptr('pointermove', { pointerType: 'mouse', pointerId: 7, clientX: 10, clientY: 10, button: -1, buttons: 1 }));
    frames.splice(0).forEach((f) => f());
    expect(sent.some((x) => x[0] === 2)).toBe(false);
  });

  it('a release over another element (capture failed) still releases, once', async () => {
    await flush();
    surface.dispatchEvent(ptr('pointerdown', { pointerType: 'mouse', clientX: 10, clientY: 10, button: 0, buttons: 1 }));
    doc.dispatchEvent(ptr('pointerup', { pointerType: 'mouse', clientX: 10, clientY: 10, button: 0, buttons: 0 }));
    doc.dispatchEvent(ptr('pointerup', { pointerType: 'mouse', clientX: 10, clientY: 10, button: 0, buttons: 0 }));
    expect(sent.filter((x) => x[0] === 2)).toEqual([[2, 0, 1], [2, 0, 0]]);
    // A touch whose end lands elsewhere still ends its gesture (a tap here).
    sent.length = 0;
    input.setTouchMode('direct');
    surface.dispatchEvent(ptr('pointerdown', { pointerType: 'touch', pointerId: 3, clientX: 10, clientY: 10 }));
    doc.dispatchEvent(ptr('pointerup', { pointerType: 'touch', pointerId: 3, clientX: 10, clientY: 10 }));
    expect(sent.filter((x) => x[0] === 2)).toEqual([[2, 0, 1], [2, 0, 0]]);
    // Releases elsewhere of pointers the picture never saw are ignored.
    sent.length = 0;
    doc.dispatchEvent(ptr('pointerup', { pointerType: 'mouse', pointerId: 9, button: 0, buttons: 0 }));
    expect(sent).toEqual([]);
  });

  it('lost pointer capture while a button is held releases it; after a normal release it does nothing', async () => {
    await flush();
    surface.dispatchEvent(ptr('pointerdown', { pointerType: 'mouse', clientX: 10, clientY: 10, button: 0, buttons: 1 }));
    surface.dispatchEvent(ptr('lostpointercapture', { pointerType: 'mouse' }));
    expect(sent.filter((x) => x[0] === 2)).toEqual([[2, 0, 1], [2, 0, 0]]);
    sent.length = 0;
    surface.dispatchEvent(ptr('pointerdown', { pointerType: 'mouse', clientX: 10, clientY: 10, button: 0, buttons: 1 }));
    surface.dispatchEvent(ptr('pointerup', { pointerType: 'mouse', clientX: 10, clientY: 10, button: 0, buttons: 0 }));
    surface.dispatchEvent(ptr('lostpointercapture', { pointerType: 'mouse' }));
    expect(sent.filter((x) => x[0] === 2)).toEqual([[2, 0, 1], [2, 0, 0]]);
  });

  it('a drag whose pointerup never comes is released once the browser says no finger is down', async () => {
    vi.useFakeTimers();
    try {
      const reports: [string, string][] = [];
      input.destroy();
      sent.length = 0;
      input = attachInput({ surface: surface as any, video: video as any, control: control(), report: (k, m) => reports.push([k, m]) });
      input.setTouchMode('direct');
      surface.dispatchEvent(touch('pointerdown', 100, 100));
      surface.dispatchEvent(touch('pointermove', 200, 100));
      expect(sent.filter((m) => m[0] === 2)).toEqual([[2, 0, 1]]);
      surface.dispatchEvent(ev('touchend', { touches: [] }));
      vi.advanceTimersByTime(99);
      expect(sent.filter((m) => m[0] === 2)).toEqual([[2, 0, 1]]);
      vi.advanceTimersByTime(1);
      expect(sent.filter((m) => m[0] === 2)).toEqual([[2, 0, 1], [2, 0, 0]]);
      // The next tap is a plain tap again, not a second finger of the lost gesture.
      sent.length = 0;
      surface.dispatchEvent(touch('pointerdown', 300, 100));
      surface.dispatchEvent(touch('pointerup', 300, 100));
      expect(sent.filter((m) => m[0] === 2)).toEqual([[2, 0, 1], [2, 0, 0]]);
      vi.advanceTimersByTime(5000);
      expect(reports[0][1]).toMatch(/1 ended without a pointerup/);
    } finally {
      vi.useRealTimers();
    }
  });

  it('a normal lift is not touched by the no-finger check', async () => {
    vi.useFakeTimers();
    try {
      input.setTouchMode('direct');
      surface.dispatchEvent(touch('pointerdown', 100, 100));
      surface.dispatchEvent(touch('pointermove', 200, 100));
      surface.dispatchEvent(touch('pointerup', 200, 100));
      surface.dispatchEvent(ev('touchend', { touches: [] }));
      vi.advanceTimersByTime(200);
      expect(sent.filter((m) => m[0] === 2)).toEqual([[2, 0, 1], [2, 0, 0]]);
    } finally {
      vi.useRealTimers();
    }
  });

  it('a new finger after the gesture was silent for long ends the stale one first (its drag is released)', async () => {
    await flush();
    input.setTouchMode('direct');
    const at = (type: string, id: number, x: number, t: number) => {
      const e = ptr(type, { pointerType: 'touch', pointerId: id, clientX: x, clientY: 100 });
      Object.defineProperty(e, 'timeStamp', { value: t });
      return e;
    };
    surface.dispatchEvent(at('pointerdown', 1, 100, 1000));
    surface.dispatchEvent(at('pointermove', 1, 200, 1020));
    expect(sent.filter((m) => m[0] === 2)).toEqual([[2, 0, 1]]);
    // A second finger 1 s later: a real two-finger gesture (the drag ends, as it always did).
    surface.dispatchEvent(at('pointerdown', 2, 300, 2020));
    surface.dispatchEvent(at('pointerup', 2, 300, 2030));
    surface.dispatchEvent(at('pointerup', 1, 200, 2040));
    sent.length = 0;
    // Finger 3 drags and its pointerup is lost; finger 4 lands 2 s later and taps.
    surface.dispatchEvent(at('pointerdown', 3, 100, 5000));
    surface.dispatchEvent(at('pointermove', 3, 200, 5020));
    surface.dispatchEvent(at('pointerdown', 4, 300, 7020));
    surface.dispatchEvent(at('pointerup', 4, 300, 7040));
    expect(sent.filter((m) => m[0] === 2)).toEqual([[2, 0, 1], [2, 0, 0], [2, 0, 1], [2, 0, 0]]);
  });

  it('mouse and pen: cancels, lost captures, releases off the picture and capture failures are reported per pointerType', async () => {
    vi.useFakeTimers();
    try {
      const reports: [string, string][] = [];
      input.destroy();
      input = attachInput({ surface: surface as any, video: video as any, control: control(), report: (k, m) => reports.push([k, m]) });
      const m = (type: string, pointerType: string, button: number, buttons: number) =>
        ptr(type, { pointerType, clientX: 10, clientY: 10, button, buttons });
      surface.dispatchEvent(m('pointerdown', 'mouse', 0, 1));
      surface.dispatchEvent(m('pointercancel', 'mouse', -1, 0));
      surface.dispatchEvent(m('pointerdown', 'pen', 0, 1));
      surface.dispatchEvent(m('lostpointercapture', 'pen', -1, 1));
      surface.dispatchEvent(m('pointerdown', 'mouse', 0, 1));
      doc.dispatchEvent(m('pointerup', 'mouse', 0, 0));
      surface.setPointerCapture = () => {
        throw new DOMException('pointer is not active', 'NotFoundError');
      };
      surface.dispatchEvent(m('pointerdown', 'pen', 0, 1));
      surface.dispatchEvent(m('pointerup', 'pen', 0, 0));
      expect(reports).toEqual([]);
      vi.advanceTimersByTime(5000);
      expect(reports).toEqual([
        [
          'pointer',
          'pointers: mouse 1 cancelled by the browser, 0 lost capture while held, 1 released off the picture, 0 pointer-capture failures; ' +
            'pen 0 cancelled by the browser, 1 lost capture while held, 0 released off the picture, 1 pointer-capture failures; control socket open',
        ],
      ]);
    } finally {
      vi.useRealTimers();
    }
  });

  it('no report without touches; destroy flushes a pending tally', () => {
    const reports: [string, string][] = [];
    input.destroy();
    input = attachInput({ surface: surface as any, video: video as any, control: control(), report: (k, m) => reports.push([k, m]) });
    expect(reports).toEqual([]);
    surface.dispatchEvent(touch('pointerdown'));
    surface.dispatchEvent(touch('pointerup'));
    input.destroy();
    expect(reports).toHaveLength(1);
    input = attachInput({ surface: surface as any, video: video as any, control: control() });
  });

  it('starts when storage throws and ResizeObserver is missing', () => {
    input.destroy();
    vi.stubGlobal('localStorage', {
      getItem: () => {
        throw new DOMException('denied', 'SecurityError');
      },
      setItem: () => {
        throw new DOMException('full', 'QuotaExceededError');
      },
    });
    vi.stubGlobal('ResizeObserver', undefined);
    input = attachInput({ surface: surface as any, video: video as any, control: control() });
    expect(() => input.setTouchMode('direct')).not.toThrow();
    let mode = '';
    input.touchMode.subscribe((m) => (mode = m))();
    expect(mode).toBe('direct');
  });
});

describe('key bar mouse clicks', () => {
  it.each([[0, 'left'], [1, 'right'], [2, 'middle']])('button %i (%s) sends down then up, no motion', async (b) => {
    await flush();
    input.click(b);
    expect(sent).toEqual([[2, b, 1], [2, b, 0]]);
  });
  it('sends nothing while the control socket is closed', async () => {
    await flush();
    state.set({ open: false, hid: null });
    sent.length = 0;
    input.click(0);
    expect(sent).toEqual([]);
  });
  it('leaves nothing held: destroy sends no stray release', async () => {
    await flush();
    input.click(0);
    sent.length = 0;
    input.destroy();
    expect(sent.filter((m) => m[0] === 2)).toEqual([]);
  });
  it('switching pointer while a button is held: the release goes first, then relative moves', async () => {
    await flush();
    surface.dispatchEvent(ptr('pointerdown', { pointerType: 'mouse', clientX: 480, clientY: 270 }));
    frames.splice(0).forEach((f) => f());
    sent.length = 0;
    state.set({ open: true, hid: { mouse_absolute: false, online: true, leds: {} } });
    expect(sent).toEqual([[2, 0, 0]]);
    surface.dispatchEvent(ptr('pointermove', { pointerType: 'mouse', clientX: 490, clientY: 270 }));
    surface.dispatchEvent(ptr('pointermove', { pointerType: 'mouse', clientX: 500, clientY: 270 }));
    frames.splice(0).forEach((f) => f());
    expect(sent.slice(1).every((m) => m[0] === 4)).toBe(true);
    expect(sent.length).toBeGreaterThan(1);
    // The released button is not released again by the pointerup that follows.
    sent.length = 0;
    surface.dispatchEvent(ptr('pointerup', { pointerType: 'mouse', clientX: 500, clientY: 270 }));
    expect(sent).toEqual([]);
  });
  it('relative pointer: a click does not lock the pointer unless asked', async () => {
    await flush();
    let locks = 0;
    (surface as any).requestPointerLock = () => { locks++; };
    state.set({ open: true, hid: { mouse_absolute: false, online: true, leds: {} } });
    surface.dispatchEvent(ptr('pointerdown', { pointerType: 'mouse', clientX: 10, clientY: 10 }));
    surface.dispatchEvent(ptr('pointerup', { pointerType: 'mouse', clientX: 10, clientY: 10 }));
    expect(locks).toBe(0);
    input.setPointerLock(true);
    surface.dispatchEvent(ptr('pointerdown', { pointerType: 'mouse', clientX: 10, clientY: 10 }));
    expect(locks).toBe(1);
  });
});

describe('attachInput with a digitizer', () => {
  const caps = { pen: true, touch: true, contacts: 10 };
  const give = () => state.set({ open: true, hid: { mouse_absolute: true, online: true, leds: {}, digitizer: caps } });
  const pen = (type: string, p: Record<string, unknown>) =>
    surface.dispatchEvent(ptr(type, { pointerType: 'pen', clientX: 480, clientY: 270, buttons: 0, ...p }));
  const finger = (type: string, p: Record<string, unknown> = {}) =>
    surface.dispatchEvent(ptr(type, { pointerType: 'touch', clientX: 480, clientY: 270, ...p }));
  const types = () => sent.map((m) => m[0]);

  it('sends a pen as pen samples, with its coalesced moves in one message, and no mouse messages', async () => {
    await flush();
    give();
    pen('pointerdown', { buttons: 1, pressure: 0.5 });
    const coalesced = [1, 2].map((i) => ({ clientX: 480 + i, clientY: 270, buttons: 1, pressure: 0.5 }));
    pen('pointermove', { buttons: 1, getCoalescedEvents: () => coalesced });
    pen('pointerup', {});
    pen('pointerleave', {});
    await flush();
    expect(types()).toEqual([8, 8, 8, 8]);
    expect(sent.map((m) => (m.length - 1) / 9)).toEqual([1, 2, 1, 1]);
    expect(sent.map((m) => m[1])).toEqual([9, 9, 8, 0]);
  });
  it('lifts the pen before release-all when the page loses focus', async () => {
    await flush();
    give();
    pen('pointerdown', { buttons: 1, pressure: 0.5 });
    sent.length = 0;
    win.dispatchEvent(ev('blur'));
    expect(types()).toEqual([8, 6]);
    expect(sent[0][1]).toBe(0);
  });
  it('drives the mouse with a pen when set to As mouse', async () => {
    await flush();
    give();
    input.setPenAsPen(false);
    pen('pointerdown', { buttons: 1 });
    pen('pointerup', {});
    expect(types()).toEqual([3, 2, 2]);
  });
  it('Touchscreen sends contact frames, and falls back to the mouse without the digitizer', async () => {
    await flush();
    give();
    input.setTouchMode('touchscreen');
    finger('pointerdown');
    finger('pointerdown', { pointerId: 2 });
    finger('pointerup');
    finger('pointercancel', { pointerId: 2 });
    expect(types()).toEqual([9, 9, 9, 9]);
    expect(sent.map((m) => m[1])).toEqual([1, 2, 2, 1]);
    sent.length = 0;
    state.set({ open: true, hid: { mouse_absolute: true, online: true, leds: {}, digitizer: null } });
    finger('pointerdown');
    finger('pointerup');
    await flush();
    expect(types()).not.toContain(9);
    expect(types()).toContain(2);
  });
  it('Touchscreen ignores fingers while the pen is near and for 300 ms after, and lifts those already down', async () => {
    vi.useFakeTimers({ toFake: ['performance'] });
    try {
      await flush();
      give();
      input.setTouchMode('touchscreen');
      finger('pointerdown', { pointerId: 5 });
      sent.length = 0;
      pen('pointermove', {}); // the pen hovers: finger 5 is lifted once, with tip 0
      expect(sent.filter((m) => m[0] === 9)).toEqual([[9, 1, 0, 0, 0, 0, 0, 0]]);
      sent.length = 0;
      finger('pointermove', { pointerId: 5, clientX: 10 });
      finger('pointerdown', { pointerId: 6 }); // the palm
      pen('pointerleave', {});
      vi.advanceTimersByTime(299);
      finger('pointerdown', { pointerId: 7 });
      vi.advanceTimersByTime(1);
      finger('pointermove', { pointerId: 6, clientX: 10 }); // still ignored after the grace period
      finger('pointerup', { pointerId: 5 });
      finger('pointerup', { pointerId: 6 });
      finger('pointerup', { pointerId: 7 });
      expect(types().filter((t) => t !== 8)).toEqual([]);
      finger('pointerdown', { pointerId: 8 });
      expect(types().filter((t) => t !== 8)).toEqual([9]);
      sent.length = 0;
      input.setPalmReject(false);
      pen('pointermove', {});
      finger('pointerdown', { pointerId: 9 });
      expect(types().filter((t) => t !== 8)).toEqual([9]);
    } finally {
      vi.useRealTimers();
    }
  });
});
