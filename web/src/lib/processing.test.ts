// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Ahmet OZER

import { describe, expect, it } from 'vitest';
import { codecInUse, codecName, encoderTitle, encoderUnavailable, idleReason, implOf, levelText, linkFromStats, ownSession, parseEncoderChoice, processingFromStats, retryText, serverFromStats } from './processing';

const base = {
  server: { version: '0.1.0', commit: 'abc1234', config_read_only: true },
  capture: { current: { width: 1280, height: 720, fps: 30 }, wanted: { width: 1280, height: 720, fps: 30 }, modes: [{ width: 1280, height: 720, fps: [30] }], active: true, error: null },
  video: {
    running: true,
    fps_in: 29.4,
    encode_ms_avg: 5.84,
    encoder: 'hardware (/dev/video11)',
    encoder_error: null,
    encoder_failures: 0,
    encoder_retry_in_ms: null,
    encoder_note: null,
    jpeg_decoder: 'hardware (/dev/video10)',
    jpeg_decoder_note: null,
    jpeg_decode_ms: 21.4,
    level_idc: 31,
    width: 1280,
    height: 720,
  },
  webrtc: {
    sessions: [
      { client_id: 'other', rtt_ms: 40, candidate: { protocol: 'tcp', network: 'external' } },
      { client_id: 'mine', rtt_ms: 3.2, candidate: { protocol: 'udp', network: 'local' } },
    ],
  },
};

describe('processingFromStats', () => {
  it('reads the decoder, encoder and capture figures', () => {
    const p = processingFromStats(base, 'auto');
    expect(p.decoder).toMatchObject({ impl: 'hardware', label: 'hardware (/dev/video10)', decodeMs: 21.4, failed: false, choice: 'auto' });
    expect(p.encoder).toMatchObject({ impl: 'hardware', level: '3.1', encodeMs: 5.84, error: null });
    expect(p.capture).toMatchObject({ width: 1280, height: 720, fps: 30, measured: false });
    expect(p.decodesJpeg).toBe(true);
  });
  it('a fallback shows its reason and is flagged', () => {
    const s = { ...base, video: { ...base.video, jpeg_decoder: 'software (the hardware decoder failed)', jpeg_decoder_note: 'hardware decoder failed: timeout', jpeg_decoder_failed: true } };
    const p = processingFromStats(s, 'hardware');
    expect(p.decoder).toMatchObject({ impl: 'software', failed: true, note: 'hardware decoder failed: timeout', choice: 'hardware' });
  });
  it('guesses a failure from the note when the server does not say', () => {
    const s = { video: { jpeg_decoder: 'software, 3 threads', jpeg_decoder_note: 'hardware decoder failed: x' } };
    expect(processingFromStats(s).decoder.failed).toBe(true);
    expect(processingFromStats({ video: { jpeg_decoder: 'software, 3 threads', jpeg_decoder_note: 'GPU memory is 76 MB' } }).decoder.failed).toBe(false);
  });
  it('encoder error and retry state', () => {
    const s = { video: { running: false, encoder: 'software (libvpx VP8 v1.17.0)', encoder_error: 'open failed', encoder_retry_in_ms: 5000, encoder_failures: 3 } };
    const p = processingFromStats(s);
    expect(p.encoder).toMatchObject({ impl: 'software', error: 'open failed', retryInMs: 5000, failures: 3, encodeMs: null });
    expect(retryText(5000)).toBe('retrying in 5 s');
    expect(retryText(0)).toBe('retrying now');
  });
  it('leaves out what is missing: no pipeline, no capture, no decoder', () => {
    const none = processingFromStats({ video: null, capture: null });
    expect(none.present).toBe(false);
    const test = processingFromStats({ video: { running: true, fps_in: 30, width: 640, height: 480 }, capture: null });
    expect(test.decodesJpeg).toBe(false);
    expect(test.decoder.label).toBeNull();
    expect(test.capture).toMatchObject({ width: 640, height: 480, fps: 30, measured: true });
    expect(test.encoder.level).toBeNull();
  });
  it('implOf and levelText', () => {
    expect(implOf('hardware (/dev/video10)')).toBe('hardware');
    expect(implOf('software, on the capture thread')).toBe('software');
    expect(implOf(null)).toBeNull();
    expect(levelText(40)).toBe('4.0');
    expect(levelText(null)).toBeNull();
  });
});

describe('encoder codec and choice', () => {
  it('names the codec in use: the browser first, else the server, else none', () => {
    expect(codecName('h264')).toBe('H.264');
    expect(codecName('VP8')).toBe('VP8');
    expect(codecName('jpeg')).toBeNull();
    expect(codecName(undefined)).toBeNull();
    // After a switch the browser sees the new codec at the next keyframe, before the next poll.
    expect(codecInUse('VP8', 'h264')).toBe('VP8');
    expect(codecInUse(null, 'h264')).toBe('H.264');
    expect(codecInUse(null, null)).toBeNull();
  });
  it('titles the encoder row after the codec', () => {
    expect(encoderTitle('H.264')).toBe('H.264 encoder');
    expect(encoderTitle('VP8')).toBe('VP8 encoder');
    expect(encoderTitle(null)).toBe('Video encoder');
  });
  it('reads codec and choice; no H.264 level for VP8', () => {
    const h = processingFromStats({ ...base, video: { ...base.video, codec: 'h264', encoder_choice: 'auto' } });
    expect(h.encoder).toMatchObject({ codec: 'H.264', choice: 'auto', level: '3.1' });
    // A stale level_idc next to a VP8 keyframe is not shown.
    const v = processingFromStats({ ...base, video: { ...base.video, codec: 'vp8', encoder: 'software (libvpx VP8 v1.17.0)', encoder_choice: 'software' } });
    expect(v.encoder).toMatchObject({ codec: 'VP8', choice: 'software', level: null, impl: 'software' });
    // The settings reply wins over the stats poll.
    expect(processingFromStats({ ...base, video: { ...base.video, encoder_choice: 'auto' } }, null, 'hardware').encoder.choice).toBe('hardware');
    // An older server says neither.
    expect(processingFromStats(base).encoder).toMatchObject({ codec: null, choice: null, level: '3.1' });
  });
  it('parses choices and the unavailable list', () => {
    expect(parseEncoderChoice('hardware')).toBe('hardware');
    expect(parseEncoderChoice('m2m')).toBeNull();
    expect(encoderUnavailable({ hardware: 'no hardware H.264 encoder', bogus: 'x', software: 3 })).toEqual({ hardware: 'no hardware H.264 encoder' });
    expect(encoderUnavailable(undefined)).toEqual({});
  });
});

describe('server and link', () => {
  it('server info', () => {
    expect(serverFromStats(base)).toEqual({ version: '0.1.0', commit: 'abc1234', configReadOnly: true });
    expect(serverFromStats({})).toEqual({ version: null, commit: null, configReadOnly: null });
  });
  it('picks this page session by client id, or the only one', () => {
    expect(ownSession(base, 'mine').rtt_ms).toBe(3.2);
    expect(ownSession(base, 'nobody')).toBeNull();
    expect(ownSession({ webrtc: { sessions: [{ client_id: 'x' }] } }, 'y').client_id).toBe('x');
    expect(linkFromStats(base, 'mine')).toEqual({ protocol: 'udp', network: 'local', rttMs: 3.2 });
    expect(linkFromStats({}, 'mine')).toEqual({ protocol: null, network: null, rttMs: null });
  });
});

describe('what is active now', () => {
  const live = { ...base, video: { ...base.video, encoder_active: true, decoder_active: true, last_encode_age_ms: 20, last_decode_age_ms: 30, h264_viewers: 1, mjpeg_viewers: 0 } };
  it('live: both active, figures as they are', () => {
    const p = processingFromStats(live);
    expect(p.encoder).toMatchObject({ active: true, encodeMs: 5.84, level: '3.1', size: '1280×720' });
    expect(p.decoder).toMatchObject({ active: true, decodeMs: 21.4 });
  });
  it('WebRTC to LAN: the viewers say why, the last figures are kept with their age', () => {
    const lan = processingFromStats({
      ...base,
      video: { ...base.video, encoder_active: false, decoder_active: false, last_encode_age_ms: 180_000, last_decode_age_ms: 180_000, encode_ms_avg: 0, encode_ms_last: 17.1, h264_viewers: 0, mjpeg_viewers: 1 },
    });
    expect(lan.encoder).toMatchObject({ active: false, encodeMs: 17.1, lastAgeMs: 180_000, level: '3.1' });
    expect(lan.decoder).toMatchObject({ active: false, label: 'hardware (/dev/video10)', lastAgeMs: 180_000 });
    expect(idleReason(lan, 'encoder')).toBe('Idle — not used in Lowest latency mode');
    expect(idleReason(lan, 'decoder')).toBe('Not decoding — JPEG frames are passed through');
  });
  it('no viewer at all', () => {
    const none = processingFromStats({ ...base, video: { ...base.video, running: false, encoder_active: false, decoder_active: false, h264_viewers: 0, mjpeg_viewers: 0 } });
    expect(idleReason(none, 'encoder')).toBe('Idle — no viewer');
    expect(idleReason(none, 'decoder')).toBe('Not decoding — no viewer');
  });
  it('an older server without the flags: running with a viewer counts as active, MJPEG-only does not', () => {
    expect(processingFromStats(base).encoder.active).toBe(true);
    expect(processingFromStats({ ...base, video: { ...base.video, h264_viewers: 0, mjpeg_viewers: 1 } }).encoder.active).toBe(false);
  });
});
