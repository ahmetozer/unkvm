// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Ahmet OZER

// Dialling the device from outside (docs/remote.md, "Dialling"): a data-channel-only RTCPeerConnection
// with no ICE servers, the two negotiated channels, our own offer, and the device's answer written here
// from the stored record (its pinned DTLS fingerprint and its addresses). Every record candidate goes into
// the answer (public UDP first, TCP last), so ICE tries them all at once. The device never answers a dial
// it does not accept, so every failure looks the same: nothing opens before the timeout.

import { ApiClient } from './http';
import { ControlChannel } from './controlchannel';
import { MjpegChannel } from './mjpegchannel';
import { CameraChannel } from './camerachannel';
import { dialTime, type StoredRecord } from './record';
import { answerSdp, hmacSigner, offerParts, parseFingerprint, serverUfrag } from './wire';

export const DIAL_TIMEOUT_MS = 15_000;
/** ICE `disconnected` this long counts as lost (the device ends an idle tunnel after 15 s). */
export const DISCONNECTED_GRACE_MS = 8_000;

export type DialFailure = 'no-record' | 'no-webrtc' | 'timeout' | 'failed' | 'aborted';

export class DialError extends Error {
  constructor(
    readonly kind: DialFailure,
    message: string,
  ) {
    super(message);
    this.name = 'DialError';
  }
}

/** An open tunnel: HTTP over `api`, the control channel, and its end. */
export interface Tunnel {
  readonly api: ApiClient;
  readonly control: ControlChannel;
  /** MJPEG pictures (the "Lowest latency" mode). */
  readonly mjpeg: MjpegChannel;
  /** The page's camera towards the target (frames cut into chunks, docs/camera.md). */
  readonly camera: CameraChannel;
  readonly openedAt: number;
  /** ICE and both channels are still up. */
  alive(): boolean;
  /** Called once when the tunnel ends (closed here, ICE lost, channel closed). */
  onClose(cb: (why: string) => void): () => void;
  close(): void;
}

export interface DialOptions {
  timeoutMs?: number;
  signal?: AbortSignal;
  makePc?: (c: RTCConfiguration) => RTCPeerConnection;
  now?: () => number;
}

function waitOpen(dc: RTCDataChannel): Promise<void> {
  if (dc.readyState === 'open') return Promise.resolve();
  return new Promise((resolve, reject) => {
    dc.addEventListener('open', () => resolve(), { once: true });
    dc.addEventListener('close', () => reject(new DialError('failed', 'The connection closed while opening.')), { once: true });
  });
}

export async function dial(rec: StoredRecord, o: DialOptions = {}): Promise<Tunnel> {
  const now = o.now ?? Date.now;
  const makePc = o.makePc ?? (typeof RTCPeerConnection === 'function' ? (c: RTCConfiguration) => new RTCPeerConnection(c) : null);
  if (!makePc) throw new DialError('no-webrtc', 'This browser has no WebRTC.');
  if (!rec.candidates.length) throw new DialError('no-record', 'The saved record has no address of the device yet.');
  const pin = parseFingerprint(rec.fingerprint);
  if (!pin) throw new DialError('no-record', 'The saved record is damaged.');
  if (o.signal?.aborted) throw new DialError('aborted', 'Cancelled.');

  const pc = makePc({ iceServers: [] });
  let timer: ReturnType<typeof setTimeout> | undefined;
  let onAbort: (() => void) | undefined;
  try {
    const api = pc.createDataChannel('api', { negotiated: true, id: 1 });
    const control = pc.createDataChannel('control', { negotiated: true, id: 2 });
    // Ordered and reliable on this side (start, caps and acks keep their order); the device sends its
    // picture chunks unordered (docs/remote.md, "mjpeg channel"). Not waited for: an older device
    // without it still dials.
    const mjpeg = pc.createDataChannel('mjpeg', { negotiated: true, id: 3 });
    // The page's camera frames, ordered and reliable both ways; not waited for either.
    const camera = pc.createDataChannel('camera', { negotiated: true, id: 4 });
    api.binaryType = 'arraybuffer';
    control.binaryType = 'arraybuffer';
    mjpeg.binaryType = 'arraybuffer';
    camera.binaryType = 'arraybuffer';

    let fail!: (e: DialError) => void;
    const failed = new Promise<never>((_, reject) => (fail = reject));
    failed.catch(() => {});
    timer = setTimeout(
      () => fail(new DialError('timeout', 'The device did not answer. Its address may have changed, or the connection is blocked.')),
      o.timeoutMs ?? DIAL_TIMEOUT_MS,
    );
    if (o.signal) {
      onAbort = () => fail(new DialError('aborted', 'Cancelled.'));
      o.signal.addEventListener('abort', onAbort, { once: true });
    }
    pc.addEventListener('iceconnectionstatechange', () => {
      if (pc.iceConnectionState === 'failed') fail(new DialError('failed', 'No address of the device answered.'));
    });

    await pc.setLocalDescription(await pc.createOffer());
    const parts = offerParts(pc.localDescription?.sdp ?? '');
    if (!parts) throw new DialError('no-webrtc', 'This browser made an offer the device cannot use.');
    let ufrag: string;
    try {
      ufrag = await serverUfrag(hmacSigner(rec.gateKey), parts.fingerprint, dialTime(rec, now()), parts.ufrag);
    } catch (e) {
      throw new DialError('no-webrtc', `Cannot sign the dial: ${(e as Error).message}`);
    }
    await pc.setRemoteDescription({ type: 'answer', sdp: answerSdp(parts.mid, ufrag, pin, rec.candidates) });
    await Promise.race([Promise.all([waitOpen(api), waitOpen(control)]), failed]);
    return openTunnel(pc, api, control, mjpeg, camera, now());
  } catch (e) {
    try {
      pc.close();
    } catch {
      /* closed */
    }
    if (e instanceof DialError) throw e;
    throw new DialError('no-webrtc', (e as Error)?.message ?? String(e));
  } finally {
    clearTimeout(timer);
    if (onAbort) o.signal?.removeEventListener('abort', onAbort);
  }
}

function openTunnel(pc: RTCPeerConnection, apiDc: RTCDataChannel, controlDc: RTCDataChannel, mjpegDc: RTCDataChannel, cameraDc: RTCDataChannel, openedAt: number): Tunnel {
  const api = new ApiClient(apiDc);
  const control = new ControlChannel(controlDc);
  const mjpeg = new MjpegChannel(mjpegDc);
  const camera = new CameraChannel(cameraDc);
  const subs = new Set<(why: string) => void>();
  let ended: string | null = null;
  let grace: ReturnType<typeof setTimeout> | undefined;
  const end = (why: string) => {
    if (ended) return;
    ended = why;
    clearTimeout(grace);
    api.close(why);
    try {
      pc.close();
    } catch {
      /* closed */
    }
    for (const cb of [...subs]) cb(why);
    subs.clear();
  };
  pc.addEventListener('iceconnectionstatechange', () => {
    const s = pc.iceConnectionState;
    if (s === 'failed' || s === 'closed') end('The connection to the device was lost.');
    else if (s === 'disconnected') {
      clearTimeout(grace);
      grace = setTimeout(() => end('The connection to the device was lost.'), DISCONNECTED_GRACE_MS);
    } else clearTimeout(grace);
  });
  pc.addEventListener('connectionstatechange', () => {
    if (pc.connectionState === 'failed' || pc.connectionState === 'closed') end('The connection to the device was lost.');
  });
  apiDc.addEventListener('close', () => end('The device closed the connection.'));
  controlDc.addEventListener('close', () => end('The device closed the connection.'));
  return {
    api,
    control,
    mjpeg,
    camera,
    openedAt,
    alive: () => !ended && apiDc.readyState === 'open' && controlDc.readyState === 'open',
    onClose(cb) {
      if (ended) {
        cb(ended);
        return () => {};
      }
      subs.add(cb);
      return () => subs.delete(cb);
    },
    close: () => end('Closed.'),
  };
}
