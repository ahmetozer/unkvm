// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Ahmet OZER

// Keyboard and mouse status lights, with the meaning of PiKVM's (kvmd's) lights:
// red = the HID microcontroller is offline; yellow = it answers, but this device (keyboard or
// mouse) is offline on the target, or the HID is busy (resetting, asked for a reset, switching
// outputs); green = online and not busy; gray = nothing known (control channel closed).
//
// What "online" proves: the MCU firmware reports a device online while the target's USB host has
// configured it, has not suspended the bus and is polling that endpoint (tud_ready() and
// tud_hid_n_ready() in the PiKVM Pico HID firmware). So green = the target's USB side is awake and
// reading; it does not prove the operating system acts on the keys. Offline = the host suspended
// the bus or is not reading (asleep or powered off, or no USB host at all).

import type { HidInfo, InputStatsMsg } from './control';
import type { HelperInfo } from './helper';

export type Led = 'green' | 'yellow' | 'red' | 'gray';

export interface Indicator {
  led: Led;
  /** Short state word shown next to the light: never colour alone. */
  label: string;
  /** One sentence for the tooltip and screen readers. */
  detail: string;
}

/** Error counts by kind, as in the server's `hid_stats` message. */
export interface HidErrorCounts {
  no_response: number;
  bad_crc: number;
  timeout: number;
  crc_error: number;
  unknown: number;
  rebooted: number;
  invalid: number;
}

/** `hid_stats` message. */
export interface HidStats {
  can_reset: boolean;
  events_sent: number;
  pings_sent: number;
  ok_replies: number;
  error_replies: number;
  errors: HidErrorCounts;
  last_ok_age_ms: number | null;
  last_error: string | null;
  last_error_age_ms: number | null;
  resets: number;
  /** Reset levels that can work now (`reset`, `replug`). */
  reset_levels?: string[];
  /** Who resets: `local` or `helper`. */
  reset_by?: string;
  /** Why a level is missing. */
  reset_note?: string;
}

function one(name: 'Keyboard' | 'Mouse', open: boolean, hid: HidInfo | null, helper: HelperInfo | null): Indicator {
  if (!open || !hid) return { led: 'gray', label: 'Unknown', detail: `${name}: not connected to the device` };
  const fn = name === 'Keyboard' ? 'keyboard' : 'pointer';
  if (helper && helper.functions.used.includes(fn)) {
    // This function comes from the USB helper (docs/link.md).
    if (!helper.connected) return { led: 'red', label: 'No helper', detail: `${name}: USB helper not connected` };
    const usb = helper.usb_state;
    if (usb && usb !== 'configured') return { led: 'yellow', label: 'Target not reading', detail: `${name}: target not reading (USB ${usb})` };
  }
  if (!hid.online) return { led: 'red', label: 'Offline', detail: `${name}: the HID microcontroller does not answer` };
  if (hid.busy) return { led: 'yellow', label: 'Busy', detail: `${name}: the HID is busy (resetting or switching outputs)` };
  const up = name === 'Keyboard' ? hid.keyboard_online : hid.mouse_online;
  const what = name.toLowerCase();
  if (!up) return { led: 'yellow', label: 'Target offline', detail: `${name}: target has suspended USB or is not reading the ${what} (asleep or powered off?)` };
  return { led: 'green', label: 'OK', detail: `${name}: target is reading the ${what}` };
}

/** Both lights from the control state. */
export function hidIndicators(open: boolean, hid: HidInfo | null, helper: HelperInfo | null = null): { keyboard: Indicator; mouse: Indicator } {
  return { keyboard: one('Keyboard', open, hid, helper), mouse: one('Mouse', open, hid, helper) };
}

/** The worse of two lights (for a single summary). */
export function worst(a: Led, b: Led): Led {
  const rank: Record<Led, number> = { gray: 0, green: 1, yellow: 2, red: 3 };
  return rank[a] >= rank[b] ? a : b;
}

/** "0.4 s ago", "3 min ago", "never". */
export function ageText(ms: number | null): string {
  if (ms === null) return 'never';
  if (ms < 1000) return 'just now';
  if (ms < 60_000) return `${(ms / 1000).toFixed(0)} s ago`;
  if (ms < 3_600_000) return `${Math.floor(ms / 60_000)} min ago`;
  return `${Math.floor(ms / 3_600_000)} h ago`;
}

/** "timeout 2, no response 1" or "none". */
export function errorKinds(e: HidErrorCounts): string {
  const names: [keyof HidErrorCounts, string][] = [
    ['no_response', 'no response'],
    ['bad_crc', 'bad CRC'],
    ['timeout', 'timeout'],
    ['crc_error', 'CRC error'],
    ['unknown', 'unknown request'],
    ['rebooted', 'rebooted'],
    ['invalid', 'invalid'],
  ];
  const parts = names.filter(([k]) => e[k] > 0).map(([k, n]) => `${n} ${e[k]}`);
  return parts.length ? parts.join(', ') : 'none';
}

/** What the server received from this browser, for the Input section. */
export interface InputCounters {
  keys: number;
  keyPresses: number;
  moves: number;
  buttons: number;
  wheel: number;
  /** Age now of the last key event (the message's age plus the time since it arrived), null if none. */
  lastKeyMs: number | null;
}

export function inputCounters(m: InputStatsMsg | null | undefined, at: number | null | undefined, now: number): InputCounters | null {
  if (!m) return null;
  const since = at ? Math.max(0, now - at) : 0;
  return {
    keys: m.keys,
    keyPresses: m.key_presses,
    moves: m.moves,
    buttons: m.buttons,
    wheel: m.wheel,
    lastKeyMs: m.last_key_age_ms === null ? null : m.last_key_age_ms + since,
  };
}

/** "never", "3 s ago" for the last key line. */
export function lastKeyText(ms: number | null): string {
  return ms === null ? 'no key received yet' : `last key received ${ageText(ms)}`;
}

/**
 * On a touch device, pointer events reached the server but no key event did: the on-screen
 * keyboard or key bar is the way to send keys. Null when there is nothing to say.
 */
export function touchKeyHint(c: InputCounters | null, touchDevice: boolean): string | null {
  if (!c || !touchDevice) return null;
  if (c.keys > 0 || c.moves + c.buttons + c.wheel === 0) return null;
  return 'Pointer input arrives, but no key has arrived in this session. On a touch screen keys are sent with the key bar or the on-screen keyboard (the keyboard button in the toolbar).';
}
