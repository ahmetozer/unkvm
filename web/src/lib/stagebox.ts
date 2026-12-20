// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Ahmet OZER

// Where the remote picture may be drawn while the on-screen keys and the system keyboard are open. Pure.
//
// iOS does not resize the layout viewport when the keyboard opens; it shrinks only the visual viewport
// (window.visualViewport). Position:fixed boxes live in layout-viewport coordinates, so the visible area is
// [offsetTop, offsetTop + height) of the layout viewport, and everything is derived from that.

export interface Box { left: number; top: number; width: number; height: number }

export interface VisualViewportLike { width: number; height: number; offsetLeft: number; offsetTop: number }

export interface StageInput {
  /** window.visualViewport (or the layout viewport when unsupported). */
  viewport: VisualViewportLike;
  /** Height of the key bar (0 when closed). */
  barHeight: number;
  /** The system keyboard covers the bottom of the page. */
  keyboardOpen: boolean;
  /** Space the toolbar and the top safe area take, reserved only while the keyboard is open. */
  topReserve: number;
}

/** The visible, unobstructed area, in layout-viewport (position:fixed) coordinates. */
export function stageBox(i: StageInput): Box {
  const v = i.viewport;
  const top = v.offsetTop + (i.keyboardOpen ? Math.max(0, i.topReserve) : 0);
  const bottom = v.offsetTop + v.height - Math.max(0, i.barHeight);
  return { left: v.offsetLeft, top, width: v.width, height: Math.max(0, bottom - top) };
}

/** The largest box of aspect ratio `aspect` (w/h) centred in `area`; what object-fit: contain draws. */
export function fitBox(area: Box, aspect: number): Box {
  if (!(aspect > 0) || !(area.width > 0) || !(area.height > 0)) return { ...area };
  const w = Math.min(area.width, area.height * aspect);
  const h = w / aspect;
  return { left: area.left + (area.width - w) / 2, top: area.top + (area.height - h) / 2, width: w, height: h };
}
