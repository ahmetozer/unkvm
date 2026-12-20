// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Ahmet OZER

// Coordinate mapping: client (page) pixels <-> the remote picture. Pure.
//
// Layers, outermost first:
//   surface  : the element the video lives in (client rect `Rect`)
//   view     : local zoom/pan applied to the video element, `scale` and `tx,ty` in surface px
//              (displayed = untransformed * scale + t, origin at the surface's top-left)
//   letterbox: the <video> uses object-fit: contain, so the picture is centred with bars
//   picture  : the remote screen, normalised 0..1 on both axes
// Device rotation changes the surface rect (and usually the aspect ratio); every call takes the
// current rect, so nothing is cached across a rotation.

export interface Rect { left: number; top: number; width: number; height: number }
export interface Size { width: number; height: number }
export interface View { scale: number; tx: number; ty: number }
export interface Pt { x: number; y: number }

export const identityView: View = { scale: 1, tx: 0, ty: 0 };

/** Where object-fit: contain puts the picture inside a box of `box` size (box-local px). */
export function letterbox(box: Size, video: Size): Rect {
  if (!(video.width > 0 && video.height > 0) || !(box.width > 0 && box.height > 0)) {
    return { left: 0, top: 0, width: box.width, height: box.height };
  }
  const s = Math.min(box.width / video.width, box.height / video.height);
  const w = video.width * s;
  const h = video.height * s;
  return { left: (box.width - w) / 2, top: (box.height - h) / 2, width: w, height: h };
}

/** The picture's rectangle in client px after letterbox and view. */
export function pictureRect(surface: Rect, video: Size, view: View): Rect {
  const lb = letterbox(surface, video);
  return {
    left: surface.left + lb.left * view.scale + view.tx,
    top: surface.top + lb.top * view.scale + view.ty,
    width: lb.width * view.scale,
    height: lb.height * view.scale,
  };
}

/** Client point to normalised picture coordinates; `clamp` pins points in the bars to the edge. */
export function clientToNorm(p: Pt, surface: Rect, video: Size, view: View, clamp = true): Pt {
  const r = pictureRect(surface, video, view);
  let x = (p.x - r.left) / r.width;
  let y = (p.y - r.top) / r.height;
  if (!Number.isFinite(x) || !Number.isFinite(y)) return { x: 0.5, y: 0.5 };
  if (clamp) {
    x = Math.max(0, Math.min(1, x));
    y = Math.max(0, Math.min(1, y));
  }
  return { x, y };
}

export function normToClient(n: Pt, surface: Rect, video: Size, view: View): Pt {
  const r = pictureRect(surface, video, view);
  return { x: r.left + n.x * r.width, y: r.top + n.y * r.height };
}

export function insidePicture(p: Pt, surface: Rect, video: Size, view: View): boolean {
  const r = pictureRect(surface, video, view);
  return p.x >= r.left && p.x <= r.left + r.width && p.y >= r.top && p.y <= r.top + r.height;
}

/** Keep the zoomed surface covering the viewport: no empty space beyond the edges when scale > 1. */
export function clampView(v: View, surface: Size, zmin: number, zmax: number): View {
  const scale = Math.max(zmin, Math.min(zmax, v.scale));
  const minTx = surface.width * (1 - scale);
  const minTy = surface.height * (1 - scale);
  return {
    scale,
    tx: Math.max(minTx, Math.min(0, v.tx)),
    ty: Math.max(minTy, Math.min(0, v.ty)),
  };
}

/** Zoom by `factor` keeping the surface-local point `anchor` fixed, then pan by `pan` (surface px). */
export function zoomAt(v: View, factor: number, anchor: Pt, pan: Pt, surface: Size, zmin: number, zmax: number): View {
  const scale = Math.max(zmin, Math.min(zmax, v.scale * factor));
  const k = scale / v.scale;
  return clampView(
    { scale, tx: anchor.x - (anchor.x - v.tx) * k + pan.x, ty: anchor.y - (anchor.y - v.ty) * k + pan.y },
    surface,
    zmin,
    zmax,
  );
}

/** Pan the view (if zoomed) just enough that the surface-local point `p` is at least `margin` (fraction of the surface) inside. */
export function followPoint(v: View, p: Pt, surface: Size, margin: number): View {
  if (v.scale <= 1) return v;
  const mx = surface.width * margin;
  const my = surface.height * margin;
  let { tx, ty } = v;
  if (p.x < mx) tx += mx - p.x;
  else if (p.x > surface.width - mx) tx -= p.x - (surface.width - mx);
  if (p.y < my) ty += my - p.y;
  else if (p.y > surface.height - my) ty -= p.y - (surface.height - my);
  return clampView({ scale: v.scale, tx, ty }, surface, 1, v.scale);
}

export function viewCss(v: View): string {
  return v.scale === 1 && v.tx === 0 && v.ty === 0 ? '' : `translate(${v.tx}px, ${v.ty}px) scale(${v.scale})`;
}
