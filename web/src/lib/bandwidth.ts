// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Ahmet OZER

// Bandwidth panel: settings API and the figures shown side by side.

import { request } from './link';

export interface Preset {
  name: string;
  bitrate_kbps: number;
  fps_limit: number;
}

export interface Settings {
  bitrate_kbps: number;
  fps_limit: number;
  gop: number;
  auto: boolean;
  presets: Preset[];
  /** Only in a `PUT` reply: false when the change was applied but not saved. */
  saved?: boolean;
  /** The config disk is read-only: nothing was written (not an error). */
  read_only?: boolean;
  /** A write was tried and failed: short reason. */
  save_error?: string;
  /** The JPEG decoder setting: "auto", "software" or "hardware" (applies to the running pipeline). */
  jpeg_decoder?: 'auto' | 'software' | 'hardware';
  /** The capture device's JPEG quality; a `PUT` takes the number (0: the device's own). */
  jpeg_quality?: unknown;
  /** The video encoder setting: "auto", "hardware" (H.264) or "software" (VP8), switched live. */
  encoder?: 'auto' | 'hardware' | 'software';
  /** Only in replies: encoder choices this device cannot make, with the reason. */
  encoder_unavailable?: Partial<Record<'auto' | 'hardware' | 'software', string>>;
  /** The dongle's modes and the one in use; null for a source without selectable modes. */
  capture?: unknown;
  /** Only in a `PUT` reply with `capture`: nobody is capturing, the mode is used at the next start. */
  capture_pending?: boolean;
}

/** A quiet one-line note after a change that was applied but not saved, or '' when it was saved. */
export function saveNote(s: Pick<Settings, 'saved' | 'read_only' | 'save_error'> | null | undefined): string {
  if (!s || s.saved !== false) return '';
  if (s.read_only) return 'Not saved: read-only system.';
  const why = s.save_error ? ` (${s.save_error})` : '';
  return `Applied, but could not be saved${why}: it will be lost at restart.`;
}

export type Reason = 'cap' | 'no_estimate' | 'estimate' | 'floor';

/** What the panel shows, from `GET /api/video/stats`. */
export interface BandwidthView {
  capKbps: number | null;
  estimateKbps: number | null;
  /** What the encoder is set to. */
  effectiveKbps: number | null;
  effectiveFps: number | null;
  /** What the encoder produced over the last second. */
  measuredKbps: number | null;
  reason: Reason | null;
  viewers: number;
  /** Several viewers and the slowest one sets the rate. */
  sharedLimit: boolean;
  /** On the Pi: capture to encoded frame (decode included), median over the last second, ms. */
  captureToEncodedMs: number | null;
  /** On the Pi: longest wait of a frame in the WebRTC send queue (pacer), last second, ms. */
  sendWaitMs: number | null;
}

export const emptyView: BandwidthView = {
  capKbps: null,
  estimateKbps: null,
  effectiveKbps: null,
  effectiveFps: null,
  measuredKbps: null,
  reason: null,
  viewers: 0,
  sharedLimit: false,
  captureToEncodedMs: null,
  sendWaitMs: null,
};

const num = (v: unknown): number | null => (typeof v === 'number' && Number.isFinite(v) ? v : null);

// eslint-disable-next-line @typescript-eslint/no-explicit-any
export function viewFromStats(s: any): BandwidthView {
  const bw = s?.webrtc?.bandwidth ?? {};
  const reason = (bw.reason ?? null) as Reason | null;
  const viewers = num(bw.viewers) ?? 0;
  return {
    capKbps: num(bw.cap_kbps) ?? num(s?.settings?.bitrate_kbps),
    estimateKbps: num(bw.estimate_kbps),
    effectiveKbps: num(bw.effective_kbps),
    effectiveFps: num(bw.effective_fps_limit),
    measuredKbps: num(s?.video?.bitrate_kbps),
    reason,
    viewers,
    sharedLimit: viewers > 1 && (reason === 'estimate' || reason === 'floor'),
    captureToEncodedMs: num(s?.video?.capture_to_encoded_ms_median),
    sendWaitMs: maxOf((s?.webrtc?.sessions ?? []).map((x: { send_wait_ms?: unknown }) => num(x?.send_wait_ms))),
  };
}

function maxOf(v: (number | null)[]): number | null {
  const n = v.filter((x): x is number => x !== null);
  return n.length ? Math.max(...n) : null;
}

/**
 * Delay from the Pi's capture to the browser's decoded picture: the Pi's own
 * figures plus the browser's estimate (round trip / 2 + jitter buffer + decode).
 * Leaves out the capture device itself and the display. Null without the
 * browser's part; the Pi's parts count as 0 when unknown.
 */
export function totalDelayMs(browserMs: number | null, v: Pick<BandwidthView, 'captureToEncodedMs' | 'sendWaitMs'>): number | null {
  if (browserMs === null) return null;
  return browserMs + (v.captureToEncodedMs ?? 0) + (v.sendWaitMs ?? 0);
}

/** The preset the settings equal, if any. */
export function matchPreset(s: Pick<Settings, 'bitrate_kbps' | 'fps_limit'>, presets: Preset[]): string | null {
  return presets.find((p) => p.bitrate_kbps === s.bitrate_kbps && p.fps_limit === s.fps_limit)?.name ?? null;
}

export function fmtKbps(v: number | null): string {
  if (v === null) return '-';
  return v >= 1000 ? `${(v / 1000).toFixed(1)} Mbit/s` : `${v.toFixed(0)} kbit/s`;
}

export function reasonText(v: BandwidthView): string {
  switch (v.reason) {
    case 'cap':
      return 'At your cap';
    case 'no_estimate':
      return 'No network estimate yet';
    case 'estimate':
      return 'Limited by the network';
    case 'floor':
      return `Slow network: frame rate lowered to ${v.effectiveFps ?? '-'} fps`;
    default:
      return '';
  }
}

export const SLIDER_MIN = 200;
export const SLIDER_MAX = 20000;

async function call(method: string, body?: unknown): Promise<Settings> {
  const r = await request('/api/video/settings', {
    method,
    credentials: 'same-origin',
    headers: body ? { 'Content-Type': 'application/json' } : undefined,
    body: body ? JSON.stringify(body) : undefined,
  });
  const j = await r.json().catch(() => ({}));
  if (!r.ok) throw new Error((j as { error?: string }).error ?? `Error ${r.status}`);
  return j as Settings;
}

export const getSettings = () => call('GET');
export const putSettings = (
  patch: Partial<Omit<Settings, 'presets' | 'capture' | 'capture_pending' | 'encoder_unavailable' | 'jpeg_quality'>> & { jpeg_quality?: number; preset?: string; capture?: { width: number; height: number; fps: number } },
) => call('PUT', patch);

/** The whole `GET /api/video/stats` document. */
// eslint-disable-next-line @typescript-eslint/no-explicit-any
export async function getFullStats(): Promise<any> {
  const r = await request('/api/video/stats', { credentials: 'same-origin', cache: 'no-store' });
  if (!r.ok) throw new Error(`Error ${r.status}`);
  return r.json();
}

export async function getStats(): Promise<BandwidthView> {
  return viewFromStats(await getFullStats());
}
