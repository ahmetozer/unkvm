// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Ahmet OZER

// Where the toolbar sits: snapped to one of six docks (top/bottom × left/centre/right) or free
// where it was dropped, possibly collapsed to a pill; remembered per browser. Pure (the DOM part is
// views/Toolbar.svelte).

export const DOCKS = ['tl', 'tc', 'tr', 'bl', 'bc', 'br'] as const;
export type Dock = (typeof DOCKS)[number];

/** Free: `x`, `y` are the toolbar's centre as fractions (0..1) of the viewport. */
export type ToolbarPrefs =
  | { mode: 'dock'; dock: Dock; collapsed: boolean }
  | { mode: 'free'; x: number; y: number; collapsed: boolean };

export const TOOLBAR_KEY = 'unkvm.toolbar';
export const DEFAULT_TOOLBAR: ToolbarPrefs = { mode: 'dock', dock: 'tc', collapsed: false };

/** A press that moves less than this is a tap. */
export const DRAG_THRESHOLD = 6;
/** The pointer this close to the bar (or the pill) reveals it. */
export const REVEAL_PAD = 24;
/** A release this close to a dock's resting place snaps to it. */
export const SNAP_RADIUS = 32;
/** Gap between a docked bar and the screen's edges (or safe areas). */
export const MARGIN = 8;

export interface Point { x: number; y: number }
export interface Size { width: number; height: number }
/** The region of the viewport the toolbar may occupy: inside the margins and safe areas, above the on-screen keys. */
export interface Area { left: number; top: number; right: number; bottom: number }

export function isDock(v: unknown): v is Dock {
  return DOCKS.includes(v as Dock);
}

const fraction = (v: unknown): v is number => typeof v === 'number' && v >= 0 && v <= 1;

export function loadToolbar(store: Pick<Storage, 'getItem'> | null): ToolbarPrefs {
  try {
    const j = JSON.parse(store?.getItem(TOOLBAR_KEY) ?? 'null');
    if (j?.v === 1 && typeof j.collapsed === 'boolean') {
      if (j.mode === 'dock' && isDock(j.dock)) return { mode: 'dock', dock: j.dock, collapsed: j.collapsed };
      if (j.mode === 'free' && fraction(j.x) && fraction(j.y)) return { mode: 'free', x: j.x, y: j.y, collapsed: j.collapsed };
    }
  } catch {
    /* unreadable: the default */
  }
  return { ...DEFAULT_TOOLBAR };
}

export function saveToolbar(store: Pick<Storage, 'setItem'> | null, p: ToolbarPrefs): void {
  try {
    store?.setItem(TOOLBAR_KEY, JSON.stringify({ v: 1, ...p }));
  } catch {
    /* private mode or full: not remembered */
  }
}

/** The centre closest to `c` at which the whole box is inside the area (its middle when it does not fit). */
export function clampCentre(c: Point, area: Area, box: Size): Point {
  const axis = (v: number, from: number, to: number, size: number) =>
    to - from <= size ? (from + to) / 2 : Math.min(to - size / 2, Math.max(from + size / 2, v));
  return { x: axis(c.x, area.left, area.right, box.width), y: axis(c.y, area.top, area.bottom, box.height) };
}

/** The centre of a box resting at a dock. */
export function dockCentre(d: Dock, area: Area, box: Size): Point {
  const x = d[1] === 'l' ? area.left + box.width / 2 : d[1] === 'r' ? area.right - box.width / 2 : (area.left + area.right) / 2;
  const y = d[0] === 't' ? area.top + box.height / 2 : area.bottom - box.height / 2;
  return { x, y };
}

/** The dock nearest to `c`; where the columns coincide (a full-width bar) the centre column wins. */
export function nearestDock(c: Point, area: Area, box: Size): Dock {
  const far = (d: Dock) => Math.hypot(c.x - dockCentre(d, area, box).x, c.y - dockCentre(d, area, box).y);
  return (['tc', 'bc', 'tl', 'tr', 'bl', 'br'] as const).reduce<Dock>((best, d) => (far(d) < far(best) - 0.5 ? d : best), 'tc');
}

/** The dock a release with the box centred at `c` snaps to; null: it stays where it is. */
export function snapDock(c: Point, area: Area, box: Size): Dock | null {
  const d = nearestDock(c, area, box);
  const at = dockCentre(d, area, box);
  return Math.hypot(c.x - at.x, c.y - at.y) <= SNAP_RADIUS ? d : null;
}

/** Where the toolbar's centre is drawn: at its dock, or at its free place kept on screen. */
export function centreOf(p: ToolbarPrefs, viewport: Size, area: Area, box: Size): Point {
  if (p.mode === 'dock') return dockCentre(p.dock, area, box);
  return clampCentre({ x: p.x * viewport.width, y: p.y * viewport.height }, area, box);
}

/** What a release leaves: snapped to a dock, or free at this place. */
export function released(c: Point, viewport: Size, area: Area, box: Size, collapsed: boolean): ToolbarPrefs {
  const dock = snapDock(c, area, box);
  if (dock) return { mode: 'dock', dock, collapsed };
  const at = clampCentre(c, area, box);
  const unit = (v: number) => Math.min(1, Math.max(0, v));
  return { mode: 'free', x: unit(at.x / viewport.width), y: unit(at.y / viewport.height), collapsed };
}

/** A notice keeps clear of a toolbar within this distance of its edge. */
const ZONE = 64;

/**
 * What the toolbar, drawn from `top` to `bottom`, takes from the notices: `below`, where the ones
 * at the top start (null: it is not up there), and `above`, how much the ones at the bottom move
 * up from `floor` (the bottom of the free space: above the safe area or the on-screen keys).
 */
export function clearance(box: { top: number; bottom: number }, safeTop: number, floor: number): { below: number | null; above: number } {
  return {
    below: box.top < safeTop + ZONE ? box.bottom + 6 : null,
    above: box.bottom > floor - ZONE ? Math.max(0, floor - box.top - 2) : 0,
  };
}

/** Where a key on the focused handle moves the toolbar; null for keys that do not move it. */
export function nextDock(dock: Dock, key: string): Dock | null {
  const row = dock[0] as 't' | 'b';
  const cols = ['l', 'c', 'r'] as const;
  const col = cols.indexOf(dock[1] as 'l' | 'c' | 'r');
  switch (key) {
    case 'ArrowLeft':
      return `${row}${cols[Math.max(0, col - 1)]}`;
    case 'ArrowRight':
      return `${row}${cols[Math.min(2, col + 1)]}`;
    case 'ArrowUp':
      return `t${cols[col]}`;
    case 'ArrowDown':
      return `b${cols[col]}`;
    case 'Home':
      return 'tc';
    default:
      return null;
  }
}

/** The dock in words. */
export function dockText(d: Dock): string {
  const col = { l: 'left', c: 'centre', r: 'right' }[d[1] as 'l' | 'c' | 'r'];
  return `${d[0] === 't' ? 'top' : 'bottom'} ${col}`;
}

/** Is the point within `pad` px of the box? */
export function revealHit(p: Point, box: { left: number; top: number; right: number; bottom: number }, pad = REVEAL_PAD): boolean {
  return p.x >= box.left - pad && p.x <= box.right + pad && p.y >= box.top - pad && p.y <= box.bottom + pad;
}

export function isDrag(dx: number, dy: number): boolean {
  return Math.hypot(dx, dy) >= DRAG_THRESHOLD;
}
