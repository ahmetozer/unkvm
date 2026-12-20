// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Ahmet OZER

// "Connected but no picture" watchdog for the WebRTC player. Pure logic: timers and actions are
// injected, so it is unit-tested with fake timers.
//
// Once ICE/DTLS is up the reconnect logic (reconnect.ts) has nothing left to time out, so a
// <video> that never fires 'playing' (lost or undecodable keyframe, autoplay refused, a decoder
// that rejects the stream) would wait forever. The watchdog recovers in steps:
//
//   connected, not playing ──firstMs──▶ report + nudge (play() again, re-attach the stream,
//                                       ask the device for a keyframe)
//                          ──secondMs─▶ report + re-offer (new peer connection)
//   after maxAttempts re-offers without a picture ─▶ 'failed': the page says so and offers
//                                                    Retry (and the MJPEG mode if available)
//
// An autoplay refusal (play() rejected with NotAllowedError) goes straight to 'blocked': waiting
// would not help, the page asks for a tap instead. While the page is hidden nothing is timed (iOS
// suspends media in background tabs); the wait starts again when it is visible.

import type { Timers } from './reconnect';

/** none: playing or not connected; waiting/recovering: connected without a picture. */
export type Stall = 'none' | 'waiting' | 'recovering' | 'failed' | 'blocked';

export interface StallState {
  stall: Stall;
  /** Re-offers made without a picture (since the last picture). */
  attempts: number;
}

export interface WatchdogHooks {
  /** Collect the browser's video statistics and send them to the device log. */
  report(step: string, serious: boolean): void;
  /** Step 1: play() again, re-attach the stream, ask the device for a keyframe. */
  nudge(): void;
  /** Step 2: tear down and make a new offer. */
  reoffer(): void;
  change(s: StallState): void;
}

export interface WatchdogOptions {
  /** Connected without a picture this long: report and nudge. */
  firstMs: number;
  /** Then this much longer: report and re-offer. */
  secondMs: number;
  /** Re-offers before giving up and saying so. */
  maxAttempts: number;
}

export const watchdogDefaults: WatchdogOptions = { firstMs: 4000, secondMs: 4000, maxAttempts: 3 };

export class Watchdog {
  private st: StallState = { stall: 'none', attempts: 0 };
  private timer: unknown = null;
  private connectedNow = false;
  private playingNow = false;
  private visible = true;
  /** The user tapped "start video" and no picture has come since. */
  private tapped = false;

  constructor(
    private hooks: WatchdogHooks,
    private timers: Timers,
    private o: WatchdogOptions = watchdogDefaults,
  ) {}

  get state(): StallState {
    return this.st;
  }

  /** ICE/DTLS is up (a new or re-made connection). */
  connected(): void {
    this.connectedNow = true;
    this.arm();
  }

  /** The connection is gone (backoff, reconnecting, stopped). */
  disconnected(): void {
    this.connectedNow = false;
    this.playingNow = false;
    this.clear();
    if (this.st.stall === 'waiting') this.set('none');
  }

  /** The video element shows frames. */
  playing(): void {
    this.playingNow = true;
    this.clear();
    const was = this.st;
    if (this.tapped || was.stall === 'blocked') {
      this.hooks.report('picture shown after a tap', false);
    } else if (was.stall === 'recovering' || was.stall === 'failed') {
      this.hooks.report(`picture shown after the watchdog stepped in (${was.attempts} re-offer(s))`, false);
    }
    this.tapped = false;
    this.st = { stall: 'none', attempts: 0 };
    if (was.stall !== 'none' || was.attempts !== 0) this.hooks.change(this.st);
  }

  /** The video element stopped showing frames (emptied: its stream went away). Only a picture
   *  that was showing restarts the wait; the nudge's own re-attach does not. */
  notPlaying(): void {
    if (!this.playingNow) return;
    this.playingNow = false;
    if (this.connectedNow) this.arm();
  }

  /** play() was refused. Only NotAllowedError means "needs a user gesture". */
  playRejected(name: string): void {
    if (name !== 'NotAllowedError' || this.playingNow || this.st.stall === 'blocked') return;
    this.clear();
    this.set('blocked');
    this.hooks.report('autoplay refused (NotAllowedError): asking for a tap', true);
  }

  /** The user tapped "start video" (the player has called play() inside the gesture). */
  userStarted(): void {
    if (this.st.stall !== 'blocked') return;
    this.tapped = true;
    this.set('none');
    if (this.connectedNow) this.arm();
  }

  /** The user pressed Retry after a failure: start over with a new connection. */
  retry(): void {
    this.clear();
    this.st = { stall: 'recovering', attempts: 0 };
    this.hooks.change(this.st);
    this.hooks.report('retry pressed', false);
    this.hooks.reoffer();
  }

  setVisible(v: boolean): void {
    this.visible = v;
    if (!v) this.clear();
    else this.arm();
  }

  stop(): void {
    this.clear();
  }

  private arm(): void {
    this.clear();
    if (!this.connectedNow || this.playingNow || !this.visible) return;
    if (this.st.stall === 'failed' || this.st.stall === 'blocked') return;
    this.set(this.st.attempts > 0 || this.st.stall === 'recovering' ? 'recovering' : 'waiting');
    this.timer = this.timers.set(() => this.first(), this.o.firstMs);
  }

  private first(): void {
    this.timer = null;
    this.hooks.report(`no picture ${this.o.firstMs / 1000} s after connect (attempt ${this.st.attempts + 1} of ${this.o.maxAttempts}); nudging`, true);
    this.set('recovering');
    this.hooks.nudge();
    this.timer = this.timers.set(() => this.second(), this.o.secondMs);
  }

  private second(): void {
    this.timer = null;
    const attempts = this.st.attempts + 1;
    if (attempts >= this.o.maxAttempts) {
      this.st = { stall: 'failed', attempts };
      this.hooks.change(this.st);
      this.hooks.report(`no picture after ${attempts} attempt(s); giving up, the page offers Retry`, true);
      return;
    }
    this.hooks.report(`still no picture ${this.o.secondMs / 1000} s after the nudge; re-offering`, true);
    this.st = { stall: 'recovering', attempts };
    this.hooks.change(this.st);
    this.hooks.reoffer();
  }

  private clear(): void {
    if (this.timer !== null) this.timers.clear(this.timer);
    this.timer = null;
  }

  private set(stall: Stall): void {
    if (this.st.stall === stall) return;
    this.st = { ...this.st, stall };
    this.hooks.change(this.st);
  }
}
