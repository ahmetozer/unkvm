// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Ahmet OZER

import { describe, expect, it } from 'vitest';
import { saveNote, fmtKbps, matchPreset, reasonText, totalDelayMs, viewFromStats } from './bandwidth';

const presets = [
  { name: 'LAN', bitrate_kbps: 8000, fps_limit: 60 },
  { name: 'Mobile', bitrate_kbps: 1000, fps_limit: 15 },
];

describe('bandwidth', () => {
  it('reads the stats endpoint', () => {
    const v = viewFromStats({
      settings: { bitrate_kbps: 8000 },
      video: { bitrate_kbps: 812.4 },
      webrtc: {
        bandwidth: {
          cap_kbps: 8000,
          estimate_kbps: 1000,
          effective_kbps: 850,
          effective_fps_limit: 0,
          reason: 'estimate',
          viewers: 2,
        },
      },
    });
    expect(v).toMatchObject({ capKbps: 8000, estimateKbps: 1000, effectiveKbps: 850, measuredKbps: 812.4 });
    expect(v.sharedLimit).toBe(true);
    expect(reasonText(v)).toBe('Limited by the network');
  });

  it('copes with no pipeline and no viewer', () => {
    const v = viewFromStats({ settings: { bitrate_kbps: 4000 }, video: null, webrtc: null });
    expect(v.capKbps).toBe(4000);
    expect(v.estimateKbps).toBeNull();
    expect(v.sharedLimit).toBe(false);
    expect(reasonText(v)).toBe('');
  });

  it('one viewer is never a shared limit', () => {
    const v = viewFromStats({ webrtc: { bandwidth: { reason: 'floor', viewers: 1, effective_fps_limit: 8 } } });
    expect(v.sharedLimit).toBe(false);
    expect(reasonText(v)).toContain('8 fps');
  });

  it('reads the Pi side delays and adds them to the browser estimate', () => {
    const v = viewFromStats({
      video: { capture_to_encoded_ms_median: 48.5 },
      webrtc: { bandwidth: {}, sessions: [{ send_wait_ms: 12 }, { send_wait_ms: 230 }, {}] },
    });
    expect(v.captureToEncodedMs).toBe(48.5);
    expect(v.sendWaitMs).toBe(230);
    expect(totalDelayMs(100, v)).toBeCloseTo(378.5);
    expect(totalDelayMs(null, v)).toBeNull();
    const none = viewFromStats({ video: null, webrtc: null });
    expect(none.captureToEncodedMs).toBeNull();
    expect(none.sendWaitMs).toBeNull();
    expect(totalDelayMs(80, none)).toBe(80);
  });

  it('matches presets and formats rates', () => {
    expect(matchPreset({ bitrate_kbps: 1000, fps_limit: 15 }, presets)).toBe('Mobile');
    expect(matchPreset({ bitrate_kbps: 1000, fps_limit: 30 }, presets)).toBeNull();
    expect(fmtKbps(null)).toBe('-');
    expect(fmtKbps(850.2)).toBe('850 kbit/s');
    expect(fmtKbps(8000)).toBe('8.0 Mbit/s');
  });

  it('notes a change that was applied but not saved', () => {
    expect(saveNote({ saved: true })).toBe('');
    expect(saveNote({})).toBe('');
    expect(saveNote(null)).toBe('');
    expect(saveNote({ saved: false, read_only: true })).toBe('Not saved: read-only system.');
    expect(saveNote({ saved: false, save_error: 'permission denied' })).toBe(
      'Applied, but could not be saved (permission denied): it will be lost at restart.',
    );
    expect(saveNote({ saved: false })).toContain('could not be saved');
  });
});
