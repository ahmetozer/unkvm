// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Ahmet OZER

// Grab a small copy of the shown picture (the <video> of WebRTC or the MJPEG <canvas>) for lib/bars.ts.
// About 160 px wide, drawn on a reused canvas; the caller samples about once a second.

import type { Pixels } from './bars';

let work: HTMLCanvasElement | null = null;

export function grab(source: HTMLVideoElement | HTMLCanvasElement, width = 160): Pixels | null {
  const sw = source instanceof HTMLVideoElement ? source.videoWidth : source.width;
  const sh = source instanceof HTMLVideoElement ? source.videoHeight : source.height;
  if (!(sw > 0 && sh > 0)) return null;
  const w = width;
  const h = Math.max(9, Math.round((width * sh) / sw));
  work ??= document.createElement('canvas');
  work.width = w;
  work.height = h;
  const g = work.getContext('2d', { willReadFrequently: true });
  if (!g) return null;
  try {
    g.drawImage(source, 0, 0, w, h);
    const d = g.getImageData(0, 0, w, h);
    return { width: w, height: h, data: d.data };
  } catch {
    return null;
  }
}
