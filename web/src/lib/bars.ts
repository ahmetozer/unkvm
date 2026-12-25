// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Ahmet OZER

// Black bars around the picture, as the device finds them (src/video/bars.rs; the `content` of the
// `pointer` message): a source whose shape differs from the capture mode arrives letterboxed or
// pillarboxed, and the picture inside the bars has the source's shape with square pixels. The
// device maps the pointer through that picture itself; the page only uses it for the picture
// shape (lib/shape.ts) and to show it in Settings. Pure: no DOM here.

import type { Content } from './pointer';
import type { Dim } from './shape';

const COMMON: [string, number][] = [
  ['16:9', 16 / 9],
  ['16:10', 16 / 10],
  ['4:3', 4 / 3],
  ['5:4', 5 / 4],
  ['3:2', 3 / 2],
  ['21:9', 21 / 9],
];

/** The nearest common shape when within 4 %, else the raw value rounded to 0.01. */
export function snapAspect(a: number): number {
  const hit = COMMON.find(([, v]) => Math.abs(a / v - 1) < 0.04);
  return hit ? hit[1] : Math.round(a * 100) / 100;
}

/** The bars found on the frame in use now, or null (none, or found on another frame size). */
export function barsOn(content: Content | null | undefined, frame: Dim | null): Content | null {
  if (!content || !frame || content.width !== frame.width || content.height !== frame.height) return null;
  return content.w > 0 && content.h > 0 ? content : null;
}

/** The source's shape from the picture inside the bars, snapped. */
export function contentAspect(c: Content): number {
  return snapAspect(c.w / c.h);
}

/** "1570×1080 inside black bars" (Settings), or what is known without bars. */
export function barsText(c: Content | null): string {
  return c ? `${c.w}×${c.h} inside black bars` : 'no black bars found';
}
