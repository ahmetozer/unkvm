// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Ahmet OZER

import { describe, expect, it } from 'vitest';
import {
  clampView, clientToNorm, followPoint, identityView, insidePicture, letterbox, normToClient, pictureRect, viewCss, zoomAt,
} from './geometry';

const video = { width: 1920, height: 1080 };
const close = (a: number, b: number) => expect(a).toBeCloseTo(b, 6);

describe('letterbox', () => {
  it('pillarboxes a wide picture in a tall box (phone portrait)', () => {
    const r = letterbox({ width: 400, height: 800 }, video);
    close(r.width, 400);
    close(r.height, 225);
    close(r.left, 0);
    close(r.top, 287.5);
  });
  it('letterboxes in a wide box with a different ratio', () => {
    const r = letterbox({ width: 1000, height: 1000 }, { width: 1280, height: 1024 });
    close(r.width, 1000);
    close(r.height, 800);
    close(r.top, 100);
  });
  it('pillars on the sides when the box is wider than the picture', () => {
    const r = letterbox({ width: 1600, height: 600 }, video);
    close(r.height, 600);
    close(r.width, 1066.6666667);
    close(r.left, 266.6666667);
  });
  it('unknown video size fills the box', () => {
    expect(letterbox({ width: 10, height: 20 }, { width: 0, height: 0 })).toEqual({ left: 0, top: 0, width: 10, height: 20 });
  });
});

describe('client to picture', () => {
  const surface = { left: 100, top: 50, width: 800, height: 600 };
  it('maps the corners and centre of the picture', () => {
    const r = pictureRect(surface, video, identityView);
    const tl = clientToNorm({ x: r.left, y: r.top }, surface, video, identityView);
    const br = clientToNorm({ x: r.left + r.width, y: r.top + r.height }, surface, video, identityView);
    close(tl.x, 0); close(tl.y, 0); close(br.x, 1); close(br.y, 1);
    const c = clientToNorm({ x: 500, y: 350 }, surface, video, identityView);
    close(c.x, 0.5); close(c.y, 0.5);
  });
  it('clamps points in the bars; can report them unclamped', () => {
    const bar = { x: 500, y: 60 };
    expect(clientToNorm(bar, surface, video, identityView).y).toBe(0);
    expect(clientToNorm(bar, surface, video, identityView, false).y).toBeLessThan(0);
    expect(insidePicture(bar, surface, video, identityView)).toBe(false);
    expect(insidePicture({ x: 500, y: 350 }, surface, video, identityView)).toBe(true);
  });
  it('round-trips through normToClient with zoom and pan', () => {
    const view = { scale: 2.5, tx: -300, ty: -120 };
    for (const n of [{ x: 0.1, y: 0.9 }, { x: 0.5, y: 0.5 }, { x: 0.77, y: 0.03 }]) {
      const c = normToClient(n, surface, video, view);
      const b = clientToNorm(c, surface, video, view, false);
      close(b.x, n.x); close(b.y, n.y);
    }
  });
  it('zoom 2 about the surface origin doubles distances from it', () => {
    const view = { scale: 2, tx: 0, ty: 0 };
    const r = pictureRect(surface, video, view);
    close(r.width, 1600);
    close(r.left, 100 + 0 * 2); // lb.left is 0 here (width-limited)
  });
  it('device rotation: same picture, new surface, still maps corners', () => {
    const portrait = { left: 0, top: 0, width: 390, height: 844 };
    const landscape = { left: 0, top: 0, width: 844, height: 390 };
    for (const s of [portrait, landscape]) {
      const r = pictureRect(s, video, identityView);
      const tl = clientToNorm({ x: r.left + 1, y: r.top + 1 }, s, video, identityView);
      expect(tl.x).toBeLessThan(0.01);
      expect(tl.y).toBeLessThan(0.01);
      const mid = clientToNorm({ x: s.width / 2, y: s.height / 2 }, s, video, identityView);
      close(mid.x, 0.5); close(mid.y, 0.5);
    }
    // portrait: the picture is 390 wide, centred vertically; landscape: 693 wide, full height
    close(pictureRect(portrait, video, identityView).width, 390);
    close(pictureRect(landscape, video, identityView).height, 390);
    close(pictureRect(landscape, video, identityView).width, 693.3333333);
  });
});

describe('view', () => {
  const box = { width: 400, height: 300 };
  it('clamps so the zoomed content always covers the surface', () => {
    expect(clampView({ scale: 2, tx: 50, ty: 50 }, box, 1, 6)).toEqual({ scale: 2, tx: 0, ty: 0 });
    expect(clampView({ scale: 2, tx: -999, ty: -999 }, box, 1, 6)).toEqual({ scale: 2, tx: -400, ty: -300 });
    expect(clampView({ scale: 0.3, tx: 10, ty: 10 }, box, 1, 6)).toEqual({ scale: 1, tx: 0, ty: 0 });
    expect(clampView({ scale: 40, tx: 0, ty: 0 }, box, 1, 6).scale).toBe(6);
  });
  it('zooms around the anchor so that point stays put', () => {
    const v = zoomAt(identityView, 2, { x: 300, y: 150 }, { x: 0, y: 0 }, box, 1, 6);
    expect(v.scale).toBe(2);
    // anchor stays at the same displayed place
    close(300 * 2 + v.tx, 300);
    close(150 * 2 + v.ty, 150);
  });
  it('pan moves the view and is clamped', () => {
    const v = zoomAt({ scale: 2, tx: -100, ty: -100 }, 1, { x: 0, y: 0 }, { x: 30, y: -500 }, box, 1, 6);
    expect(v).toEqual({ scale: 2, tx: -70, ty: -300 });
  });
  it('follows a point near an edge only when zoomed', () => {
    expect(followPoint(identityView, { x: 0, y: 0 }, box, 0.1)).toBe(identityView);
    const v = followPoint({ scale: 2, tx: -200, ty: -150 }, { x: 5, y: 150 }, box, 0.1);
    expect(v.tx).toBe(-200 + 35);
    expect(v.ty).toBe(-150);
  });
  it('css string', () => {
    expect(viewCss(identityView)).toBe('');
    expect(viewCss({ scale: 2, tx: -5, ty: -6 })).toBe('translate(-5px, -6px) scale(2)');
  });
});
