// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Ahmet OZER

import { describe, expect, it } from 'vitest';
import { ageText, errorKinds, hidIndicators, worst } from './hidstatus';
import type { HidInfo } from './control';

const base: HidInfo = {
  online: true,
  busy: false,
  keyboard_online: true,
  mouse_online: true,
  leds: { caps: false, num: false, scroll: false },
  mouse_absolute: true,
  keyboard_output: null,
  mouse_output: null,
  connected: null,
};

describe('hidIndicators (kvmd light meanings)', () => {
  it('gray while nothing is known', () => {
    expect(hidIndicators(false, base).keyboard.led).toBe('gray');
    expect(hidIndicators(true, null).mouse.led).toBe('gray');
  });
  it('red when the HID is offline, whatever the device flags say', () => {
    const r = hidIndicators(true, { ...base, online: false });
    expect([r.keyboard.led, r.mouse.led]).toEqual(['red', 'red']);
    expect(r.keyboard.label).toBe('Offline');
  });
  it('yellow when busy (reset required, resetting)', () => {
    const r = hidIndicators(true, { ...base, busy: true });
    expect([r.keyboard.led, r.mouse.led]).toEqual(['yellow', 'yellow']);
    expect(r.mouse.label).toBe('Busy');
  });
  it('yellow only for the device that is offline on the target (pong bits 0x08 / 0x10)', () => {
    const k = hidIndicators(true, { ...base, keyboard_online: false });
    expect([k.keyboard.led, k.mouse.led]).toEqual(['yellow', 'green']);
    const m = hidIndicators(true, { ...base, mouse_online: false });
    expect([m.keyboard.led, m.mouse.led]).toEqual(['green', 'yellow']);
    expect(m.mouse.detail).toMatch(/suspended USB or is not reading the mouse \(asleep or powered off\?\)/);
  });
  it('green when online and not busy, with a text label', () => {
    const r = hidIndicators(true, base);
    expect(r.keyboard).toMatchObject({ led: 'green', label: 'OK' });
    expect(r.mouse.detail).toBe('Mouse: target is reading the mouse');
  });
});

describe('helpers', () => {
  it('worst', () => {
    expect(worst('green', 'yellow')).toBe('yellow');
    expect(worst('red', 'green')).toBe('red');
    expect(worst('gray', 'green')).toBe('green');
  });
  it('ageText', () => {
    expect(ageText(null)).toBe('never');
    expect(ageText(120)).toBe('just now');
    expect(ageText(4200)).toBe('4 s ago');
    expect(ageText(185_000)).toBe('3 min ago');
  });
  it('errorKinds', () => {
    const z = { no_response: 0, bad_crc: 0, timeout: 0, crc_error: 0, unknown: 0, rebooted: 0, invalid: 0 };
    expect(errorKinds(z)).toBe('none');
    expect(errorKinds({ ...z, timeout: 2, no_response: 1 })).toBe('no response 1, timeout 2');
  });
});

import { inputCounters, lastKeyText, touchKeyHint } from './hidstatus';

describe('input counters and the touch hint', () => {
  const msg = { keys: 4, key_presses: 2, moves: 838, buttons: 90, wheel: 1, last_key_age_ms: 3000, last_input_age_ms: 100 };
  it('the age of the last key grows with the time since the message', () => {
    expect(inputCounters(msg, 10_000, 14_000)).toMatchObject({ keys: 4, keyPresses: 2, moves: 838, lastKeyMs: 7000 });
    expect(inputCounters(null, null, 0)).toBeNull();
    expect(lastKeyText(7000)).toBe('last key received 7 s ago');
    expect(lastKeyText(null)).toBe('no key received yet');
    expect(inputCounters({ ...msg, last_key_age_ms: null }, 1, 99)!.lastKeyMs).toBeNull();
  });
  it('touch hint only for a touch device with pointer input and no key at all', () => {
    const none = inputCounters({ ...msg, keys: 0, key_presses: 0, last_key_age_ms: null }, 0, 0);
    expect(touchKeyHint(none, true)).toContain('key bar or the on-screen keyboard');
    expect(touchKeyHint(none, false)).toBeNull();
    expect(touchKeyHint(inputCounters(msg, 0, 0), true)).toBeNull();
    const idle = inputCounters({ ...msg, keys: 0, key_presses: 0, moves: 0, buttons: 0, wheel: 0, last_key_age_ms: null }, 0, 0);
    expect(touchKeyHint(idle, true)).toBeNull();
    expect(touchKeyHint(null, true)).toBeNull();
  });
});
