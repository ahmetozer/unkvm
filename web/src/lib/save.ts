// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Ahmet OZER

// The Settings panel's Save (`GET /api/settings`, `POST /api/settings/save`): changes apply on the
// device at once but stay in memory; Save writes those that differ into its config file.

import { request } from './link';

export interface Unsaved { keys: string[]; readOnly: boolean }

const NAMES: Record<string, string> = {
  'video.bitrate_kbps': 'bitrate cap',
  'video.fps_limit': 'frame rate limit',
  'video.gop': 'keyframe interval',
  'video.auto_bitrate': 'auto bitrate',
  'video.capture': 'capture mode',
  'video.jpeg_decoder': 'JPEG decoder',
  'video.jpeg_quality': 'JPEG quality',
  'video.encoder': 'video encoder',
  'hid.pointer': 'pointer',
  'hid.pointer_area': 'captured display',
  'hid.pointer_bars': 'black bars',
  'hid.otg.digitizer': 'pen & touch',
  'hid.keep_awake.mode': 'keep awake',
  'hid.keep_awake.idle_secs': 'keep awake idle time',
  'hid.keep_awake.radius': 'keep awake radius',
  'hid.keep_awake.period_ms': 'keep awake circle time',
  'hid.keep_awake.interval_ms': 'keep awake move interval',
  'remote.enabled': 'remote access',
  'remote.resume_days': 'remembered login days',
  'nat.port_mapping': 'port mapping',
  'nat.stun': 'STUN',
};

export function unsavedText(u: Unsaved): string {
  if (!u.keys.length) return 'No unsaved changes.';
  const list = u.keys.map((k) => NAMES[k] ?? k).join(', ');
  return u.readOnly ? `Read-only system, lost at restart: ${list}.` : `Unsaved: ${list}.`;
}

// eslint-disable-next-line @typescript-eslint/no-explicit-any
function parse(j: any): Unsaved | null {
  if (!Array.isArray(j?.unsaved)) return null;
  return { keys: j.unsaved.map((c: { key?: unknown }) => String(c?.key)), readOnly: j.read_only === true };
}

/** null when the device cannot be asked. */
export async function loadUnsaved(f: typeof request = request): Promise<Unsaved | null> {
  try {
    const r = await f('/api/settings', { credentials: 'same-origin', cache: 'no-store' });
    return r.ok ? parse(await r.json()) : null;
  } catch {
    return null;
  }
}

/** Save; throws the device's reason when it could not. */
export async function saveSettings(f: typeof request = request): Promise<Unsaved | null> {
  const r = await f('/api/settings/save', { method: 'POST', credentials: 'same-origin' });
  const j = await r.json().catch(() => null);
  if (!r.ok) throw new Error(typeof j?.error === 'string' ? j.error : `The device refused (HTTP ${r.status}).`);
  return parse(j);
}
