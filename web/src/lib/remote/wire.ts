// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Ahmet OZER

// Remote dial-in, the bytes on the wire (docs/remote.md, "Dialling"): the server ufrag that carries the
// browser's certificate fingerprint, the dial time and the gate tag, and the server's SDP answer the page
// writes itself from the endpoint record. Pure; pinned against the server by src/remote/vectors.json.

export const PREFIX = 'uk1+';
export const UFRAG_LEN = 79;
export const TAG_LEN = 16;
const LABEL = 'unkvm dial v1';
export const MAX_MESSAGE_SIZE = 65536;

const B64 = 'ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/';

/** Standard base64, without `=` padding unless `pad`. */
export function b64(data: Uint8Array, pad = false): string {
  let s = '';
  for (let i = 0; i < data.length; i += 3) {
    const n = (data[i] << 16) | ((data[i + 1] ?? 0) << 8) | (data[i + 2] ?? 0);
    const k = Math.min(3, data.length - i); // bytes in this group: k + 1 characters
    for (let j = 0; j < 4; j++) {
      if (j <= k) s += B64[(n >> (18 - 6 * j)) & 63];
      else if (pad) s += '=';
    }
  }
  return s;
}

/** Standard base64 with or without padding; null for anything else. */
export function b64decode(s: string): Uint8Array | null {
  const t = s.replace(/=+$/, '');
  if (t.length % 4 === 1 || /[^A-Za-z0-9+/]/.test(t)) return null;
  const out: number[] = [];
  for (let i = 0; i < t.length; i += 4) {
    const c = t.slice(i, i + 4);
    let n = 0;
    for (let j = 0; j < c.length; j++) n |= B64.indexOf(c[j]) << (18 - 6 * j);
    for (let j = 0; j < c.length - 1; j++) out.push((n >> (16 - 8 * j)) & 255);
  }
  return new Uint8Array(out);
}

export const hex = (b: Uint8Array): string => Array.from(b, (x) => x.toString(16).padStart(2, '0')).join('');

/** "AB:CD:..." (32 pairs, any case) to bytes; null when it is not one. */
export function parseFingerprint(s: string): Uint8Array | null {
  const parts = s.trim().split(':');
  if (parts.length !== 32 || parts.some((p) => !/^[0-9a-fA-F]{2}$/.test(p))) return null;
  return new Uint8Array(parts.map((p) => parseInt(p, 16)));
}

/** Bytes to "AB:CD:...", the form the server writes. */
export const fingerprintText = (fp: Uint8Array): string =>
  Array.from(fp, (x) => x.toString(16).toUpperCase().padStart(2, '0')).join(':');

/** What the dial needs from the browser's own offer. */
export interface OfferParts {
  ufrag: string;
  fingerprint: Uint8Array;
  mid: string;
}

/** Reads the first ice-ufrag and sha-256 fingerprint and the application section's mid; null if one is missing. */
export function offerParts(sdp: string): OfferParts | null {
  const lines = sdp.split(/\r?\n/);
  const first = (p: string) => lines.find((l) => l.startsWith(p))?.slice(p.length).trim();
  const ufrag = first('a=ice-ufrag:');
  const fpText = lines.find((l) => l.toLowerCase().startsWith('a=fingerprint:sha-256 '))?.slice('a=fingerprint:sha-256 '.length);
  let mid: string | undefined;
  let inApp = false;
  for (const l of lines) {
    if (l.startsWith('m=')) inApp = l.startsWith('m=application');
    else if (inApp && l.startsWith('a=mid:')) {
      mid = l.slice(6).trim();
      break;
    }
  }
  const fingerprint = fpText ? parseFingerprint(fpText) : null;
  if (!ufrag || !fingerprint || mid === undefined) return null;
  return { ufrag, fingerprint, mid };
}

/** M = "unkvm dial v1" || 0x00 || fingerprint (32) || t (u32 big-endian) || browser ufrag (UTF-8). */
export function dialMessage(fingerprint: Uint8Array, t: number, browserUfrag: string): Uint8Array {
  const label = new TextEncoder().encode(LABEL);
  const uf = new TextEncoder().encode(browserUfrag);
  const m = new Uint8Array(label.length + 1 + 32 + 4 + uf.length);
  m.set(label, 0);
  m[label.length] = 0;
  m.set(fingerprint, label.length + 1);
  new DataView(m.buffer).setUint32(label.length + 33, t >>> 0);
  m.set(uf, label.length + 37);
  return m;
}

/** HMAC-SHA256 with the gate key over `m`; the first 16 bytes are the tag. */
export type Signer = (m: Uint8Array) => Promise<Uint8Array>;

export function hmacSigner(key: CryptoKey): Signer {
  return async (m) => new Uint8Array(await crypto.subtle.sign('HMAC', key, m as Uint8Array<ArrayBuffer>));
}

/** Imports the 32-byte gate key as a non-extractable HMAC-SHA256 key (it can sign, never be read back). */
export function importGateKey(raw: Uint8Array): Promise<CryptoKey> {
  return crypto.subtle.importKey('raw', raw as Uint8Array<ArrayBuffer>, { name: 'HMAC', hash: 'SHA-256' }, false, ['sign']);
}

/** "uk1+" B64(fingerprint) "+" hex8(t) "+" B64(tag): 79 ICE characters. */
export async function serverUfrag(sign: Signer, fingerprint: Uint8Array, t: number, browserUfrag: string): Promise<string> {
  const tag = (await sign(dialMessage(fingerprint, t, browserUfrag))).subarray(0, TAG_LEN);
  return `${PREFIX}${b64(fingerprint)}+${(t >>> 0).toString(16).padStart(8, '0')}+${b64(tag)}`;
}

export interface Candidate {
  protocol: 'udp' | 'tcp';
  ip: string;
  port: number;
  kind?: string;
}

/** The server's answer (docs/remote.md step 7; `src/remote/sdp.rs` `server_answer` is the reference). */
export function answerSdp(mid: string, ufrag: string, dtlsFingerprint: Uint8Array, cands: Candidate[]): string {
  const l = [
    'v=0',
    'o=- 0 0 IN IP4 0.0.0.0',
    's=-',
    't=0 0',
    `a=group:BUNDLE ${mid}`,
    'a=ice-lite',
    'm=application 9 UDP/DTLS/SCTP webrtc-datachannel',
    'c=IN IP4 0.0.0.0',
    `a=mid:${mid}`,
    `a=ice-ufrag:${ufrag}`,
    `a=ice-pwd:${ufrag}`,
    `a=fingerprint:sha-256 ${fingerprintText(dtlsFingerprint)}`,
    'a=setup:passive',
    'a=sctp-port:5000',
    `a=max-message-size:${MAX_MESSAGE_SIZE}`,
  ];
  cands.forEach((c, i) => {
    const pref = (65535 - i) << 8;
    if (c.protocol === 'udp') l.push(`a=candidate:${i + 1} 1 udp ${((126 << 24) | pref | 255) >>> 0} ${c.ip} ${c.port} typ host`);
    else l.push(`a=candidate:${i + 1} 1 tcp ${((90 << 24) | pref | 255) >>> 0} ${c.ip} ${c.port} typ host tcptype passive`);
  });
  l.push('a=end-of-candidates');
  return l.join('\r\n') + '\r\n';
}
