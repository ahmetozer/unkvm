// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Ahmet OZER

import { describe, expect, it } from 'vitest';
import { computeStats, type Sample } from './stats';

// Shaped like Chrome's getStats() output for a 720p stream, one second apart.
function chrome(t: number, k: number): Sample {
  return {
    t,
    stats: [
      {
        id: 'IT01V1', type: 'inbound-rtp', kind: 'video', frameWidth: 1280, frameHeight: 720,
        framesPerSecond: 29, framesDecoded: 100 * k, bytesReceived: 250_000 * k, packetsLost: 3 * k,
        nackCount: 2 * k, pliCount: k, jitterBufferDelay: 0.02 * 100 * k, jitterBufferEmittedCount: 100 * k,
        totalDecodeTime: 0.004 * 100 * k,
      },
      { id: 'T01', type: 'transport', selectedCandidatePairId: 'CP1' },
      { id: 'CP1', type: 'candidate-pair', state: 'succeeded', nominated: true, localCandidateId: 'L1', currentRoundTripTime: 0.012 },
      { id: 'CP0', type: 'candidate-pair', state: 'failed', localCandidateId: 'L0', currentRoundTripTime: 9 },
      { id: 'L1', type: 'local-candidate', protocol: 'udp' },
      { id: 'L0', type: 'local-candidate', protocol: 'tcp' },
    ],
  };
}

describe('computeStats', () => {
  it('derives rates and the delay estimate from two samples', () => {
    const s = computeStats(chrome(1000, 1), chrome(2000, 2));
    expect(s.width).toBe(1280);
    expect(s.height).toBe(720);
    expect(s.fps).toBeCloseTo(100);
    expect(s.kbps).toBeCloseTo(2000); // 250 kB/s
    expect(s.packetsLost).toBe(6);
    expect(s.nack).toBe(4);
    expect(s.pli).toBe(2);
    expect(s.jitterBufferMs).toBeCloseTo(20);
    expect(s.decodeMs).toBeCloseTo(4);
    expect(s.rttMs).toBeCloseTo(12);
    expect(s.transport).toBe('udp');
    expect(s.estimatedDelayMs).toBeCloseTo(6 + 20 + 4);
  });

  it('names the negotiated codec and the decoder', () => {
    const b = chrome(2000, 2);
    b.stats[0].codecId = 'C1';
    b.stats[0].decoderImplementation = 'libvpx';
    b.stats.push({ id: 'C1', type: 'codec', mimeType: 'video/VP8' });
    const s = computeStats(chrome(1000, 1), b);
    expect(s.codec).toBe('VP8');
    expect(s.decoder).toBe('libvpx');
    expect(computeStats(null, chrome(1000, 1)).codec).toBeNull();
  });

  it('uses the interval mean, not the lifetime mean, for the jitter buffer', () => {
    const a = chrome(1000, 1);
    const b = chrome(2000, 2);
    const vb = b.stats[0];
    vb.jitterBufferDelay = (a.stats[0].jitterBufferDelay as number) + 0.05 * 100; // 50 ms per frame now
    expect(computeStats(a, b).jitterBufferMs).toBeCloseTo(50);
  });

  it('first sample has no rates but still reports counters', () => {
    const s = computeStats(null, chrome(1000, 1));
    expect(s.kbps).toBeNull();
    expect(s.fps).toBe(29); // the browser's own figure
    expect(s.packetsLost).toBe(3);
    expect(s.jitterBufferMs).toBeCloseTo(20);
  });

  it('survives counter resets and a stalled stream', () => {
    const a = chrome(1000, 2);
    const b = chrome(2000, 1); // new connection: counters restarted
    expect(computeStats(a, b).kbps).toBeNull();
    const c = chrome(1000, 1);
    const d = chrome(2000, 1); // no new frames
    const s = computeStats(c, d);
    expect(s.fps).toBe(0);
    expect(s.kbps).toBe(0);
    expect(s.jitterBufferMs).toBeCloseTo(20);
  });

  it('finds the pair without selectedCandidatePairId (Firefox) and reports tcp', () => {
    const s = chrome(1000, 1);
    s.stats = s.stats.filter((x) => x.type !== 'transport');
    s.stats.find((x) => x.id === 'CP1')!.localCandidateId = 'L0';
    const r = computeStats(null, s);
    expect(r.rttMs).toBeCloseTo(12);
    expect(r.transport).toBe('tcp');
  });

  it('no video stream gives empty stats', () => {
    const r = computeStats(null, { t: 0, stats: [{ id: 'a', type: 'transport' }] });
    expect(r.width).toBeNull();
    expect(r.estimatedDelayMs).toBeNull();
  });
});
