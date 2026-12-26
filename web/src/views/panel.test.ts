// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Ahmet OZER

// The panel's two new sections, rendered on the server side (no browser needed): labels, the
// choices, what is shown as current, and the states that matter on a phone (busy, error).
import { describe, expect, it } from 'vitest';
import { render } from 'svelte/server';
import CaptureSection from './CaptureSection.svelte';
import ViewerLimits from './ViewerLimits.svelte';
import { emptyMjpegStats } from '../lib/mjpeg';
import type { CaptureInfo } from '../lib/capturemode';
import CameraSection from './CameraSection.svelte';
import CameraButton from './CameraButton.svelte';
import { DEFAULT_PREFS, cameraView, emptyCameraStats, type CameraState as CS } from '../lib/camera';

const info: CaptureInfo = {
  modes: [
    { width: 1920, height: 1080, fps: [30] },
    { width: 1280, height: 720, fps: [30, 15] },
  ],
  current: { width: 1280, height: 720, fps: 30 },
  wanted: { width: 1280, height: 720, fps: 30 },
  active: true,
  error: null,
};

// eslint-disable-next-line @typescript-eslint/no-explicit-any
const html = (c: unknown, props: any) => render(c as never, { props }).body;

describe('CaptureSection', () => {
  it('shows the JPEG quality only where the device has it', () => {
    expect(html(CaptureSection, { initial: info })).not.toContain('jpeg-quality');
    expect(html(CaptureSection, { initial: info, initialQuality: { value: 0, error: null } })).toContain('device default');
    const h = html(CaptureSection, { initial: info, initialQuality: { value: 40, error: null } });
    expect(h).toContain('type="range"');
    expect(h).toContain('Default</button>');
  });

  it('shows the running mode and every offered size and rate, as plain selects', () => {
    const h = html(CaptureSection, { initial: info });
    // The selects say what is captured: no line repeats it.
    expect(h).not.toContain('Capturing');
    expect(h).toContain('Resolution');
    expect(h).toContain('Frame rate');
    expect(h).toContain('1920×1080');
    expect(h).toContain('15 fps');
    expect(h).not.toContain('disabled');
    // Native selects: no hover-only control.
    expect(h).not.toContain('title=');
    expect((h.match(/<select/g) ?? []).length).toBe(2);
  });
  it('shows an error from the last change', () => {
    expect(html(CaptureSection, { initial: { ...info, error: 'device busy' } })).toContain('Last change failed: device busy');
  });
  it('says what is set while nothing is captured', () => {
    expect(html(CaptureSection, { initial: { ...info, current: null } })).toContain('Set to 1280×720 · 30 fps (used when video starts)');
  });
  it('shows nothing when the device offers no modes', () => {
    expect(html(CaptureSection, { initial: { ...info, modes: [] } })).not.toContain('<select');
  });
});

describe('ViewerLimits', () => {
  it('offers both limits with their current values and the figures', () => {
    const h = html(ViewerLimits, {
      limits: { maxKbps: 1000, maxFps: 10 },
      stats: { ...emptyMjpegStats, kbps: 950.4, fps: 6, droppedCap: 42 },
      onChange: () => {},
    });
    expect(h).toContain('Bandwidth limit');
    expect(h).toContain('Frame rate limit');
    expect(h).toMatch(/<option value="1000" selected[^>]*>1 Mbit\/s/);
    expect(h).toMatch(/<option value="10" selected[^>]*>10 fps/);
    expect(h).toContain('950 kbit/s');
    expect(h).toContain('6 fps');
    expect(h).toContain('>42<');
  });
  it('says none when unlimited and keeps an unusual saved value selectable', () => {
    const h = html(ViewerLimits, { limits: { maxKbps: 0, maxFps: 0 }, stats: { ...emptyMjpegStats }, onChange: () => {} });
    expect(h).toMatch(/<option value="0" selected[^>]*>none/);
    const odd = html(ViewerLimits, { limits: { maxKbps: 750, maxFps: 0 }, stats: { ...emptyMjpegStats }, onChange: () => {} });
    expect(odd).toContain('750 kbit/s');
  });
});

// ---- the Settings panel -------------------------------------------------------------------
import SettingsPanel from './SettingsPanel.svelte';
import ProcessingSection from './ProcessingSection.svelte';
import InputSection from './InputSection.svelte';
import Screen from './Screen.svelte';
import AboutSection from './AboutSection.svelte';
import { emptyStats } from '../lib/stats';
import { applyChange } from '../lib/settingspanel';
import { processingFromStats } from '../lib/processing';
import type { Settings } from '../lib/bandwidth';
import { noLimits } from '../lib/mjpegcap';
import { writable } from 'svelte/store';

const statsDoc = {
  server: { version: '0.1.0', commit: 'abc1234', config_read_only: true },
  capture: { current: { width: 1280, height: 720, fps: 30 }, wanted: { width: 1280, height: 720, fps: 30 }, modes: [{ width: 1280, height: 720, fps: [30] }], active: true, error: null },
  settings: { bitrate_kbps: 4000, fps_limit: 0, gop: 60, auto: true },
  video: {
    running: true, fps_in: 30, encode_ms_avg: 5.84, encoder: 'hardware (/dev/video11)', encoder_error: null,
    encoder_failures: 0, encoder_retry_in_ms: null, encoder_note: null, level_idc: 31,
    jpeg_decoder: 'hardware (/dev/video10)', jpeg_decoder_note: null, jpeg_decode_ms: 21.4,
  },
  webrtc: { bandwidth: { cap_kbps: 4000 }, sessions: [] },
};
const settings: Settings = {
  bitrate_kbps: 4000, fps_limit: 0, gop: 60, auto: true, jpeg_decoder: 'auto',
  presets: [{ name: 'LAN', bitrate_kbps: 8000, fps_limit: 60 }, { name: 'Mobile', bitrate_kbps: 1000, fps_limit: 15 }],
};
const control = { open: true, rttMs: 4, video: null, hid: null, hidStats: null, clients: 1 };
const panelProps = (over: Record<string, unknown> = {}) => ({
  onClose: () => {},
  mode: { pref: 'h264', active: 'h264', available: true, notice: null },
  setMode: () => {},
  mjpegStats: { ...emptyMjpegStats },
  limits: { ...noLimits },
  setLimits: () => {},
  control,
  stats: { ...emptyStats },
  signOut: () => {},
  initialStats: statsDoc,
  initialSettings: settings,
  ...over,
});

describe('SettingsPanel', () => {
  it('over remote access offers Lowest latency again and says how it travels', () => {
    const h = html(
      SettingsPanel,
      panelProps({
        remote: true,
        mode: { pref: 'mjpeg', active: 'mjpeg', available: true, notice: null },
        mjpegStats: { ...emptyMjpegStats, transport: 'datachannel', droppedBackpressure: 12 },
      }),
    );
    expect(h).toContain('aria-checked="true"');
    expect(h).toContain('data-testid="mjpeg-remote"');
    expect(h).toContain("connection's data channel");
    expect(h).toMatch(/data-testid="mjpeg-transport"[^>]*>data channel</);
    expect(h).toMatch(/data-testid="dropped-bp"[^>]*>12</);
    expect(h).toContain('Lowest latency (remote data channel)');
  });
  it('is a modal dialog with a fixed header, a close button and one scrolling body', () => {
    const h = html(SettingsPanel, panelProps());
    expect(h).toContain('role="dialog"');
    expect(h).toContain('aria-modal="true"');
    expect(h).toContain('aria-labelledby="settings-title"');
    expect(h).toContain('aria-label="Close settings"');
    expect(h).toContain('data-testid="settings-scroll"');
    expect(h).toContain('data-testid="settings-backdrop"');
    // header comes before the scroll body, the body holds every section
    expect(h.indexOf('<header')).toBeLessThan(h.indexOf('data-testid="settings-scroll"'));
    for (const id of ['sec-video', 'sec-processing', 'sec-input', 'sec-about']) expect(h.indexOf(id)).toBeGreaterThan(h.indexOf('data-testid="settings-scroll"'));
  });
  it('renders the four sections from the stats', () => {
    const h = html(SettingsPanel, panelProps());
    expect(h).toContain('Video processing');
    expect(h).toContain('hardware (/dev/video10)');
    expect(h).toContain('hardware (/dev/video11)');
    expect(h).toContain('21.4 ms per frame');
    expect(h).toContain('5.8 ms per frame');
    expect(h).toContain('1280×720 · 30 fps');
    expect(h).toContain('3.1');
    expect(h).toContain('0.1.0 (abc1234)');
    expect(h).toContain('read-only: settings last until restart');
    // the old controls live here now
    expect(h).toContain('Lowest latency');
    expect(h).not.toContain('(LAN)');
    expect(h).toContain('aria-checked="true">WebRTC<small');
    expect(h).toContain('Reset HID');
    expect(h).toContain('Statistics overlay');
    expect(h).toContain('Log out');
  });
  it('names the WebRTC mode after the codec in use: the browser\'s, else the device\'s', () => {
    const vp8 = html(SettingsPanel, panelProps({ initialStats: { ...statsDoc, video: { ...statsDoc.video, codec: 'vp8' } } }));
    expect(vp8).toContain('aria-checked="true">WebRTC (VP8)<small');
    expect(vp8).not.toContain('WebRTC (H.264)');
    const browser = html(SettingsPanel, panelProps({ initialStats: { ...statsDoc, video: { ...statsDoc.video, codec: 'vp8' } }, stats: { ...emptyStats, codec: 'H264' } }));
    expect(browser).toContain('>WebRTC (H.264)<small');
    // In Lowest latency mode the page receives no WebRTC video: the device's codec is named.
    const lan = html(SettingsPanel, panelProps({ mode: { pref: 'mjpeg', active: 'mjpeg', available: true, notice: null }, initialStats: { ...statsDoc, video: { ...statsDoc.video, codec: 'h264' } }, stats: { ...emptyStats, codec: 'VP8' } }));
    expect(lan).toContain('>WebRTC (H.264)<small');
  });
  it('shows the encoder choice from the settings and what cannot be chosen', () => {
    const h = html(SettingsPanel, panelProps({ initialSettings: { ...settings, encoder: 'software', encoder_unavailable: { hardware: 'no hardware H.264 encoder' } } }));
    expect(h).toMatch(/aria-checked="true"[^>]*>Software \(VP8\)</);
    expect(h).toMatch(/<button[^>]*disabled[^>]*data-testid="enc-hardware"/);
  });
  it('shows the mode, the limits for Lowest latency, and the decoder selector with its explanation', () => {
    const h = html(SettingsPanel, panelProps({ mode: { pref: 'mjpeg', active: 'mjpeg', available: true, notice: null } }));
    expect(h).toContain('Bandwidth limit');
    expect(h).toContain('Hardware uses little CPU but slightly softens fine detail');
    expect((h.match(/role="radio"/g) ?? []).length).toBeGreaterThanOrEqual(5);
  });
  it('input status, touch mode and no hover-only controls', () => {
    const h = html(SettingsPanel, panelProps());
    expect(h).toContain('Keyboard');
    expect(h).toContain('Mouse');
    // information is in text, never only in a title tooltip
    expect(h).not.toMatch(/<button[^>]*\btitle=/);
  });
  it('shows nothing of the panel when it is not mounted (closed)', () => {
    // Main renders the panel only while open: nothing of it is in the page otherwise.
    expect(html(AboutSection, { server: { version: null, commit: null, configReadOnly: null }, link: { protocol: null, network: null, rttMs: null }, stats: { ...emptyStats }, control, signOut: () => {} })).not.toContain('role="dialog"');
  });
});

describe('ProcessingSection', () => {
  const info = (s: object, c: 'auto' | 'software' | 'hardware' | null = 'auto') => processingFromStats({ ...statsDoc, ...s }, c);
  const render1 = (p: ReturnType<typeof info>, extra: Record<string, unknown> = {}) => html(ProcessingSection, { info: p, choice: p.decoder.choice, onPick: () => {}, ...extra });
  it('shows the fallback reason when the hardware decoder failed', () => {
    const h = render1(info({ video: { ...statsDoc.video, jpeg_decoder: 'software (the hardware decoder failed)', jpeg_decoder_note: 'hardware decoder failed: no picture after 1.5 s', jpeg_decoder_failed: true } }, 'hardware'));
    expect(h).toContain('software (the hardware decoder failed)');
    expect(h).toContain('Fell back');
    expect(h).toContain('hardware decoder failed: no picture after 1.5 s');
  });
  it('says why hardware is not used when software was chosen or not usable', () => {
    const h = render1(info({ video: { ...statsDoc.video, jpeg_decoder: 'software, 3 threads', jpeg_decoder_note: 'GPU memory is 76 MB, the hardware decoder needs gpu_mem=128' } }));
    expect(h).toContain('Why not hardware');
    expect(h).toContain('GPU memory is 76 MB');
    expect(h).not.toContain('Fell back');
  });
  it('shows the encoder error and the retry state', () => {
    const h = render1(info({ video: { ...statsDoc.video, running: false, encoder: 'software (libvpx VP8 v1.17.0)', encoder_error: 'open failed', encoder_retry_in_ms: 5000, encoder_failures: 2 } }));
    expect(h).toContain('open failed');
    expect(h).toContain('retrying in 5 s');
    expect(h).toContain('2 since start');
  });
  it('marks the chosen decoder and disables the choice while switching', () => {
    const h = render1(info({}), { choice: 'software', busy: true });
    expect(h).toMatch(/aria-checked="true"[^>]*>Software/);
    expect(h).toContain('disabled');
    expect(h).toContain('Switching the decoder');
  });
  it('leaves the decoder lines out for a source that never decodes JPEG', () => {
    const h = render1(processingFromStats({ video: { running: true, fps_in: 30, width: 640, height: 480, encoder: 'software (libvpx VP8 v1.17.0)' }, capture: null }));
    expect(h).not.toContain('JPEG decoder');
    expect(h).toContain('software (libvpx VP8 v1.17.0)');
    expect(h).toContain('640×480');
  });
});

describe('ProcessingSection: video encoder', () => {
  const doc = (v: object) => ({ ...statsDoc, video: { ...statsDoc.video, encoder_active: true, h264_viewers: 1, ...v } });
  const page = (v: object, extra: Record<string, unknown> = {}) => html(ProcessingSection, { info: processingFromStats(doc(v), 'auto'), choice: 'auto', onPick: () => {}, ...extra });
  it('names the rows after the codec: H.264 with its level', () => {
    const h = page({ codec: 'h264' });
    expect(h).toMatch(/data-testid="proc-encoder-title"[^>]*>H.264 encoder</);
    expect(h).toContain('H.264 level');
  });
  it('VP8: "VP8 encoder" and no level row', () => {
    const h = page({ codec: 'vp8', encoder: 'software (libvpx VP8 v1.17.0)', level_idc: 31 });
    expect(h).toMatch(/data-testid="proc-encoder-title"[^>]*>VP8 encoder</);
    expect(h).not.toContain('H.264 level');
    expect(h).not.toContain('H.264 encoder');
    expect(h).not.toContain('data-testid="proc-level"');
  });
  it('unknown codec: a neutral title', () => {
    expect(page({})).toMatch(/data-testid="proc-encoder-title"[^>]*>Video encoder</);
  });
  it('offers Auto / Hardware (H.264) / Software (VP8), marks the choice, explains it', () => {
    const h = page({ codec: 'vp8' }, { encoderChoice: 'software' });
    expect(h).toContain('aria-label="Video encoder"');
    expect(h).toContain('Video encoder choice');
    expect(h).toMatch(/aria-checked="false"[^>]*>Auto</);
    expect(h).toMatch(/aria-checked="false"[^>]*>Hardware \(H.264\)</);
    expect(h).toMatch(/aria-checked="true"[^>]*>Software \(VP8\)</);
    expect(h).not.toContain('Switching the encoder');
  });
  it('disables a choice the device cannot make and says why, and all while switching', () => {
    const h = page({}, { encoderChoice: 'auto', encoderUnavailable: { hardware: 'no hardware H.264 encoder (/dev/video11: No such file)' } });
    expect(h).toMatch(/<button[^>]*disabled[^>]*data-testid="enc-hardware"/);
    expect(h).not.toMatch(/<button[^>]*disabled[^>]*data-testid="enc-software"/);
    expect(h).toMatch(/data-testid="enc-off-hardware"[^>]*>Hardware \(H.264\): no hardware H.264 encoder/);
    const busy = page({}, { encoderChoice: 'auto', encoderBusy: true });
    expect((busy.match(/disabled[^>]*data-testid="enc-/g) ?? []).length).toBe(3);
    expect(busy).toContain('Switching the encoder');
  });
  it('the choice is there even for a source without JPEG decoding', () => {
    const h = html(ProcessingSection, { info: processingFromStats({ video: { running: true, encoder: 'software (libvpx VP8 v1.17.0)' }, capture: null }), choice: null, onPick: () => {}, encoderChoice: 'auto' });
    expect(h).not.toContain('JPEG decoder');
    expect(h).toContain('aria-label="Video encoder"');
  });
});

describe('ProcessingSection: what is active now', () => {
  const lanDoc = {
    ...statsDoc,
    video: { ...statsDoc.video, encoder_active: false, decoder_active: false, encode_ms_avg: 0, encode_ms_last: 17.1, last_encode_age_ms: 180_000, last_decode_age_ms: 181_000, h264_viewers: 0, mjpeg_viewers: 1, level_idc: 40, width: 1920, height: 1080 },
  };
  const page = (doc: object) => html(ProcessingSection, { info: processingFromStats(doc, 'auto'), choice: 'auto', onPick: () => {} });
  it('live: figures as before, no idle text', () => {
    const h = page({ ...statsDoc, video: { ...statsDoc.video, encoder_active: true, decoder_active: true, h264_viewers: 1, mjpeg_viewers: 0 } });
    expect(h).toContain('5.8 ms per frame');
    expect(h).toContain('21.4 ms per frame');
    expect(h).not.toContain('Idle');
    expect(h).not.toContain('old figures');
  });
  it('Lowest latency: idle, and the last figures are shown as old, not as live ones', () => {
    const h = page(lanDoc);
    expect(h).toContain('Idle — not used in Lowest latency mode');
    expect(h).toContain('Not decoding — JPEG frames are passed through');
    expect(h).toContain('3 min ago');
    expect(h).toContain('(old figures)');
    expect(h).toContain('17.1 ms per frame');
    expect(h).toContain('level 4.0');
    // no live rows: no "Encode time", "Decode time" or "H.264 level" labels
    expect(h).not.toContain('Encode time');
    expect(h).not.toContain('Decode time');
    expect(h).not.toContain('H.264 level');
    expect(h).not.toContain('data-testid="proc-encode-ms"');
  });
  it('no viewer at all', () => {
    const h = page({ ...lanDoc, video: { ...lanDoc.video, running: false, mjpeg_viewers: 0 } });
    expect(h).toContain('Idle — no viewer');
    expect(h).toContain('Not decoding — no viewer');
  });
  it('never used in this process: idle and no "last used" line', () => {
    const h = page({ ...statsDoc, video: { running: false, encoder_active: false, decoder_active: false, h264_viewers: 0, mjpeg_viewers: 0, jpeg_decoder: null, encoder: null } });
    expect(h).toContain('Idle — no viewer');
    expect(h).not.toContain('Last used');
  });
});

describe('InputSection', () => {
  const hid = { online: true, busy: false, keyboard_online: true, mouse_online: true, leds: { caps: false, num: true, scroll: false }, mouse_absolute: true };
  const stats = { can_reset: true, events_sent: 5, pings_sent: 1, ok_replies: 6, error_replies: 0, errors: { no_response: 0, bad_crc: 0, timeout: 0, crc_error: 0, unknown: 0, rebooted: 0, invalid: 0 }, last_ok_age_ms: 5, last_error: null, last_error_age_ms: null, resets: 0 };
  const input = { keys: 0, key_presses: 0, moves: 838, buttons: 90, wheel: 0, last_key_age_ms: null, last_input_age_ms: 50 };
  const page = (c: object) => html(InputSection, { control: { ...control, hid, hidStats: stats, inputStats: input, inputStatsAt: Date.now(), ...c } });
  it('says in words what the lights mean, for online and for offline', () => {
    const on = page({});
    expect(on).toContain('Keyboard: target is reading the keyboard');
    expect(on).toContain('Mouse: target is reading the mouse');
    expect(on).toContain('It does not show that the target accepts the keys');
    const off = page({ hid: { ...hid, keyboard_online: false, mouse_online: false } });
    expect(off).toContain('target has suspended USB or is not reading the keyboard (asleep or powered off?)');
    expect(off).toContain('target has suspended USB or is not reading the mouse (asleep or powered off?)');
  });
  it('shows what the server received from this browser, with the key line', () => {
    const h = page({});
    expect(h).toContain('Received from this browser');
    expect(h).toContain('>838<');
    expect(h).toContain('90 events');
    expect(h).toContain('0 presses (0 key events), no key received yet');
    expect(h).toContain('6 ok (1 status polls), 0 errors');
    // Counters are behind the closed Details line.
    expect(h).toMatch(/aria-expanded="false"[^>]*data-testid="input-details"/);
    const k = page({ inputStats: { ...input, keys: 4, key_presses: 2, last_key_age_ms: 3000 }, inputStatsAt: Date.now() });
    expect(k).toContain('2 presses (4 key events), last key received 3 s ago');
    expect(page({ inputStats: null })).toContain('Nothing received yet');
  });
  it('has Wake target and Reset HID side by side, with one help tip for both', () => {
    const h = page({});
    const at = h.indexOf('class="actionrow');
    const row = h.slice(at, h.indexOf('data-testid="help-text"', at));
    expect(row).toContain('data-testid="wake-button"');
    expect(row).toContain('data-testid="reset-button"');
    expect(row.indexOf('wake-button')).toBeLessThan(row.indexOf('reset-button'));
    expect(row).toContain('aria-label="Help: Wake target and Reset HID"');
    expect(h).toContain('nudges the mouse by one unit and back');
    expect(h).toContain('Reset HID…');
    // No reset text outside the help tip, and no reset_pin text where it does not apply.
    expect(h).not.toContain('hid.reset_pin');
    expect(h).not.toContain('class="why">No reset line');
  });
  it('says in the help who resets, and the reset_pin hint only where a reset line is missing', () => {
    const helper = page({ hidStats: { ...stats, reset_levels: ['reset', 'replug'], reset_by: 'helper' } });
    expect(helper).toContain('It is done by the USB helper.');
    expect(helper).toContain('Re-plug USB, offered in the confirmation');
    expect(helper).not.toContain('hid.reset_pin');
    const camera = page({ hidStats: { ...stats, reset_levels: ['reset'], reset_by: 'helper', reset_note: 'Re-plug USB is off: this USB gadget also serves the camera' } });
    expect(camera).not.toContain('Re-plug USB, offered');
    expect(camera).toMatch(/data-testid="reset-note"[^>]*>Re-plug USB is off/);
    const mcu = page({ hidStats: { ...stats, can_reset: false, reset_levels: [], reset_note: 'No reset line is configured: set hid.reset_pin (...); `unkvm doctor` prints the lines' } });
    expect(mcu).toContain('It is done by this device.');
    expect(mcu).toMatch(/data-testid="reset-note"[^>]*>No reset line is configured: set hid.reset_pin/);
  });
  it('no touch hint on a desktop (no touch support in the test environment)', () => {
    expect(page({})).not.toContain('touch-key-hint');
  });
  it('Pen & touch is shown only where the device can switch it, disabled with the reason', () => {
    expect(page({})).not.toContain('data-testid="digitizer-mode"');
    const on = page({ hid: { ...hid, digitizer: { pen: true, touch: false, contacts: 0 }, digitizer_mode: 'pen', digitizer_note: null } });
    expect(on).toContain('data-testid="digitizer-mode"');
    expect(on).toMatch(/aria-checked="true"[^>]*data-testid="digitizer-pen"/);
    expect(on).not.toMatch(/disabled[^>]*data-testid="digitizer-off"/);
    const note = 'The USB gadget also serves the camera';
    const off = page({ hid: { ...hid, digitizer_mode: 'off', digitizer_note: note } });
    expect(off).toMatch(/disabled[^>]*data-testid="digitizer-touch"/);
    expect(off).toMatch(new RegExp(`data-testid="digitizer-note"[^>]*>${note}`));
  });
});

describe('the wake button next to the still-picture hint', () => {
  it('is offered with the hint and only then', () => {
    const screen = { kind: 'playing' } as const;
    const withWake = html(Screen, { screen, hint: 'Picture has not changed for 25 s — the target may be asleep', wake: true });
    expect(withWake).toContain('the target may be asleep');
    expect(withWake).toContain('data-testid="wake-button"');
    expect(html(Screen, { screen, hint: 'Picture has not changed for 25 s', wake: false })).not.toContain('wake-button');
    expect(html(Screen, { screen, hint: null, wake: true })).not.toContain('wake-button');
  });
});

describe('the decoder choice goes through PUT /api/video/settings', () => {
  it('sends it and returns the one note for a read-only disk', async () => {
    const calls: unknown[] = [];
    const reply = { ...settings, jpeg_decoder: 'hardware', saved: false, read_only: true } as Settings;
    const r = await applyChange(async (p: unknown) => (calls.push(p), reply), { jpeg_decoder: 'hardware' });
    expect(calls).toEqual([{ jpeg_decoder: 'hardware' }]);
    expect(r.settings.jpeg_decoder).toBe('hardware');
    expect(r.note).toBe('Not saved: read-only system.');
  });
  it('no note when saved, and the server error is passed on', async () => {
    expect((await applyChange(async () => ({ ...settings, saved: true }) as Settings, {})).note).toBe('');
    await expect(applyChange(async () => { throw new Error('jpeg_decoder must be auto, software or hardware'); }, {})).rejects.toThrow('must be auto');
  });
  it('the panel has a single note line, not one per control', () => {
    const h = html(SettingsPanel, panelProps());
    expect((h.match(/class="note"/g) ?? []).length).toBeLessThanOrEqual(1);
    void writable;
  });
});

describe('Picture shape in Settings > Video', () => {
  it('offers Auto, Manual and Off, marks the current one and says what is in force', () => {
    const h = html(SettingsPanel, panelProps({ shape: { mode: 'auto', manual: '16:9' }, shapeText: '16:9 (assumed)' }));
    expect(h).toContain('data-testid="picture-shape"');
    for (const l of ['Auto', 'Manual', 'Off']) expect(h).toContain(`>${l}</button>`);
    expect(h).toMatch(/aria-checked="true"[^>]*>Auto</);
    expect(h).toContain('16:9 (assumed)');
    expect(h).toContain('Mouse and touch positions stay exact');
    expect(h).not.toContain('aria-label="Manual picture shape"');
  });
  it('Manual shows the four ratios', () => {
    const h = html(SettingsPanel, panelProps({ shape: { mode: 'manual', manual: '5:4' }, shapeText: '5:4' }));
    expect(h).toContain('aria-label="Manual picture shape"');
    for (const l of ['16:9', '16:10', '4:3', '5:4']) expect(h).toContain(`>${l}</button>`);
    expect(h).toMatch(/aria-checked="true"[^>]*>5:4</);
  });
  it('the resolution select shows each size with its shape', () => {
    const h = html(CaptureSection, { initial: info });
    expect(h).toContain('1920×1080 (16:9)');
    expect(h).toContain('1280×720 (16:9)');
  });
  it('the picture is laid out in a fitted box only when a shape is forced', () => {
    const screen = { kind: 'playing' } as const;
    // no ResizeObserver in a server render: the layout falls back to CSS letterboxing
    expect(html(Screen, { screen, aspect: 16 / 9 })).not.toContain('data-shaped');
  });
});

describe('CameraSection and CameraButton', () => {
  const base: CS = {
    phase: 'live',
    status: { source: 'helper', why: 'set', ready: true, drops: { no_destination: 1, link_backlog: 0, invalid: 0, too_large: 0, wrong_size: 2 } },
    error: null, refused: null, connected: true, devices: [], prefs: DEFAULT_PREFS, resumable: false,
    host: { ready: true, reason: null, streaming: true, width: 640, height: 480, fps: 30, max_bytes: 1 },
  };
  const cam = (p: Partial<CS> = {}) => {
    const s = { ...base, ...p };
    return { ...s, view: cameraView(s) };
  };
  const stats = { ...emptyCameraStats, fps: 12, lastBytes: 30 * 1024, rttMs: 41.2, tooLarge: 1 };

  it('live: state line, three selects, the figures; the device picker only with two cameras', () => {
    const h = html(CameraSection, { camera: cam(), stats, onToggle() {}, setPrefs() {} });
    expect(h).toContain('data-testid="camera-switch"');
    // Obvious (it goes to the target): no "Goes to".
    expect(h).not.toContain('Goes to');
    expect(h).toMatch(/aria-expanded="false"[^>]*data-testid="camera-details"/);
    expect(h).toContain('640×480 @ 30');
    expect(h).toContain('12 fps, 30 KB');
    expect(h).toContain('41 ms');
    expect(h).toMatch(/Drops<\/dt><dd[^>]*>4</);
    expect((h.match(/<select/g) ?? []).length).toBe(3);
    const two = html(CameraSection, { camera: cam({ devices: [{ id: 'a', label: 'Front' }, { id: 'b', label: 'Back' }] }), stats, onToggle() {}, setPrefs() {} });
    expect((two.match(/<select/g) ?? []).length).toBe(4);
    expect(two).toContain('Front');
  });

  it('no camera function: only why', () => {
    const h = html(CameraSection, { camera: cam({ phase: 'off', host: null, status: { source: 'off', why: 'no gadget camera', ready: false } }), stats, onToggle() {}, setPrefs() {} });
    expect(h).toContain('No camera on the target');
    expect(h).toContain('no gadget camera');
    expect(h).not.toContain('<select');
  });

  it('button: struck through when not live', () => {
    const live = html(CameraButton, { view: cameraView(cam()), onToggle() {}, onExplain() {} });
    const off = html(CameraButton, { view: cameraView(cam({ phase: 'off', host: null })), onToggle() {}, onExplain() {} });
    expect(live).toContain('data-testid="camera-button"');
    expect(live).not.toContain('M4 4l16 16');
    expect(off).toContain('M4 4l16 16');
  });
});
