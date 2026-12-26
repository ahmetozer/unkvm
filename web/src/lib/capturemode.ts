// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Ahmet OZER

// Capture mode choice: the dongle's MJPEG resolutions and frame rates as the server lists them
// (`capture` in GET /api/video/settings), and what the panel shows and sends.

export interface CaptureMode {
  width: number;
  height: number;
  fps: number;
}

export interface ModeSize {
  width: number;
  height: number;
  /** Frame rates offered at this size, fastest first. */
  fps: number[];
}

export interface CaptureInfo {
  modes: ModeSize[];
  /** In use now; null when not streaming. */
  current: CaptureMode | null;
  wanted: CaptureMode;
  /** The video source is running (a change is applied at once, not at the next start). */
  active: boolean;
  error: string | null;
}

export const sizeKey = (w: number, h: number): string => `${w}x${h}`;
export const sizeLabel = (s: { width: number; height: number }): string => `${s.width}×${s.height}`;
export const modeLabel = (m: CaptureMode): string => `${sizeLabel(m)} · ${m.fps} fps`;

/** The frame rate to use at a new size: the current one if offered, else the nearest below it, else the lowest. */
export function pickFps(size: ModeSize, want: number): number {
  if (size.fps.includes(want)) return want;
  const below = size.fps.filter((f) => f <= want);
  if (below.length) return Math.max(...below);
  return Math.min(...size.fps);
}

/** The mode to ask for after choosing a size (keeps the rate if it can). */
export function modeForSize(info: CaptureInfo, key: string, fps: number): CaptureMode | null {
  const s = info.modes.find((m) => sizeKey(m.width, m.height) === key);
  return s ? { width: s.width, height: s.height, fps: pickFps(s, fps) } : null;
}

/** What the capture is set to, for display: the running mode, else the wanted one. */
export function shownMode(info: CaptureInfo): CaptureMode {
  return info.current ?? info.wanted;
}

export function offeredModes(info: CaptureInfo | null | undefined): boolean {
  return !!info && info.modes.length > 0;
}

/** "Capturing 1280x720 · 30 fps", or what is pending. */
export function captureSummary(info: CaptureInfo): string {
  if (info.current) return `Capturing ${modeLabel(info.current)}`;
  return `Set to ${modeLabel(info.wanted)} (used when video starts)`;
}

/** `capture` from a settings reply, or null for a source without selectable modes. */
// eslint-disable-next-line @typescript-eslint/no-explicit-any
export function parseCapture(j: any): CaptureInfo | null {
  const c = j?.capture;
  if (!c || !Array.isArray(c.modes)) return null;
  const mode = (m: unknown): CaptureMode | null => {
    const o = m as Partial<CaptureMode> | null;
    return o && Number.isFinite(o.width) && Number.isFinite(o.height) && Number.isFinite(o.fps) ? (o as CaptureMode) : null;
  };
  const wanted = mode(c.wanted);
  if (!wanted) return null;
  return {
    modes: c.modes.filter((s: ModeSize) => s && Array.isArray(s.fps) && s.fps.length > 0),
    current: mode(c.current),
    wanted,
    active: c.active === true,
    error: typeof c.error === 'string' ? c.error : null,
  };
}

/** The sizes for the select: the offered ones, plus the one in use when the device does not list it. */
export function sizeOptions(info: CaptureInfo): ModeSize[] {
  const m = shownMode(info);
  const has = info.modes.some((s) => s.width === m.width && s.height === m.height);
  return has ? info.modes : [{ width: m.width, height: m.height, fps: [m.fps] }, ...info.modes];
}

/** The frame rates for the select at the shown size (the shown rate included even if not listed). */
export function rateOptions(info: CaptureInfo): number[] {
  const m = shownMode(info);
  const own = info.modes.find((s) => s.width === m.width && s.height === m.height)?.fps ?? [];
  return own.includes(m.fps) ? own : [m.fps, ...own];
}

/** The capture device's JPEG quality: 1 to 100, 0 for the device's own. */
export interface JpegQuality {
  value: number;
  error: string | null;
}

/** `jpeg_quality` from a settings reply, or null when the device has no such setting. */
// eslint-disable-next-line @typescript-eslint/no-explicit-any
export function parseQuality(j: any): JpegQuality | null {
  const q = j?.jpeg_quality;
  if (q?.supported !== true || !Number.isFinite(q.value)) return null;
  return { value: q.value, error: typeof q.error === 'string' ? q.error : null };
}
