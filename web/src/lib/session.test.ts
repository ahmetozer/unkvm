// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Ahmet OZER

import { describe, expect, it } from 'vitest';
import { describeScreen, stillHint } from './session';
import type { PlayerState } from './player';
import type { ControlState } from './control';

const p = (o: Partial<PlayerState> = {}): PlayerState => ({ phase: 'connecting', reason: null, attempt: 0, playing: false, error: null, ...o });
const c = (o: Partial<ControlState> = {}): ControlState => ({ open: true, rttMs: 5, video: null, hid: null, hidStats: null, clients: 1, ...o });
const video = (signal: 'idle' | 'ok' | 'lost' | 'no_cable' | 'no_device' | 'unstable') => ({ source: 'test', signal, width: 1280, height: 720 });
const title = (s: ReturnType<typeof describeScreen>) => (s.kind === 'message' ? s.title : 'playing');

describe('describeScreen', () => {
  it('shows video when connected and playing with a good signal', () => {
    expect(describeScreen(p({ phase: 'connected', playing: true }), c({ video: video('ok') })).kind).toBe('playing');
  });
  it('signal states win over the player', () => {
    expect(title(describeScreen(p({ phase: 'connected', playing: true }), c({ video: video('no_cable') })))).toBe('No cable');
    expect(title(describeScreen(p(), c({ video: video('lost') })))).toBe('No signal');
    expect(title(describeScreen(p(), c({ video: video('no_device') })))).toBe('No capture device');
  });
  it('an idle capture (no viewer yet) shows no signal message', () => {
    expect(title(describeScreen(p({ phase: 'connected', playing: false }), c({ video: video('idle') })))).toBe('Waiting for video');
  });
  it('ignores a stale signal while the control socket is down', () => {
    expect(title(describeScreen(p({ phase: 'backoff', reason: 'signalling' }), c({ open: false, rttMs: null, video: video('lost') })))).toBe('Reconnecting');
  });
  it('says the media path is blocked when ICE fails but the control socket works', () => {
    expect(title(describeScreen(p({ phase: 'backoff', reason: 'ice-failed', attempt: 1 }), c()))).toBe('Cannot reach the device for video');
    expect(title(describeScreen(p({ phase: 'connecting', reason: 'timeout', attempt: 2 }), c()))).toBe('Cannot reach the device for video');
  });
  it('offers Lowest latency when the video packets do not get through (it travels on the page\'s own connection)', () => {
    const s = describeScreen(p({ phase: 'backoff', reason: 'ice-failed', attempt: 1 }), c(), true);
    expect(s).toMatchObject({ kind: 'message', actions: ['mjpeg'] });
    expect(describeScreen(p({ phase: 'backoff', reason: 'ice-failed', attempt: 1 }), c(), false)).not.toHaveProperty('actions');
  });
  it('first connect and reconnect wording', () => {
    expect(title(describeScreen(p(), c()))).toBe('Connecting');
    expect(title(describeScreen(p({ phase: 'backoff', reason: 'signalling', attempt: 1 }), c({ open: false, rttMs: null })))).toBe('Reconnecting');
  });
  it('a stopped player with an error (session limit) says why and does not spin', () => {
    const s = describeScreen(p({ phase: 'idle', error: 'Too many video sessions are open (too many video sessions (limit 4)).' }), c());
    expect(s).toMatchObject({ kind: 'message', title: 'Video not started', busy: false });
    expect(s.kind === 'message' && s.detail).toContain('limit 4');
  });
  it('a plain stopped player is still just stopped', () => {
    expect(title(describeScreen(p({ phase: 'idle' }), c()))).toBe('Video stopped');
  });
});

describe('describeScreen: encoder failure', () => {
  const err = 'H.264 encoder /dev/video11: start streaming: No such process (os error 3)';
  const failed = c({ video: { ...video('ok'), encoder_error: err } });
  it('says the encoder failed instead of waiting for video', () => {
    const s = describeScreen(p({ phase: 'connected', playing: false }), failed);
    expect(s).toMatchObject({ kind: 'message', title: 'Video encoder failed to start', busy: true });
    expect(s.kind === 'message' && s.detail).toContain('os error 3');
  });
  it('wins over the no-picture watchdog states', () => {
    expect(title(describeScreen(p({ phase: 'connected', stall: 'recovering', stallAttempts: 1 }), failed))).toBe('Video encoder failed to start');
    expect(title(describeScreen(p({ phase: 'connected', stall: 'failed', stallAttempts: 3 }), failed))).toBe('Video encoder failed to start');
  });
  it('a signal problem still comes first, and a stale error is ignored while the socket is down', () => {
    const lost = c({ video: { ...video('lost'), encoder_error: err } });
    expect(title(describeScreen(p(), lost))).toBe('No signal');
    const down = c({ open: false, rttMs: null, video: { ...video('ok'), encoder_error: err } });
    expect(title(describeScreen(p({ phase: 'connected', playing: false }), down))).toBe('Waiting for video');
  });
  it('does not concern the MJPEG mode', () => {
    expect(describeScreen(p({ phase: 'connected', playing: true }), failed, true, true).kind).toBe('playing');
  });
  it('goes back to waiting for video when the error is gone', () => {
    expect(title(describeScreen(p({ phase: 'connected', playing: false }), c({ video: video('ok') })))).toBe('Waiting for video');
  });
});

describe('describeScreen: no picture although connected', () => {
  const ok = c({ video: video('ok') });
  it('asks for a tap when autoplay was refused', () => {
    const s = describeScreen(p({ phase: 'connected', stall: 'blocked' }), ok);
    expect(s).toMatchObject({ kind: 'message', title: 'Tap to start video', actions: ['start'], busy: false });
  });
  it('says when it is trying again', () => {
    const s = describeScreen(p({ phase: 'connected', stall: 'recovering', stallAttempts: 1 }), ok);
    expect(s).toMatchObject({ title: 'Waiting for video', busy: true });
    expect(s.kind === 'message' && s.detail).toMatch(/attempt 2/);
    expect(title(describeScreen(p({ phase: 'backoff', reason: 'no-video', attempt: 1 }), ok))).toBe('Waiting for video');
  });
  it('gives up with Retry, and offers MJPEG only where the server has it', () => {
    const failed = p({ phase: 'connected', stall: 'failed', stallAttempts: 3 });
    expect(describeScreen(failed, ok)).toMatchObject({ title: 'No picture from the video stream', actions: ['retry'] });
    const s = describeScreen(failed, ok, true);
    expect(s).toMatchObject({ actions: ['retry', 'mjpeg'] });
    expect(s.kind === 'message' && s.detail).toMatch(/after 3 attempts/);
  });
  it('a signal problem still wins', () => {
    expect(title(describeScreen(p({ phase: 'connected', stall: 'failed' }), c({ video: video('lost') })))).toBe('No signal');
  });
});

describe('stillHint', () => {
  it('appears from 10 s of a still picture, only while playing', () => {
    expect(stillHint(0, true)).toBeNull();
    expect(stillHint(undefined, true)).toBeNull();
    expect(stillHint(9, true)).toBeNull();
    expect(stillHint(25, false)).toBeNull();
    expect(stillHint(25, true)).toBe('Picture has not changed for 25 s — the target may be asleep');
    expect(stillHint(300, true)).toMatch(/for 5 min/);
    expect(stillHint(7300, true)).toMatch(/for 2 h/);
  });
});
