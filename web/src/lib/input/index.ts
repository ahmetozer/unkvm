// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Ahmet OZER

// Input layer: keyboard, mouse, pen and touch on the remote screen. Pen and touch drive the mouse,
// or the target's digitizer (digitizer.ts) where the device has one and the user chose it.
//
// `attachInput` is called once by the main view. It wires DOM events to the pure modules in this
// folder (geometry, mouse, gestures, keyboard, text, protocol) and returns a controller the toolbar and
// key bar use. Thresholds are in config.ts; see docs/web-ui.md for the gesture set and the mouse-mode mapping.

import { get, writable, type Readable } from 'svelte/store';
import type { ControlClient } from '../control';
import { Tuning, defaultTouchMode, type TouchChoice, type TouchMode } from './config';
import {
  DigitizerSender, effectiveTouch, PalmRejection, PenState, TouchState, type DigitizerCaps, type PenEventLike,
} from './digitizer';
import {
  clampView, clientToNorm, followPoint, identityView, insidePicture, normToClient, viewCss, zoomAt, type View,
} from './geometry';
import { GestureRecognizer, type GestureSink } from './gestures';
import { isModifierCode, KeyboardCore, type Sticky } from './keyboard';
import { MouseModel, MouseSender, wheelTicks, wireButton, wireButtons } from './mouse';
import { codeFromKey } from './text';
import { normToWire } from './protocol';
import type { Reporter } from '../report';
import { request } from '../link';

export interface InputContext {
  /** The area the remote screen is drawn in; pointer coordinates map to its video rectangle. */
  surface: HTMLElement;
  /**
   * The picture inside `surface`: videoWidth/videoHeight give the remote resolution, and its style
   * takes the zoom/pan transform. A <video>, or an adapter over the video and the MJPEG canvas.
   */
  video: PictureLike;
  control: Pick<ControlClient, 'state' | 'send'> & Partial<Pick<ControlClient, 'buffered'>>;
  /** Where to report touch tallies (cancelled gestures etc.) for the device log. */
  report?: Reporter;
}

export interface PictureLike {
  readonly videoWidth: number;
  readonly videoHeight: number;
  readonly style: CSSStyleDeclaration;
}

export interface PasteResult { typed: number; skipped: number; aborted: boolean }

export interface InputController {
  /** Sticky state of Ctrl, Alt, Meta and Shift. */
  mods: Readable<Record<string, Sticky>>;
  /** The mode the user chose for touch. */
  touchMode: Readable<TouchChoice>;
  setTouchMode(m: TouchChoice): void;
  /** Send a pen as a pen where the device has a pen digitizer (on by default). */
  penAsPen: Readable<boolean>;
  setPenAsPen(on: boolean): void;
  /** Touchscreen: ignore fingers while the pen is near (on by default). */
  palmReject: Readable<boolean>;
  setPalmReject(on: boolean): void;
  /** Relative pointer: a click on the picture locks the browser's pointer (off by default). */
  pointerLock: Readable<boolean>;
  setPointerLock(on: boolean): void;
  /**
   * The mode in use: Touchscreen needs a touch digitizer; Direct needs an absolute-mouse backend,
   * with a relative one touch acts as Touchpad.
   */
  effectiveMode: Readable<TouchChoice>;
  /** The system keyboard is open (hidden text field focused). */
  softKeyboard: Readable<boolean>;
  /** Pixels at the bottom of the window covered by the system keyboard. */
  keyboardInset: Readable<number>;
  /** The local view is zoomed. */
  zoomed: Readable<boolean>;
  tapModifier(code: string): void;
  press(code: string): void;
  chord(codes: string[]): void;
  /** Click a mouse button (wire id: 0 left, 1 right, 2 middle) at the current remote pointer position. */
  click(button: number): void;
  toggleSoftKeyboard(): void;
  resetView(): void;
  /**
   * Stop sending input to the target (a modal panel is open): held keys and buttons are released
   * first, then keyboard, mouse, touch and paste send nothing until `setPaused(false)`.
   */
  setPaused(paused: boolean): void;
  /** Clipboard text, or null when the browser will not give it. */
  readClipboard(): Promise<string | null>;
  pasteText(text: string): Promise<PasteResult | null>;
  destroy(): void;
}

const STORE_KEY = 'unkvm.touchMode';
const LOCK_KEY = 'unkvm.pointerLock';
const PEN_KEY = 'unkvm.pen';
const PALM_KEY = 'unkvm.palmReject';
/** A touch tally is reported this long after the first touch in a window. */
const TOUCH_REPORT_MS = 5000;

// Storage can be missing or throw (blocked storage, some private modes): the touch mode then
// just is not remembered.
function loadMode(): TouchChoice | null {
  try {
    return localStorage.getItem(STORE_KEY) as TouchChoice | null;
  } catch {
    return null;
  }
}
function saveMode(m: TouchChoice): void {
  try {
    localStorage.setItem(STORE_KEY, m);
  } catch {
    /* not remembered */
  }
}

function loadLock(): boolean {
  try {
    return localStorage.getItem(LOCK_KEY) === '1';
  } catch {
    return false;
  }
}
function saveLock(on: boolean): void {
  try {
    localStorage.setItem(LOCK_KEY, on ? '1' : '0');
  } catch {
    /* not remembered */
  }
}

/** A switch that is on unless this browser stored it off. */
function loadOn(key: string): boolean {
  try {
    return localStorage.getItem(key) !== '0';
  } catch {
    return true;
  }
}
function saveOn(key: string, on: boolean): void {
  try {
    localStorage.setItem(key, on ? '1' : '0');
  } catch {
    /* not remembered */
  }
}

export function attachInput(ctx: InputContext): InputController {
  const { surface, video, control, report } = ctx;
  const off: Array<() => void> = [];
  const on = <K extends keyof HTMLElementEventMap>(
    t: EventTarget, type: string, fn: (e: any) => void, opts?: AddEventListenerOptions,
  ) => {
    t.addEventListener(type, fn, opts);
    off.push(() => t.removeEventListener(type, fn, opts));
  };

  // --- state ---
  const view = { v: identityView as View };
  const zoomed = writable(false);
  const fallbackMode = defaultTouchMode(Math.min(screen.width, screen.height));
  const touchMode = writable<TouchChoice>(loadMode() ?? fallbackMode);
  const effectiveMode = writable<TouchChoice>(effectiveTouch(get(touchMode), fallbackMode, null, true));
  const penAsPen = writable(loadOn(PEN_KEY));
  const palmReject = writable(loadOn(PALM_KEY));
  const pointerLock = writable(loadLock());
  const softKeyboard = writable(false);
  const keyboardInset = writable(0);
  const held = new Set<number>(); // mouse buttons (wire ids) held locally
  const mouseHeld = new Set<number>(); // the part of `held` a mouse, trackpad or pen holds
  const active = new Set<number>(); // pointer ids (mouse, pen) pressed on the surface

  const geo = () => ({
    surface: surface.getBoundingClientRect(),
    video: { width: video.videoWidth, height: video.videoHeight },
    view: view.v,
  });
  let paused = false;
  const sender = new MouseSender((m) => {
    if (!paused) control.send(m);
  });
  const mouse = new MouseModel(sender, geo);
  const kb = new KeyboardCore((m) => {
    sender.flush(); // keep keys ordered after pending mouse motion
    if (!paused) control.send(m);
  });

  function setView(v: View): void {
    const r = surface.getBoundingClientRect();
    view.v = clampView(v, r, Tuning.ZOOM_MIN, Tuning.ZOOM_MAX);
    video.style.transformOrigin = '0 0';
    video.style.transform = viewCss(view.v);
    zoomed.set(view.v.scale > 1);
  }
  function followCursor(): void {
    if (view.v.scale <= 1) return;
    const g = geo();
    const p = normToClient(mouse.cursor, g.surface, g.video, g.view);
    setView(followPoint(view.v, { x: p.x - g.surface.left, y: p.y - g.surface.top }, g.surface, Tuning.FOLLOW_MARGIN));
  }

  // --- touch gestures ---
  // Created before the control-state subscription below: a store calls its subscriber at once, and with the
  // socket still closed (as it is at page load) that runs releaseLocal(), which uses `rec`.
  const sink: GestureSink = {
    moveBy(dx, dy) {
      mouse.moveBy(dx, dy);
      followCursor();
    },
    pointAt: (x, y) => mouse.pointAt({ x, y }),
    button(b, down) {
      if (down) held.add(b);
      else held.delete(b);
      sender.button(b, down);
    },
    scroll: (dy) => sender.wheel(dy / Tuning.SCROLL_PX_PER_TICK),
    pinch(factor, ax, ay, px, py) {
      const r = surface.getBoundingClientRect();
      setView(zoomAt(view.v, factor, { x: ax - r.left, y: ay - r.top }, { x: px, y: py }, r, Tuning.ZOOM_MIN, Tuning.ZOOM_MAX));
    },
    pan: (dx, dy) => setView({ ...view.v, tx: view.v.tx + dx, ty: view.v.ty + dy }),
    haptic: (ms) => navigator.vibrate?.(ms),
  };
  const rec = new GestureRecognizer(sink);

  // --- digitizer (pen and touchscreen on the target) ---
  let caps: DigitizerCaps | null = null;
  const pen = new PenState();
  const fingers = new TouchState();
  const palm = new PalmRejection();
  const digi = new DigitizerSender({
    send(m) {
      sender.flush();
      if (!paused) control.send(m);
    },
    backlogged: () => (control.buffered?.() ?? 0) > Tuning.DIGI_BACKLOG_BYTES,
  });
  const penIsPen = () => !!caps?.pen && get(penAsPen);
  const mapPen = (e: PenEventLike) => {
    const g = geo();
    const p = { x: e.clientX, y: e.clientY };
    return { n: clientToNorm(p, g.surface, g.video, g.view), inside: insidePicture(p, g.surface, g.video, g.view) };
  };
  const wirePoint = (e: PointerEvent): [number, number] => {
    const g = geo();
    const n = clientToNorm({ x: e.clientX, y: e.clientY }, g.surface, g.video, g.view);
    return [normToWire(n.x), normToWire(n.y)];
  };
  /** Paused (a panel is open) nothing is tracked, so nothing is left to lift afterwards. */
  function penEvents(events: PenEventLike[]): void {
    if (!paused) digi.pen(pen.samples(events, mapPen));
  }
  function penLeave(): void {
    digi.pen(pen.leave());
  }
  function liftDigitizer(): void {
    penLeave();
    digi.touch(fingers.liftAll());
    digi.flush();
  }
  /**
   * The pen is near (in range or touching) or not, mouse or pen alike. When it just came, the
   * touchscreen's fingers are lifted on the target and ignored until they lift (palm rejection).
   */
  function penNear(near: boolean): void {
    if (!palm.pen(near) || get(effectiveMode) !== 'touchscreen') return;
    const l = fingers.liftEach();
    palm.ignore(l.pointerIds);
    digi.touch(l.frames);
  }
  /** Follow a change of the chosen modes or of what the device has. */
  function applyModes(): void {
    const before = get(effectiveMode);
    const now = effectiveTouch(get(touchMode), fallbackMode, caps, mouse.absolute);
    if (now !== before && (now === 'touchscreen' || before === 'touchscreen')) {
      rec.cancel();
      digi.touch(fingers.liftAll());
    }
    effectiveMode.set(now);
    if (!penIsPen()) penLeave();
    else if (mouseHeld.size) {
      // A pen pressed as a mouse just became a pen: its release would now go the other way.
      for (const b of mouseHeld) if (held.delete(b)) sender.button(b, false);
      mouseHeld.clear();
      active.clear();
    }
  }

  // --- control socket state ---
  let keymapLoaded = false;
  async function loadKeymap(): Promise<void> {
    try {
      const r = await request('/api/keymap', { credentials: 'same-origin' });
      if (r.ok) {
        kb.setKeymap(((await r.json()) as { keys: string[] }).keys);
        keymapLoaded = true;
      }
    } catch {
      /* retried on the next open */
    }
  }
  off.push(
    control.state.subscribe((s) => {
      const absolute = s.hid?.mouse_absolute ?? true;
      if (absolute !== mouse.absolute) {
        // The other pointer from now on: release held buttons first, they still go out on the
        // old one (the device switches at the first move of the new kind), and start afresh.
        for (const b of held) sender.button(b, false);
        held.clear();
        mouseHeld.clear();
        rec.cancel();
        mouse.breakTrack();
        if (!absolute && document.pointerLockElement === surface) document.exitPointerLock?.();
      }
      mouse.absolute = absolute;
      const next = s.hid?.digitizer ?? null;
      const capsChanged = next?.pen !== caps?.pen || next?.touch !== caps?.touch;
      caps = next;
      if (capsChanged || effectiveTouch(get(touchMode), fallbackMode, caps, absolute) !== get(effectiveMode)) applyModes();
      if (s.open && !keymapLoaded) void loadKeymap();
      if (!s.open) releaseLocal();
    }),
    touchMode.subscribe(() => applyModes()),
    penAsPen.subscribe(() => applyModes()),
    palmReject.subscribe((v) => {
      palm.enabled = v;
      if (!v) palm.forgetFingers();
    }),
  );

  // --- release everything ---
  function releaseLocal(): void {
    pen.reset();
    fingers.reset();
    palm.reset();
    digi.reset();
    kb.releaseAll(false);
    sender.reset();
    rec.cancel();
    held.clear();
    mouseHeld.clear();
  }
  function releaseAll(): void {
    liftDigitizer(); // before the release-all, so nothing waiting presses again after it
    palm.reset();
    kb.releaseAll(true);
    sender.reset();
    rec.cancel();
    held.clear();
    mouseHeld.clear();
  }
  on(window, 'blur', releaseAll);
  on(window, 'pagehide', releaseAll);
  on(document, 'visibilitychange', () => {
    if (document.hidden) releaseAll();
  });

  // --- touch tally for the device log (tells "no touch events" from "browser cancelled them") ---
  const tally = { down: 0, up: 0, cancel: 0, captureFailed: 0, lost: 0 };
  let tallyTimer: ReturnType<typeof setTimeout> | null = null;
  // Mouse, trackpad and pen, per pointerType: the events that end a press other than its pointerup.
  type PointerTally = { cancel: number; lostCapture: number; offPicture: number; captureFailed: number };
  const ptrTally = new Map<string, PointerTally>();
  function flushTally(): void {
    if (tallyTimer !== null) clearTimeout(tallyTimer);
    tallyTimer = null;
    if (report && ptrTally.size > 0) {
      const parts = [...ptrTally].map(
        ([type, t]) =>
          `${type || 'unknown'} ${t.cancel} cancelled by the browser, ${t.lostCapture} lost capture while held, ` +
          `${t.offPicture} released off the picture, ${t.captureFailed} pointer-capture failures`,
      );
      report('pointer', `pointers: ${parts.join('; ')}; control socket ${get(control.state).open ? 'open' : 'closed'}`);
    }
    ptrTally.clear();
    if (!report || tally.down + tally.up + tally.cancel === 0) return;
    report(
      'touch',
      `touches: ${tally.down} down, ${tally.up} up, ${tally.cancel} cancelled by the browser, ` +
        `${tally.captureFailed} pointer-capture failures; mode ${get(effectiveMode)}; ` +
        `control socket ${get(control.state).open ? 'open' : 'closed'}` +
        (tally.lost ? `; ${tally.lost} ended without a pointerup` : ''),
    );
    tally.down = tally.up = tally.cancel = tally.captureFailed = tally.lost = 0;
  }
  function countTouch(k: 'down' | 'up' | 'cancel' | 'captureFailed' | 'lost'): void {
    tally[k]++;
    if (report && tallyTimer === null) tallyTimer = setTimeout(flushTally, TOUCH_REPORT_MS);
  }
  function countPointer(type: string, k: keyof PointerTally): void {
    let t = ptrTally.get(type);
    if (!t) ptrTally.set(type, (t = { cancel: 0, lostCapture: 0, offPicture: 0, captureFailed: 0 }));
    t[k]++;
    if (report && tallyTimer === null) tallyTimer = setTimeout(flushTally, TOUCH_REPORT_MS);
  }
  off.push(flushTally);

  // --- pointer events ---
  let locked = false;
  on(document, 'pointerlockchange', () => {
    locked = document.pointerLockElement === surface;
    mouse.breakTrack();
  });

  on(surface, 'pointerdown', (e: PointerEvent) => {
    // Capture is a nicety (moves keep coming outside the surface); some browsers throw here for
    // pointers they consider inactive, and that must not stop the press from being handled.
    try {
      surface.setPointerCapture?.(e.pointerId);
    } catch {
      if (e.pointerType === 'touch') countTouch('captureFailed');
      else countPointer(e.pointerType, 'captureFailed');
    }
    if (e.pointerType === 'pen' && penIsPen()) {
      penEvents([e]);
      return;
    }
    if (e.pointerType === 'touch') {
      countTouch('down');
      if (get(effectiveMode) === 'touchscreen') {
        // A palm while the pen is near: ignored until it lifts.
        if (!paused && palm.down(e.pointerId)) digi.touch(fingers.down(e.pointerId, ...wirePoint(e), caps?.contacts ?? 1));
        return;
      }
      if (!rec.has(e.pointerId) && rec.idleSince(e.timeStamp - Tuning.TOUCH_STALE_MS)) {
        // Fingers silent for long: their pointerup was lost; a held drag must not stay held.
        countTouch('lost');
        rec.cancel();
      }
      rec.mode = get(effectiveMode) as TouchMode;
      rec.down(e.pointerId, e.clientX, e.clientY, e.timeStamp);
      return;
    }
    if (!mouse.absolute && e.pointerType === 'mouse' && !locked && get(pointerLock)) {
      void Promise.resolve(surface.requestPointerLock?.()).catch(() => {});
    }
    mouse.pointAt({ x: e.clientX, y: e.clientY });
    active.add(e.pointerId);
    syncButtons(e, true);
  });
  on(surface, 'pointermove', (e: PointerEvent) => {
    if (e.pointerType === 'pen' && penIsPen()) {
      // Every sample the browser merged into this event, so strokes stay smooth.
      const all = e.getCoalescedEvents?.() ?? [];
      penEvents(all.length ? all : [e]);
      return;
    }
    if (e.pointerType === 'touch') {
      if (fingers.has(e.pointerId)) {
        digi.touch(fingers.move(e.pointerId, ...wirePoint(e)));
        return;
      }
      if (palm.ignores(e.pointerId)) return;
      rec.move(e.pointerId, e.clientX, e.clientY, e.timeStamp);
    } else {
      if (locked && !mouse.absolute) {
        mouse.moveRemote(e.movementX * Tuning.REL_MOUSE_GAIN, e.movementY * Tuning.REL_MOUSE_GAIN);
      } else {
        mouse.pointAt({ x: e.clientX, y: e.clientY });
      }
      // A second button pressed or released while one is held comes as a move, not as
      // pointerdown/pointerup (Pointer Events "chorded buttons").
      if (active.has(e.pointerId)) syncButtons(e, null);
    }
  });
  /**
   * Make the buttons held by mouse, trackpad and pen match the event's `buttons` (the browser's
   * own state, so a press or release the events did not name is caught up): releases first, then
   * presses. `down` says what the event's `button` did (pointerdown, pointerup), null for a move.
   * Without `buttons` (synthetic events) only `button` counts.
   */
  function syncButtons(e: PointerEvent, down: boolean | null): void {
    const b = wireButton(e.button);
    let want: Set<number>;
    if (typeof e.buttons === 'number') {
      want = wireButtons(e.buttons);
    } else {
      if (down === null) return;
      want = new Set(mouseHeld);
    }
    if (b !== null && down !== null) {
      if (down) want.add(b);
      else want.delete(b);
    }
    for (const h of [...mouseHeld]) {
      if (!want.has(h)) {
        mouseHeld.delete(h);
        if (held.delete(h)) sender.button(h, false);
      }
    }
    for (const w of want) {
      if (!mouseHeld.has(w)) {
        mouseHeld.add(w);
        held.add(w);
        sender.button(w, true);
      }
    }
    if (mouseHeld.size === 0 && down === false) active.delete(e.pointerId);
  }
  const pointerUp = (e: PointerEvent) => {
    if (e.pointerType === 'pen' && penIsPen()) {
      if (e.type === 'pointercancel') {
        countPointer(e.pointerType, 'cancel');
        penLeave();
      } else penEvents([e]);
      return;
    }
    if (e.pointerType === 'touch') {
      if (fingers.has(e.pointerId)) {
        countTouch(e.type === 'pointercancel' ? 'cancel' : 'up');
        // A cancel's coordinates are not to be trusted: lift where the finger was.
        digi.touch(e.type === 'pointercancel' ? fingers.up(e.pointerId) : fingers.up(e.pointerId, ...wirePoint(e)));
        return;
      }
      if (palm.up(e.pointerId)) {
        countTouch(e.type === 'pointercancel' ? 'cancel' : 'up');
        return;
      }
      if (e.type === 'pointercancel') {
        countTouch('cancel');
        rec.cancel();
      } else {
        countTouch('up');
        rec.up(e.pointerId, e.timeStamp);
      }
      return;
    }
    if (e.type === 'pointercancel') {
      // The system took the pointer (iPadOS: trackpad, mouse and Pencil gestures). Its `button`
      // is -1, so it names nothing: release every button the pointer held.
      countPointer(e.pointerType, 'cancel');
      dropPointer(e.pointerId);
      return;
    }
    syncButtons(e, false);
  };
  /** Release every button a mouse, trackpad or pen pointer holds and forget the pointer. */
  function dropPointer(id: number): void {
    for (const b of mouseHeld) {
      if (held.delete(b)) sender.button(b, false);
    }
    mouseHeld.clear();
    active.delete(id);
  }
  on(surface, 'pointerup', pointerUp);
  on(surface, 'pointercancel', pointerUp);
  // A press that began on the picture but whose release lands elsewhere (capture failed or was
  // taken away): the event reaches the document instead. The surface's own events bubble here
  // after it handled them, when the pointer is already forgotten, so nothing is done twice.
  const strayUp = (e: PointerEvent) => {
    if (e.pointerType === 'pen' && penIsPen()) {
      if (pen.pressing) pointerUp(e); // still down: the surface never saw this end
      return;
    }
    if (e.pointerType === 'touch' ? !rec.has(e.pointerId) && !fingers.has(e.pointerId) && !palm.ignores(e.pointerId) : !active.has(e.pointerId)) return;
    if (e.pointerType !== 'touch') countPointer(e.pointerType, 'offPicture');
    pointerUp(e);
  };
  on(document, 'pointerup', strayUp);
  on(document, 'pointercancel', strayUp);
  // Capture lost while a button is held (the element was re-laid out, the system took it): the
  // release may never come to the picture, so release now. After a normal pointerup the
  // pointer is already forgotten. A touch keeps its target, its end still comes.
  on(surface, 'lostpointercapture', (e: PointerEvent) => {
    if (e.pointerType === 'pen' && penIsPen()) {
      if (pen.pressing) {
        countPointer(e.pointerType, 'lostCapture');
        penLeave();
      }
      return;
    }
    if (e.pointerType === 'touch' || !active.has(e.pointerId)) return;
    countPointer(e.pointerType, 'lostCapture');
    dropPointer(e.pointerId);
  });
  on(surface, 'pointerleave', (e: PointerEvent) => {
    if (e.pointerType === 'pen' && penIsPen()) penLeave();
    else if (e.pointerType !== 'touch') mouse.breakTrack();
  });
  // Palm rejection: where the pen is, whether it is sent as a pen or as a mouse. Without hover
  // the browser sends pointerleave right after the pen's pointerup.
  const penHere = (e: PointerEvent) => {
    if (e.pointerType === 'pen') penNear(true);
  };
  const penGone = (e: PointerEvent) => {
    if (e.pointerType === 'pen') penNear(false);
  };
  for (const t of ['pointerdown', 'pointermove', 'pointerup']) on(surface, t, penHere);
  for (const t of ['pointercancel', 'pointerleave']) on(surface, t, penGone);
  on(surface, 'wheel', (e: WheelEvent) => {
    e.preventDefault();
    sender.wheel(wheelTicks(e.deltaY, e.deltaMode));
  }, { passive: false });
  on(surface, 'contextmenu', (e: Event) => e.preventDefault());
  // Keep the system keyboard open while the user taps the screen: stop the focus change a touch would cause.
  on(surface, 'touchstart', (e: Event) => e.preventDefault(), { passive: false });
  // No finger left on the screen, yet the gesture still has one (its pointerup was lost, as
  // iPadOS Safari sometimes does): end it shortly after, releasing a held drag.
  let lostTimer: ReturnType<typeof setTimeout> | null = null;
  const touchesGone = (e: TouchEvent) => {
    if (e.touches?.length !== 0 || lostTimer !== null) return;
    lostTimer = setTimeout(() => {
      lostTimer = null;
      palm.forgetFingers();
      if (rec.size > 0 || fingers.size > 0) {
        countTouch('lost');
        rec.cancel();
        digi.touch(fingers.liftAll());
      }
    }, Tuning.TOUCH_LOST_MS);
  };
  on(surface, 'touchend', touchesGone);
  on(surface, 'touchcancel', touchesGone);
  off.push(() => {
    if (lostTimer !== null) clearTimeout(lostTimer);
  });
  on(surface, 'mousedown', (e: Event) => e.preventDefault());

  // --- keyboard (hardware and system soft keyboard) ---
  const field = document.createElement('textarea');
  field.setAttribute('data-hid-input', '');
  field.setAttribute('aria-label', 'Text to type on the remote computer');
  field.setAttribute('autocapitalize', 'off');
  field.setAttribute('autocomplete', 'off');
  field.setAttribute('autocorrect', 'off');
  field.setAttribute('spellcheck', 'false');
  field.rows = 1;
  // 16px font stops iOS zooming the page on focus; kept inside the top of the window so iOS does not scroll.
  field.style.cssText =
    'position:fixed;top:0;left:0;width:1px;height:1px;opacity:0;font-size:16px;border:0;padding:0;resize:none;pointer-events:none;';
  document.body.appendChild(field);
  off.push(() => field.remove());
  on(field, 'focus', () => softKeyboard.set(true));
  on(field, 'blur', () => softKeyboard.set(false));

  const foreign = (e: Event) => {
    const t = e.target as HTMLElement | null;
    return !!t && t !== field && (t.tagName === 'INPUT' || t.tagName === 'TEXTAREA' || t.isContentEditable);
  };
  on(window, 'keydown', (e: KeyboardEvent) => {
    if (paused || foreign(e) || e.isComposing || e.keyCode === 229) return;
    const code = e.code || codeFromKey(e.key);
    if (code && kb.hasKey(code)) {
      e.preventDefault();
      if (!e.repeat) kb.physical(code, true);
    } else if (!e.code && [...e.key].length === 1 && !e.ctrlKey && !e.metaKey) {
      // Soft keyboard (iOS): a character with no physical key.
      if (kb.typeChar(e.key)) e.preventDefault();
    }
  });
  on(window, 'keyup', (e: KeyboardEvent) => {
    if (paused || foreign(e)) return;
    const code = e.code || codeFromKey(e.key);
    if (!code || !kb.hasKey(code)) return;
    e.preventDefault();
    kb.physical(code, false);
    if (code === 'MetaLeft' || code === 'MetaRight') kb.releaseNonModifiers();
  });
  // Text that did not come through keydown (Android keyboards, dictation, composition).
  const flushField = () => {
    const text = field.value;
    field.value = '';
    for (const ch of text) kb.typeChar(ch);
  };
  on(field, 'input', (e: InputEvent) => {
    if (!e.isComposing) flushField();
  });
  on(field, 'compositionend', flushField);

  // --- fullscreen: keyboard lock so Esc, Alt+Tab and the Windows key reach the target ---
  const nav = navigator as Navigator & { keyboard?: { lock?: (codes?: string[]) => Promise<void>; unlock?: () => void } };
  on(document, 'fullscreenchange', () => {
    if (document.fullscreenElement) void nav.keyboard?.lock?.().catch(() => {});
    else nav.keyboard?.unlock?.();
  });

  // --- layout: re-clamp the view on resize or rotation; track the system keyboard ---
  if (typeof ResizeObserver === 'function') {
    const ro = new ResizeObserver(() => setView(view.v));
    ro.observe(surface);
    off.push(() => ro.disconnect());
  } else {
    on(window, 'resize', () => setView(view.v));
  }
  const vv = window.visualViewport;
  if (vv) {
    const upd = () => keyboardInset.set(Math.max(0, Math.round(window.innerHeight - vv.height - vv.offsetTop)));
    on(vv, 'resize', upd);
    on(vv, 'scroll', upd);
  }

  async function pasteText(text: string): Promise<PasteResult | null> {
    if (!text) return null;
    try {
      const r = await request('/api/hid/paste', {
        method: 'POST',
        credentials: 'same-origin',
        headers: { 'Content-Type': 'text/plain; charset=utf-8' },
        body: text,
      });
      return r.ok ? ((await r.json()) as PasteResult) : null;
    } catch {
      return null;
    }
  }

  const store = <T,>(s: Readable<T>) => ({ subscribe: s.subscribe });
  return {
    mods: { subscribe: (fn) => kb.subscribe(fn) },
    touchMode: store(touchMode),
    setTouchMode(m) {
      saveMode(m);
      touchMode.set(m);
    },
    penAsPen: store(penAsPen),
    setPenAsPen(on) {
      saveOn(PEN_KEY, on);
      penAsPen.set(on);
    },
    palmReject: store(palmReject),
    setPalmReject(on) {
      saveOn(PALM_KEY, on);
      palmReject.set(on);
    },
    effectiveMode: store(effectiveMode),
    pointerLock: store(pointerLock),
    setPointerLock(on) {
      saveLock(on);
      pointerLock.set(on);
      if (!on && document.pointerLockElement === surface) document.exitPointerLock?.();
    },
    softKeyboard: store(softKeyboard),
    keyboardInset: store(keyboardInset),
    zoomed: store(zoomed),
    tapModifier: (c) => kb.tapModifier(c),
    press: (c) => kb.press(c),
    chord: (c) => kb.chord(c),
    click(b) {
      if (!get(control.state).open) return;
      held.add(b);
      sender.button(b, true);
      held.delete(b);
      sender.button(b, false);
    },
    toggleSoftKeyboard() {
      if (document.activeElement === field) field.blur();
      else field.focus({ preventScroll: true });
    },
    resetView: () => setView(identityView),
    setPaused(p) {
      if (p === paused) return;
      if (p) {
        // Release first (this still goes out), then go quiet.
        releaseAll();
        paused = true;
      } else {
        paused = false;
        // Whatever the gesture code still believes is held was never sent.
        releaseLocal();
      }
    },
    async readClipboard() {
      try {
        return (await navigator.clipboard.readText()) || null;
      } catch {
        return null;
      }
    },
    pasteText,
    destroy() {
      releaseAll();
      off.forEach((f) => f());
      video.style.transform = '';
    },
  };
}

export { isModifierCode };
