// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Ahmet OZER

import { describe, expect, it } from 'vitest';
import { ModeController, STORE_KEY, loadPref, type ModeState, type StorageLike } from './videomode';

function mem(init: Record<string, string> = {}): StorageLike & { m: Record<string, string> } {
  const m = { ...init };
  return { m, getItem: (k) => m[k] ?? null, setItem: (k, v) => void (m[k] = v) };
}

function rig(storage: StorageLike | null = mem()) {
  const log: string[] = [];
  const states: ModeState[] = [];
  let fail: ((r: string) => void) | null = null;
  const mc = new ModeController({
    storage,
    change: (s) => states.push(s),
    startH264: () => {
      log.push('start h264');
      return { stop: () => log.push('stop h264') };
    },
    startMjpeg: (f) => {
      fail = f;
      log.push('start mjpeg');
      return { stop: () => log.push('stop mjpeg') };
    },
  });
  return { mc, log, states, fail: (r: string) => fail!(r), last: () => states[states.length - 1] };
}

describe('video mode', () => {
  it('defaults to H.264 and starts it at once', () => {
    const r = rig();
    r.mc.start();
    expect(r.log).toEqual(['start h264']);
    r.mc.setAvailable(true);
    expect(r.log).toEqual(['start h264']);
    expect(r.last()).toMatchObject({ pref: 'h264', active: 'h264', available: true });
  });

  it('remembers the choice per device', () => {
    const s = mem();
    const r = rig(s);
    r.mc.start();
    r.mc.setAvailable(true);
    r.mc.choose('mjpeg');
    expect(s.m[STORE_KEY]).toBe('mjpeg');
    expect(loadPref(s)).toBe('mjpeg');
    expect(loadPref(mem({ [STORE_KEY]: 'junk' }))).toBe('h264');
    expect(loadPref(null)).toBe('h264');
  });

  it('with MJPEG remembered, waits for availability and starts no H.264 session first', () => {
    const r = rig(mem({ [STORE_KEY]: 'mjpeg' }));
    r.mc.start();
    expect(r.log).toEqual([]);
    r.mc.setAvailable(true);
    expect(r.log).toEqual(['start mjpeg']);
    expect(r.last().active).toBe('mjpeg');
  });

  it('with MJPEG remembered but unavailable, runs H.264', () => {
    const r = rig(mem({ [STORE_KEY]: 'mjpeg' }));
    r.mc.start();
    r.mc.setAvailable(false);
    expect(r.log).toEqual(['start h264']);
    expect(r.last()).toMatchObject({ pref: 'mjpeg', active: 'h264' });
  });

  it('switching stops the old player before starting the new one, back and forth', () => {
    const r = rig();
    r.mc.start();
    r.mc.setAvailable(true);
    r.mc.choose('mjpeg');
    r.mc.choose('h264');
    r.mc.choose('h264'); // no-op
    r.mc.choose('mjpeg');
    expect(r.log).toEqual(['start h264', 'stop h264', 'start mjpeg', 'stop mjpeg', 'start h264', 'stop h264', 'start mjpeg']);
  });

  it('falls back to H.264 with a notice, keeps the preference, ignores stale failures', () => {
    const s = mem();
    const r = rig(s);
    r.mc.start();
    r.mc.setAvailable(true);
    r.mc.choose('mjpeg');
    r.fail('socket closed (1006)');
    expect(r.log.slice(-2)).toEqual(['stop mjpeg', 'start h264']);
    expect(r.last()).toMatchObject({ pref: 'mjpeg', active: 'h264' });
    expect(r.last().notice).toContain('socket closed (1006)');
    expect(s.m[STORE_KEY]).toBe('mjpeg');
    // A late failure from the old player changes nothing.
    r.fail('again');
    expect(r.log.filter((l) => l === 'start h264').length).toBe(2);
    r.mc.dismissNotice();
    expect(r.last().notice).toBeNull();
    // Choosing it again retries.
    r.mc.choose('mjpeg');
    expect(r.log[r.log.length - 1]).toBe('start mjpeg');
  });

  it('stop stops the running player', () => {
    const r = rig();
    r.mc.start();
    r.mc.stop();
    expect(r.log).toEqual(['start h264', 'stop h264']);
  });
});
