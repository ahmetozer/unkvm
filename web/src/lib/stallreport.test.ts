// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Ahmet OZER

import { describe, expect, it } from 'vitest';
import { stallReport } from './stats';

// Shaped like Safari's getStats() on a connection that receives packets but decodes nothing.
const stats = [
  { id: 'T1', type: 'transport', selectedCandidatePairId: 'CP1' },
  { id: 'CP1', type: 'candidate-pair', localCandidateId: 'L1', remoteCandidateId: 'R1', currentRoundTripTime: 0.072, state: 'succeeded', nominated: true },
  { id: 'L1', type: 'local-candidate', protocol: 'udp', candidateType: 'host', address: '192.168.1.20', port: 51000 },
  { id: 'R1', type: 'remote-candidate', protocol: 'udp', candidateType: 'host', address: '192.168.1.30', port: 8090 },
  { id: 'C1', type: 'codec', mimeType: 'video/H264', sdpFmtpLine: 'level-asymmetry-allowed=1;packetization-mode=1;profile-level-id=42e01f' },
  {
    id: 'IN1', type: 'inbound-rtp', kind: 'video', codecId: 'C1', packetsReceived: 812, packetsLost: 3, bytesReceived: 431200,
    framesReceived: 11, framesDecoded: 0, keyFramesDecoded: 0, framesDropped: 0, pliCount: 4, firCount: 0, nackCount: 2,
    decoderImplementation: 'VideoToolbox', jitterBufferDelay: 0, jitterBufferEmittedCount: 0,
  },
];
const video = { readyState: 0, paused: false, networkState: 2, videoWidth: 0, videoHeight: 0, muted: true, error: null };

describe('stallReport', () => {
  it('carries the counters that tell where the picture got stuck', () => {
    const r = stallReport('no picture 4 s after connect', stats, video, 'visible');
    expect(r).toContain('no picture 4 s after connect');
    expect(r).toContain('inbound packets 812 lost 3 bytes 431200');
    expect(r).toContain('frames received 11 decoded 0 key 0 dropped 0');
    expect(r).toContain('PLI 4 FIR 0 NACK 2');
    expect(r).toContain('decoder VideoToolbox');
    expect(r).toContain('codec H264 42e01f');
    expect(r).toContain('pair udp host -> host, rtt 72 ms');
    expect(r).toContain('video readyState 0 networkState 2 paused false muted true size 0x0 error -');
    expect(r).toContain('page visible');
    expect(r).toContain('size -x-');
    expect(r.length).toBeLessThan(1000);
  });

  it('contains no addresses or ports', () => {
    const r = stallReport('x', stats, video, 'visible');
    expect(r).not.toMatch(/192\.168|10\.2\.10|51000|8090/);
  });

  it('says what is missing', () => {
    expect(stallReport('x', null, null, 'hidden')).toBe('x; no stats; page hidden');
    const r = stallReport('x', stats.filter((s) => s.type !== 'inbound-rtp'), null, 'visible');
    expect(r).toContain('no inbound video stream');
    expect(stallReport('x', [stats[5]], null, 'visible')).toContain('no selected candidate pair');
  });
});
