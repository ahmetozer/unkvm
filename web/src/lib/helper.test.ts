// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Ahmet OZER

import { describe, expect, it } from 'vitest';
import { duration, helperRows, type HelperHealth, type HelperInfo } from './helper';
import { hidIndicators } from './hidstatus';
import type { HidInfo } from './control';

const info: HelperInfo = {
  connected: true,
  since_s: 30,
  rtt_ms_p50: 3.2,
  rtt_ms_p99: 12.5,
  reconnects: 1,
  usb_state: 'configured',
  functions: { offered: ['keyboard', 'pointer'], used: ['keyboard', 'pointer'] },
  version: '0.1.0',
  address: '192.0.2.5:40000',
  error: null,
  events_sent: 10,
  events_merged: 2,
  events_dropped: 0,
};
const health: HelperHealth = {
  temp_c: 51.5, throttled: '0x0', wifi_rssi_dbm: -55, wifi_power_save: true, uptime_s: 4000,
  load1: 0.2, mem_free_mb: 300, clock_synced: true, watchdog_releases: 1,
};
const hid: HidInfo = {
  online: true, busy: false, keyboard_online: true, mouse_online: true,
  leds: { caps: false, num: false, scroll: false }, mouse_absolute: true,
};

describe('helper panel rows', () => {
  it('connected: round trip, USB, functions and health', () => {
    const r = helperRows(info, health, 15);
    const v = Object.fromEntries(r.map((x) => [x.label, x.value]));
    expect(v.State).toBe('connected for 45 s');
    expect(v['Round trip']).toBe('3.2 ms median, 12.5 ms p99 (60 s)');
    expect(v['USB host']).toMatch(/^configured/);
    expect(v.Functions).toBe('uses keyboard, pointer; offered keyboard, pointer');
    expect(r.find((x) => x.label === 'Wi-Fi power save')?.warn).toBe(true);
    expect(v['Watchdog releases']).toBe('1');
  });
  it('not connected: says so, no health', () => {
    const r = helperRows({ ...info, connected: false, since_s: 200, error: 'USB helper not connected' }, health);
    expect(r[0]).toEqual({ label: 'State', value: 'not connected (lost 3 min ago)', warn: true });
    expect(r.some((x) => x.label === 'Temperature')).toBe(false);
  });
  it('durations', () => {
    expect(duration(5)).toBe('5 s');
    expect(duration(600)).toBe('10 min');
    expect(duration(7200)).toBe('2 h');
  });
});

describe('lights with a helper', () => {
  it('red with the reason when the helper is not connected', () => {
    const r = hidIndicators(true, { ...hid, online: false }, { ...info, connected: false });
    expect(r.keyboard).toEqual({ led: 'red', label: 'No helper', detail: 'Keyboard: USB helper not connected' });
    expect(r.mouse.detail).toBe('Mouse: USB helper not connected');
  });
  it('yellow "target not reading" while USB is suspended', () => {
    const r = hidIndicators(true, hid, { ...info, usb_state: 'suspended' });
    expect(r.keyboard.label).toBe('Target not reading');
    expect(r.keyboard.led).toBe('yellow');
  });
  it('only the functions taken from the helper', () => {
    const r = hidIndicators(true, hid, { ...info, connected: false, functions: { offered: [], used: ['keyboard'] } });
    expect(r.keyboard.led).toBe('red');
    expect(r.mouse.led).toBe('green');
  });
  it('without a helper nothing changes', () => {
    expect(hidIndicators(true, hid, null).keyboard.led).toBe('green');
  });
});
