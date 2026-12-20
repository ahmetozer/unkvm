// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Ahmet OZER

// The USB helper (docs/link.md): a second unkvm whose USB gadget is the target's keyboard and
// mouse. The primary reports it with the `helper` control message and `GET /api/link` (which adds
// the helper's health). Pure helpers for Settings > Helper.

export interface HelperInfo {
  connected: boolean;
  /** Seconds since it connected, or since it was lost; null if never seen. */
  since_s: number | null;
  rtt_ms_p50: number | null;
  rtt_ms_p99: number | null;
  reconnects: number;
  usb_state: string | null;
  functions: { offered: string[]; used: string[] };
  version: string | null;
  address: string | null;
  error: string | null;
  events_sent: number;
  events_merged: number;
  events_dropped: number;
}

export interface HelperHealth {
  temp_c: number | null;
  throttled: string | null;
  wifi_rssi_dbm: number | null;
  wifi_power_save: boolean | null;
  uptime_s: number | null;
  load1: number | null;
  mem_free_mb: number | null;
  clock_synced: boolean | null;
  watchdog_releases: number;
}

export interface Row {
  label: string;
  value: string;
  /** Shown as a warning. */
  warn?: boolean;
}

/** "45 s", "12 min", "3 h". */
export function duration(s: number): string {
  if (s < 90) return `${Math.round(s)} s`;
  if (s < 5400) return `${Math.round(s / 60)} min`;
  return `${Math.round(s / 3600)} h`;
}

const USB: Record<string, string> = {
  configured: 'configured (the target reads it)',
  suspended: 'suspended (the target sleeps or ignores USB)',
  'not attached': 'not attached (no USB host on the cable)',
};

/** The rows of Settings > Helper. `elapsed` = seconds since the message arrived. */
export function helperRows(h: HelperInfo, health: HelperHealth | null, elapsed = 0): Row[] {
  const rows: Row[] = [];
  const since = h.since_s === null ? null : duration(h.since_s + elapsed);
  rows.push({
    label: 'State',
    value: h.connected ? `connected${since ? ` for ${since}` : ''}` : `not connected${since ? ` (lost ${since} ago)` : ''}`,
    warn: !h.connected,
  });
  if (h.error) rows.push({ label: 'Problem', value: h.error, warn: true });
  if (h.version) rows.push({ label: 'Version', value: `unkvm ${h.version}` });
  if (h.address) rows.push({ label: 'Address', value: h.address });
  if (h.connected) {
    rows.push({
      label: 'Round trip',
      value: h.rtt_ms_p50 === null ? 'measuring' : `${h.rtt_ms_p50.toFixed(1)} ms median, ${(h.rtt_ms_p99 ?? h.rtt_ms_p50).toFixed(1)} ms p99 (60 s)`,
      warn: (h.rtt_ms_p99 ?? 0) > 100,
    });
    rows.push({ label: 'USB host', value: h.usb_state ? (USB[h.usb_state] ?? h.usb_state) : 'unknown', warn: !!h.usb_state && h.usb_state !== 'configured' });
  }
  rows.push({ label: 'Reconnects', value: String(h.reconnects) });
  rows.push({
    label: 'Functions',
    value: `uses ${h.functions.used.join(', ') || 'nothing'}; ${h.connected ? `offered ${h.functions.offered.join(', ') || 'nothing'}` : 'offered: not known'}`,
  });
  rows.push({ label: 'Input sent', value: `${h.events_sent} messages, ${h.events_merged} moves merged, ${h.events_dropped} dropped while not connected` });
  if (health && h.connected) {
    if (health.temp_c !== null) rows.push({ label: 'Temperature', value: `${health.temp_c.toFixed(1)} °C`, warn: health.temp_c >= 80 });
    if (health.throttled !== null) rows.push({ label: 'Throttling', value: health.throttled === '0x0' ? 'none' : health.throttled, warn: health.throttled !== '0x0' });
    if (health.wifi_rssi_dbm !== null) rows.push({ label: 'Wi-Fi signal', value: `${health.wifi_rssi_dbm} dBm`, warn: health.wifi_rssi_dbm < -75 });
    rows.push({
      label: 'Wi-Fi power save',
      value: health.wifi_power_save === null ? 'unknown' : health.wifi_power_save ? 'on: can delay input (round trip spikes)' : 'off',
      warn: health.wifi_power_save === true,
    });
    if (health.clock_synced !== null) rows.push({ label: 'Clock', value: health.clock_synced ? 'synchronised' : 'not synchronised (no NTP yet)' });
    if (health.uptime_s !== null) rows.push({ label: 'Uptime', value: duration(health.uptime_s) });
    if (health.load1 !== null || health.mem_free_mb !== null)
      rows.push({ label: 'Load', value: `${health.load1 ?? '?'} (1 min), ${health.mem_free_mb ?? '?'} MB free` });
    rows.push({ label: 'Watchdog releases', value: String(health.watchdog_releases) });
  }
  return rows;
}
