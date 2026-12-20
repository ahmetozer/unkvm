// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Ahmet OZER

import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { Watchdog, watchdogDefaults, type StallState } from './watchdog';
import { realTimers } from './reconnect';

function harness() {
  const log: string[] = [];
  const states: StallState[] = [];
  const reports: { step: string; serious: boolean }[] = [];
  const wd = new Watchdog(
    {
      report: (step, serious) => reports.push({ step, serious }),
      nudge: () => log.push('nudge'),
      reoffer: () => log.push('reoffer'),
      change: (s) => states.push(s),
    },
    realTimers,
    watchdogDefaults,
  );
  const stall = () => wd.state.stall;
  return { wd, log, states, reports, stall };
}

describe('Watchdog', () => {
  beforeEach(() => vi.useFakeTimers());
  afterEach(() => vi.useRealTimers());

  it('does nothing while the picture arrives in time', () => {
    const h = harness();
    h.wd.connected();
    expect(h.stall()).toBe('waiting');
    vi.advanceTimersByTime(3000);
    h.wd.playing();
    vi.advanceTimersByTime(60_000);
    expect(h.log).toEqual([]);
    expect(h.reports).toEqual([]);
    expect(h.stall()).toBe('none');
  });

  it('nudges after 4 s, re-offers after 4 s more, gives up after 3 attempts', () => {
    const h = harness();
    h.wd.connected();
    vi.advanceTimersByTime(3999);
    expect(h.log).toEqual([]);
    vi.advanceTimersByTime(1);
    expect(h.log).toEqual(['nudge']);
    expect(h.stall()).toBe('recovering');
    expect(h.reports[0]).toMatchObject({ serious: true });
    expect(h.reports[0].step).toMatch(/no picture 4 s after connect \(attempt 1 of 3\)/);
    vi.advanceTimersByTime(4000);
    expect(h.log).toEqual(['nudge', 'reoffer']);
    expect(h.wd.state).toEqual({ stall: 'recovering', attempts: 1 });
    // The re-offer tears down (disconnected) and connects again.
    h.wd.disconnected();
    expect(h.stall()).toBe('recovering');
    h.wd.connected();
    vi.advanceTimersByTime(8000);
    h.wd.disconnected();
    h.wd.connected();
    vi.advanceTimersByTime(8000);
    expect(h.log).toEqual(['nudge', 'reoffer', 'nudge', 'reoffer', 'nudge']);
    expect(h.wd.state).toEqual({ stall: 'failed', attempts: 3 });
    expect(h.reports.at(-1)!.step).toMatch(/giving up/);
    // No silent loop: nothing more happens on its own.
    vi.advanceTimersByTime(120_000);
    h.wd.connected();
    vi.advanceTimersByTime(120_000);
    expect(h.log.length).toBe(5);
  });

  it('Retry starts over; a picture clears the failure and is reported', () => {
    const h = harness();
    h.wd.connected();
    vi.advanceTimersByTime(8000);
    h.wd.connected();
    vi.advanceTimersByTime(8000);
    h.wd.connected();
    vi.advanceTimersByTime(8000);
    expect(h.stall()).toBe('failed');
    h.wd.retry();
    expect(h.wd.state).toEqual({ stall: 'recovering', attempts: 0 });
    expect(h.log.at(-1)).toBe('reoffer');
    h.wd.connected();
    h.wd.playing();
    expect(h.wd.state).toEqual({ stall: 'none', attempts: 0 });
    expect(h.reports.at(-1)).toMatchObject({ serious: false });
    expect(h.reports.at(-1)!.step).toMatch(/picture shown/);
  });

  it('the nudge re-attaching the stream does not restart the wait', () => {
    const h = harness();
    h.wd.connected();
    vi.advanceTimersByTime(4000);
    h.wd.notPlaying(); // 'emptied' from the re-attach
    vi.advanceTimersByTime(4000);
    expect(h.log).toEqual(['nudge', 'reoffer']);
  });

  it('a picture that stops while connected starts the wait again', () => {
    const h = harness();
    h.wd.connected();
    h.wd.playing();
    h.wd.notPlaying();
    expect(h.stall()).toBe('waiting');
    vi.advanceTimersByTime(4000);
    expect(h.log).toEqual(['nudge']);
  });

  it('autoplay refusal asks for a tap at once and waits for it', () => {
    const h = harness();
    h.wd.connected();
    h.wd.playRejected('AbortError'); // harmless: a new stream replaced the old one
    expect(h.stall()).toBe('waiting');
    h.wd.playRejected('NotAllowedError');
    expect(h.stall()).toBe('blocked');
    expect(h.reports[0].step).toMatch(/autoplay refused/);
    vi.advanceTimersByTime(60_000);
    expect(h.log).toEqual([]);
    h.wd.userStarted();
    expect(h.stall()).toBe('waiting');
    h.wd.playing();
    expect(h.stall()).toBe('none');
    expect(h.reports.at(-1)!.step).toMatch(/after a tap/);
  });

  it('a hidden page pauses the wait; visible again starts it afresh', () => {
    const h = harness();
    h.wd.connected();
    vi.advanceTimersByTime(3000);
    h.wd.setVisible(false);
    vi.advanceTimersByTime(60_000);
    expect(h.log).toEqual([]);
    h.wd.setVisible(true);
    vi.advanceTimersByTime(3999);
    expect(h.log).toEqual([]);
    vi.advanceTimersByTime(1);
    expect(h.log).toEqual(['nudge']);
  });

  it('a lost connection stops the timers', () => {
    const h = harness();
    h.wd.connected();
    h.wd.disconnected();
    expect(h.stall()).toBe('none');
    vi.advanceTimersByTime(60_000);
    expect(h.log).toEqual([]);
  });
});
