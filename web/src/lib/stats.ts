// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Ahmet OZER

// Turns two RTCPeerConnection.getStats() samples into the numbers the overlay shows.
// Pure functions; the tests feed them recorded samples.

type Stat = { id: string; type: string; [k: string]: unknown };

export interface Sample {
  /** Milliseconds, any monotonic clock. */
  t: number;
  stats: Stat[];
}

export interface VideoStats {
  width: number | null;
  height: number | null;
  fps: number | null;
  kbps: number | null;
  packetsLost: number | null;
  nack: number | null;
  pli: number | null;
  /** Mean time a frame waited in the jitter buffer, ms. */
  jitterBufferMs: number | null;
  decodeMs: number | null;
  rttMs: number | null;
  transport: 'udp' | 'tcp' | null;
  /** The negotiated video codec ("H264", "VP8") and the browser's decoder, when reported. */
  codec: string | null;
  decoder: string | null;
  /** rtt/2 + jitter buffer + decode. An estimate, not a measurement. */
  estimatedDelayMs: number | null;
}

export const emptyStats: VideoStats = {
  width: null, height: null, fps: null, kbps: null, packetsLost: null, nack: null,
  pli: null, jitterBufferMs: null, decodeMs: null, rttMs: null, transport: null,
  codec: null, decoder: null, estimatedDelayMs: null,
};

export function sampleOf(report: RTCStatsReport, t: number): Sample {
  return { t, stats: Array.from(report.values()) as Stat[] };
}

const num = (v: unknown): number | null => (typeof v === 'number' && Number.isFinite(v) ? v : null);

function inbound(s: Sample): Stat | undefined {
  return s.stats.find((x) => x.type === 'inbound-rtp' && (x.kind ?? x.mediaType) === 'video');
}

function selectedPair(s: Sample): Stat | undefined {
  const byId = new Map(s.stats.map((x) => [x.id, x]));
  const transport = s.stats.find((x) => x.type === 'transport' && typeof x.selectedCandidatePairId === 'string');
  if (transport) {
    const p = byId.get(transport.selectedCandidatePairId as string);
    if (p) return p;
  }
  // Firefox has no selectedCandidatePairId: use the flagged or nominated succeeded pair.
  const pairs = s.stats.filter((x) => x.type === 'candidate-pair');
  return (
    pairs.find((p) => p.selected === true) ??
    pairs.find((p) => p.nominated === true && p.state === 'succeeded') ??
    pairs.find((p) => p.state === 'succeeded')
  );
}

/** Rate of a cumulative counter between two samples, per second. */
function rate(prev: Stat | undefined, cur: Stat, key: string, dt: number): number | null {
  const a = num(prev?.[key]);
  const b = num(cur[key]);
  if (a === null || b === null || dt <= 0 || b < a) return null;
  return ((b - a) / dt) * 1000;
}

/** Mean of `sumKey / countKey` over the interval, in ms (inputs are in seconds). */
function meanMs(prev: Stat | undefined, cur: Stat, sumKey: string, countKey: string): number | null {
  const s1 = num(cur[sumKey]);
  const c1 = num(cur[countKey]);
  if (s1 === null || c1 === null) return null;
  const s0 = num(prev?.[sumKey]) ?? 0;
  const c0 = num(prev?.[countKey]) ?? 0;
  // With no new frames in the interval fall back to the lifetime mean.
  const [ds, dc] = c1 > c0 ? [s1 - s0, c1 - c0] : [s1, c1];
  return dc > 0 ? (ds / dc) * 1000 : null;
}

export function computeStats(prev: Sample | null, cur: Sample): VideoStats {
  const v1 = inbound(cur);
  if (!v1) return { ...emptyStats };
  const v0 = prev ? inbound(prev) : undefined;
  const dt = prev ? cur.t - prev.t : 0;

  const bytesRate = rate(v0, v1, 'bytesReceived', dt);
  const decoded = rate(v0, v1, 'framesDecoded', dt);
  const jitterBufferMs = meanMs(v0, v1, 'jitterBufferDelay', 'jitterBufferEmittedCount');
  const decodeMs = meanMs(v0, v1, 'totalDecodeTime', 'framesDecoded');

  const pair = selectedPair(cur);
  const rtt = num(pair?.currentRoundTripTime);
  const rttMs = rtt === null ? null : rtt * 1000;
  let transport: VideoStats['transport'] = null;
  if (pair) {
    const local = cur.stats.find((x) => x.id === pair.localCandidateId);
    const proto = String(local?.protocol ?? '').toLowerCase();
    transport = proto === 'udp' ? 'udp' : proto === 'tcp' ? 'tcp' : null;
  }

  const mime = cur.stats.find((x) => x.id === v1.codecId)?.mimeType;
  const codec = typeof mime === 'string' && mime ? mime.replace(/^video\//i, '') : null;
  const decoder = typeof v1.decoderImplementation === 'string' && v1.decoderImplementation ? v1.decoderImplementation : null;

  const estimatedDelayMs =
    rttMs !== null && jitterBufferMs !== null ? rttMs / 2 + jitterBufferMs + (decodeMs ?? 0) : null;

  return {
    width: num(v1.frameWidth),
    height: num(v1.frameHeight),
    // Prefer the measured rate; framesPerSecond is the browser's own (Chrome, Safari).
    fps: decoded ?? num(v1.framesPerSecond),
    kbps: bytesRate === null ? null : (bytesRate * 8) / 1000,
    packetsLost: num(v1.packetsLost),
    nack: num(v1.nackCount),
    pli: num(v1.pliCount),
    jitterBufferMs,
    decodeMs,
    rttMs,
    transport,
    codec,
    decoder,
    estimatedDelayMs,
  };
}

/** What the stall report reads from the <video> element. */
export interface VideoElementLike {
  readyState: number;
  paused: boolean;
  networkState: number;
  videoWidth: number;
  videoHeight: number;
  muted: boolean;
  error: { code: number } | null;
}

/**
 * One line for the device log when the page is connected but shows no picture: the browser's
 * inbound video counters, the selected candidate pair's types (never addresses), and the
 * <video> element's state. Nothing private: no addresses, no picture, nothing typed.
 */
export function stallReport(step: string, stats: Stat[] | null, video: VideoElementLike | null, visibility: string): string {
  const parts = [step];
  const s: Sample | null = stats ? { t: 0, stats } : null;
  const v = s ? inbound(s) : undefined;
  const f = (x: unknown) => {
    const n = num(x);
    return n === null ? '-' : String(Math.round(n));
  };
  if (!s) {
    parts.push('no stats');
  } else if (!v) {
    parts.push('no inbound video stream in the stats');
  } else {
    const codec = s.stats.find((x) => x.id === v.codecId);
    const plid = /profile-level-id=([0-9a-f]{6})/i.exec(String(codec?.sdpFmtpLine ?? ''))?.[1] ?? '';
    const jb = meanMs(undefined, v, 'jitterBufferDelay', 'jitterBufferEmittedCount');
    const dec = typeof v.decoderImplementation === 'string' ? v.decoderImplementation.slice(0, 40) : '-';
    parts.push(
      `inbound packets ${f(v.packetsReceived)} lost ${f(v.packetsLost)} bytes ${f(v.bytesReceived)}, ` +
        `frames received ${f(v.framesReceived)} decoded ${f(v.framesDecoded)} key ${f(v.keyFramesDecoded)} dropped ${f(v.framesDropped)}, ` +
        `PLI ${f(v.pliCount)} FIR ${f(v.firCount)} NACK ${f(v.nackCount)}, size ${f(v.frameWidth)}x${f(v.frameHeight)}, ` +
        `decoder ${dec}, jitter buffer ${jb === null ? '-' : `${Math.round(jb)} ms`}, ` +
        `codec ${String(codec?.mimeType ?? '-').replace(/^video\//, '')}${plid ? ` ${plid.toLowerCase()}` : ''}`,
    );
  }
  const pair = s ? selectedPair(s) : undefined;
  if (pair) {
    const local = s!.stats.find((x) => x.id === pair.localCandidateId);
    const remote = s!.stats.find((x) => x.id === pair.remoteCandidateId);
    const rtt = num(pair.currentRoundTripTime);
    parts.push(
      `pair ${String(local?.protocol ?? '-')} ${String(local?.candidateType ?? '-')} -> ${String(remote?.candidateType ?? '-')}` +
        `${local?.relayProtocol ? ` relay ${String(local.relayProtocol)}` : ''}, rtt ${rtt === null ? '-' : `${Math.round(rtt * 1000)} ms`}`,
    );
  } else if (s) {
    parts.push('no selected candidate pair');
  }
  if (video) {
    parts.push(
      `video readyState ${video.readyState} networkState ${video.networkState} paused ${video.paused} muted ${video.muted} ` +
        `size ${video.videoWidth}x${video.videoHeight} error ${video.error ? video.error.code : '-'}`,
    );
  }
  parts.push(`page ${visibility}`);
  return parts.join('; ');
}
