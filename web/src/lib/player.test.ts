// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Ahmet OZER

import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { Player, serverCodecsFirst, type PlayerState } from './player';

// The player in a node test: document/window are stubs, the <video> is a fake whose play()
// rejects the way iOS does in Low Power Mode. Nothing is connected (no RTCPeerConnection):
// the path under test is play() -> refusal -> "Tap to start video" -> tap -> play().

type Listener = () => void;
function target() {
  const l = new Map<string, Listener[]>();
  return {
    addEventListener: (t: string, f: Listener) => l.set(t, [...(l.get(t) ?? []), f]),
    removeEventListener: (t: string, f: Listener) => l.set(t, (l.get(t) ?? []).filter((g) => g !== f)),
    fire: (t: string) => (l.get(t) ?? []).forEach((f) => f()),
  };
}

function fakeVideo(refuse: () => boolean) {
  const t = target();
  return Object.assign(t, {
    muted: false, playsInline: false, autoplay: false, srcObject: null,
    readyState: 0, paused: true, networkState: 0, videoWidth: 0, videoHeight: 0, error: null,
    plays: 0,
    play(this: { plays: number }) {
      this.plays++;
      if (refuse()) return Promise.reject(Object.assign(new Error('The request is not allowed by the user agent'), { name: 'NotAllowedError' }));
      return Promise.resolve();
    },
  });
}

describe('Player: autoplay refused', () => {
  const doc = Object.assign(target(), { visibilityState: 'visible' });
  beforeEach(() => {
    vi.stubGlobal('document', doc);
    vi.stubGlobal('window', target());
  });
  afterEach(() => vi.unstubAllGlobals());

  it('sets the iOS attributes, shows "tap to start" on NotAllowedError, and plays after the tap', async () => {
    let refuse = true;
    const v = fakeVideo(() => refuse);
    const states: PlayerState[] = [];
    const reports: string[] = [];
    const p = new Player(v as unknown as HTMLVideoElement, {
      state: (s) => states.push(s),
      report: (kind, msg) => reports.push(`${kind}: ${msg}`),
    });
    expect([v.muted, v.playsInline, v.autoplay]).toEqual([true, true, true]);
    doc.fire('visibilitychange'); // the page came back: the player calls play()
    await Promise.resolve();
    await Promise.resolve();
    expect(v.plays).toBe(1);
    expect(states.at(-1)?.stall).toBe('blocked');
    await vi.waitFor(() => expect(reports.some((r) => r.startsWith('video-stall: autoplay refused'))).toBe(true));
    refuse = false;
    p.userStart();
    expect(v.plays).toBe(2);
    expect(states.at(-1)?.stall).toBe('none');
    v.fire('playing');
    expect(states.at(-1)?.playing).toBe(true);
    await vi.waitFor(() => expect(reports.some((r) => r.includes('picture shown after a tap'))).toBe(true));
    p.destroy();
  });

  it('ignores AbortError (a new stream replaced the old one)', async () => {
    const v = fakeVideo(() => false);
    v.play = () => Promise.reject(Object.assign(new Error('aborted'), { name: 'AbortError' }));
    const states: PlayerState[] = [];
    const p = new Player(v as unknown as HTMLVideoElement, { state: (s) => states.push(s) });
    doc.fire('visibilitychange');
    await Promise.resolve();
    await Promise.resolve();
    expect(states.some((s) => s.stall === 'blocked')).toBe(false);
    p.destroy();
  });
});

describe('serverCodecsFirst', () => {
  it('puts the server H.264 profiles, then VP8, first and keeps every other codec', () => {
    const c = (mimeType: string, sdpFmtpLine?: string) => ({ mimeType, sdpFmtpLine });
    const caps = [
      c('video/VP9', 'profile-id=0'),
      c('video/rtx'),
      c('video/H264', 'level-asymmetry-allowed=1;packetization-mode=1;profile-level-id=640c1f'),
      c('video/VP8'),
      c('video/H264', 'level-asymmetry-allowed=1;packetization-mode=1;profile-level-id=42e01f'),
      c('video/H264', 'level-asymmetry-allowed=1;packetization-mode=0;profile-level-id=42e01f'),
      c('video/AV1'),
    ];
    const out = serverCodecsFirst(caps);
    expect(out.map((x) => x.mimeType + (x.sdpFmtpLine?.match(/42e01f|640c1f/)?.[0] ?? ''))).toEqual([
      'video/H26442e01f',
      'video/VP8',
      'video/VP9',
      'video/rtx',
      'video/H264640c1f',
      'video/H26442e01f',
      'video/AV1',
    ]);
    expect(out).toHaveLength(caps.length);
  });
});
