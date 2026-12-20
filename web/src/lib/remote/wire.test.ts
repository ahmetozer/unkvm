// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Ahmet OZER

import { describe, expect, it } from 'vitest';
import { readFileSync } from 'node:fs';
import { answerSdp, b64, b64decode, dialMessage, fingerprintText, hex, hmacSigner, importGateKey, offerParts, parseFingerprint, serverUfrag, UFRAG_LEN, type Candidate } from './wire';

// The same file the server's test (src/remote/vectors.rs) checks: both sides build these bytes.
const V = JSON.parse(readFileSync(new URL('../../../../src/remote/vectors.json', import.meta.url), 'utf8')) as {
  dials: { gate_key: string; browser_fingerprint: string; t: number; browser_ufrag: string; tag_hex: string; server_ufrag: string }[];
  answer: { mid: string; server_ufrag_index: number; dtls_fingerprint: string; candidates: Candidate[]; sdp: string };
};

describe('vectors shared with the server', () => {
  it('tag and server ufrag', async () => {
    for (const d of V.dials) {
      const key = await importGateKey(b64decode(d.gate_key)!);
      const fp = parseFingerprint(d.browser_fingerprint)!;
      const tag = (await hmacSigner(key)(dialMessage(fp, d.t, d.browser_ufrag))).subarray(0, 16);
      expect(hex(tag)).toBe(d.tag_hex);
      const u = await serverUfrag(hmacSigner(key), fp, d.t, d.browser_ufrag);
      expect(u).toBe(d.server_ufrag);
      expect(u.length).toBe(UFRAG_LEN);
      expect(u).toMatch(/^[A-Za-z0-9+/]+$/); // ICE characters only
      expect(u[47]).toBe('+');
      expect(u[56]).toBe('+');
    }
  });

  it('the answer, byte for byte', () => {
    const a = V.answer;
    const sdp = answerSdp(a.mid, V.dials[a.server_ufrag_index].server_ufrag, parseFingerprint(a.dtls_fingerprint)!, a.candidates);
    expect(sdp).toBe(a.sdp);
    expect(sdp.endsWith('\r\n')).toBe(true);
    expect(sdp).not.toMatch(/[^\r]\n/);
  });
});

describe('pieces', () => {
  it('base64 without padding, and back', () => {
    for (let n = 0; n < 40; n++) {
      const b = new Uint8Array(n).map((_, i) => (i * 37 + n) & 255);
      expect(b64decode(b64(b))).toEqual(b);
      expect(b64(b, true)).toBe(Buffer.from(b).toString('base64'));
      expect(b64(b)).toBe(Buffer.from(b).toString('base64').replace(/=+$/, ''));
    }
    expect(b64(new Uint8Array(32)).length).toBe(43);
    expect(b64(new Uint8Array(16)).length).toBe(22);
    expect(b64decode('a$b=')).toBeNull();
  });

  it('fingerprints in any case, refused when not 32 pairs', () => {
    const t = Array.from({ length: 32 }, (_, i) => i.toString(16).padStart(2, '0')).join(':');
    expect(fingerprintText(parseFingerprint(t)!)).toBe(t.toUpperCase());
    expect(parseFingerprint('AB:CD')).toBeNull();
    expect(parseFingerprint(t + ':00')).toBeNull();
    expect(parseFingerprint(t.replace('00', 'zz'))).toBeNull();
  });

  it('the dial message layout', () => {
    const m = dialMessage(new Uint8Array(32).fill(1), 0x01020304, 'abcd');
    expect(new TextDecoder().decode(m.subarray(0, 13))).toBe('unkvm dial v1');
    expect(m[13]).toBe(0);
    expect(Array.from(m.subarray(46, 50))).toEqual([1, 2, 3, 4]);
    expect(new TextDecoder().decode(m.subarray(50))).toBe('abcd');
    expect(m.length).toBe(54);
  });

  it('reads what it needs from a browser offer', () => {
    const offer = [
      'v=0',
      'o=- 4611731400430051336 2 IN IP4 127.0.0.1',
      's=-',
      't=0 0',
      'a=group:BUNDLE 0',
      'a=extmap-allow-mixed',
      'a=msid-semantic: WMS',
      'm=application 9 UDP/DTLS/SCTP webrtc-datachannel',
      'c=IN IP4 0.0.0.0',
      'a=ice-ufrag:Xk9/',
      'a=ice-pwd:9IUk4a8Vfk8BEBNSzBoaRY+0',
      'a=ice-options:trickle',
      'a=fingerprint:sha-256 0a:0B:0c:0D:0e:0F:10:11:12:13:14:15:16:17:18:19:1A:1B:1C:1D:1E:1F:20:21:22:23:24:25:26:27:28:29',
      'a=setup:actpass',
      'a=mid:0',
      'a=sctp-port:5000',
      'a=max-message-size:262144',
      '',
    ].join('\r\n');
    const p = offerParts(offer)!;
    expect(p.ufrag).toBe('Xk9/');
    expect(p.mid).toBe('0');
    expect(p.fingerprint[0]).toBe(10);
    expect(p.fingerprint[31]).toBe(0x29);
    expect(offerParts(offer.replace('a=mid:0', ''))).toBeNull();
    expect(offerParts(offer.replace(/a=fingerprint.*\r\n/, ''))).toBeNull();
  });

  it('candidate priorities: earlier first, TCP below UDP', () => {
    const s = answerSdp('x', 'u'.repeat(79), new Uint8Array(32), [
      { protocol: 'udp', ip: '1.2.3.4', port: 1 },
      { protocol: 'tcp', ip: '1.2.3.4', port: 2 },
    ]);
    expect(s).toContain('a=candidate:1 1 udp 2130706431 1.2.3.4 1 typ host\r\n');
    expect(s).toContain('a=candidate:2 1 tcp 1526726399 1.2.3.4 2 typ host tcptype passive\r\n');
    expect(s).toContain('a=group:BUNDLE x\r\n');
    expect(s).toContain('a=ice-lite\r\n');
  });
});
