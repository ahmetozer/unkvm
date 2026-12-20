// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Ahmet OZER

// What the Settings panel shows about video processing, the server and the connection, read from
// `GET /api/video/stats` (and `GET /api/video/settings` for the JPEG decoder choice). Pure: every
// figure the server does not give is null and the panel leaves the line out.

export type JpegChoice = 'auto' | 'software' | 'hardware';
/** The video encoder setting: hardware H.264 or software VP8 ("auto": hardware when there is one). */
export type EncoderChoice = 'auto' | 'hardware' | 'software';
/** A video codec as the page names it. */
export type CodecName = 'H.264' | 'VP8';
export type Impl = 'hardware' | 'software' | null;

const num = (v: unknown): number | null => (typeof v === 'number' && Number.isFinite(v) ? v : null);
const str = (v: unknown): string | null => (typeof v === 'string' && v !== '' ? v : null);

/** "hardware (/dev/video10)" is hardware, "software, 3 threads" is software, anything else unknown. */
export function implOf(label: string | null): Impl {
  if (!label) return null;
  if (/^hardware/i.test(label)) return 'hardware';
  if (/^software/i.test(label)) return 'software';
  return null;
}

export function levelText(idc: number | null): string | null {
  if (idc === null || idc <= 0) return null;
  return `${Math.floor(idc / 10)}.${idc % 10}`;
}

export function parseChoice(v: unknown): JpegChoice | null {
  return v === 'auto' || v === 'software' || v === 'hardware' ? v : null;
}

export function parseEncoderChoice(v: unknown): EncoderChoice | null {
  return v === 'auto' || v === 'software' || v === 'hardware' ? v : null;
}

/** The server's "h264" / "vp8" or the browser's "H264" / "VP8" (codec mime subtype), else null. */
export function codecName(v: unknown): CodecName | null {
  if (typeof v !== 'string') return null;
  const c = v.toLowerCase();
  if (c === 'h264') return 'H.264';
  if (c === 'vp8') return 'VP8';
  return null;
}

/**
 * The codec this page receives: the browser's own (it changes at the first keyframe after an encoder
 * switch), else the server's from its latest keyframe.
 */
export function codecInUse(browser: string | null | undefined, server: unknown): CodecName | null {
  return codecName(browser) ?? codecName(server);
}

/** "H.264 encoder", "VP8 encoder", or "Video encoder" when the codec is not known. */
export function encoderTitle(codec: CodecName | null): string {
  return codec ? `${codec} encoder` : 'Video encoder';
}

export interface DecoderInfo {
  /** Null until the first MJPEG frame was decoded in this process. */
  label: string | null;
  impl: Impl;
  /** What the user asked for (the setting), null when the server does not say. */
  choice: JpegChoice | null;
  /** Why the hardware decoder is not in use (not chosen, not usable, or failed). */
  note: string | null;
  /** The hardware decoder failed in this process and software took over. */
  failed: boolean;
  decodeMs: number | null;
  /** JPEGs were decoded in the last few seconds. False in "Lowest latency" (passed through). */
  active: boolean;
  /** Milliseconds since the last decoded JPEG (as of the stats reply), null if never. */
  lastAgeMs: number | null;
}

export interface EncoderInfo {
  label: string | null;
  impl: Impl;
  /** The codec of the latest keyframe, null when the server does not say (yet). */
  codec: CodecName | null;
  /** What the user asked for (the setting), null when the server does not say. */
  choice: EncoderChoice | null;
  /** H.264 only. */
  level: string | null;
  encodeMs: number | null;
  error: string | null;
  retryInMs: number | null;
  failures: number;
  note: string | null;
  /** Frames were encoded in the last few seconds: the figures above are live. */
  active: boolean;
  /** Milliseconds since the last encoded frame (as of the stats reply), null if never. */
  lastAgeMs: number | null;
  /** Size of the last keyframe, shown with the level as "last" figures when not active. */
  size: string | null;
}

export interface CaptureFigures {
  width: number | null;
  height: number | null;
  /** Frame rate of the capture mode; falls back to the rate measured at the pipeline input. */
  fps: number | null;
  measured: boolean;
}

export interface ProcessingInfo {
  /** The server has a video pipeline (else every figure is missing). */
  present: boolean;
  /** The source is a capture device whose JPEGs get decoded (a decoder choice makes sense). */
  decodesJpeg: boolean;
  decoder: DecoderInfo;
  encoder: EncoderInfo;
  capture: CaptureFigures;
  running: boolean;
  /** Viewers by kind: H.264 (WebRTC) and "Lowest latency" (MJPEG), null when not reported. */
  h264Viewers: number | null;
  mjpegViewers: number | null;
}

// eslint-disable-next-line @typescript-eslint/no-explicit-any
export function processingFromStats(s: any, choice: JpegChoice | null = null, encoderChoice: EncoderChoice | null = null): ProcessingInfo {
  const v = s?.video ?? null;
  const decLabel = str(v?.jpeg_decoder);
  const decNote = str(v?.jpeg_decoder_note);
  const impl = implOf(decLabel);
  const failed = v?.jpeg_decoder_failed === true || (v?.jpeg_decoder_failed === undefined && /failed/i.test(decNote ?? ''));
  const encLabel = str(v?.encoder);
  const cap = s?.capture?.current ?? s?.capture?.wanted ?? null;
  const w = num(cap?.width) ?? num(v?.width);
  const h = num(cap?.height) ?? num(v?.height);
  const modeFps = num(cap?.fps);
  const running = v?.running === true;
  const h264Viewers = num(v?.h264_viewers);
  const mjpegViewers = num(v?.mjpeg_viewers);
  // An older server does not say what is active: then "running with a viewer that is not MJPEG only".
  const encActive = typeof v?.encoder_active === 'boolean' ? v.encoder_active : running && (h264Viewers ?? 1) > 0;
  const decActive = typeof v?.decoder_active === 'boolean' ? v.decoder_active : running && decLabel !== null && (h264Viewers ?? 1) > 0;
  const codec = codecName(v?.codec);
  const kw = num(v?.width);
  const kh = num(v?.height);
  return {
    present: v !== null,
    decodesJpeg: s?.capture != null || decLabel !== null,
    decoder: {
      label: decLabel,
      impl,
      choice: choice ?? parseChoice(v?.jpeg_decoder_choice),
      note: decNote,
      failed,
      decodeMs: num(v?.jpeg_decode_ms),
      active: decActive,
      lastAgeMs: num(v?.last_decode_age_ms),
    },
    encoder: {
      label: encLabel,
      impl: implOf(encLabel),
      codec,
      choice: encoderChoice ?? parseEncoderChoice(v?.encoder_choice),
      level: codec === 'VP8' ? null : levelText(num(v?.level_idc)),
      encodeMs: encActive ? num(v?.encode_ms_avg) : (num(v?.encode_ms_last) ?? num(v?.encode_ms_avg)),
      error: str(v?.encoder_error),
      retryInMs: num(v?.encoder_retry_in_ms),
      failures: num(v?.encoder_failures) ?? 0,
      note: str(v?.encoder_note),
      active: encActive,
      lastAgeMs: num(v?.last_encode_age_ms),
      size: kw && kh ? `${kw}×${kh}` : null,
    },
    capture: {
      width: w,
      height: h,
      fps: modeFps ?? (running ? num(v?.fps_in) : null),
      measured: modeFps === null,
    },
    running,
    h264Viewers,
    mjpegViewers,
  };
}

/** Why the encoder or decoder is idle, in the words of the Settings panel. */
export function idleReason(info: ProcessingInfo, what: 'encoder' | 'decoder'): string {
  const h264 = info.h264Viewers ?? 0;
  const lan = (info.mjpegViewers ?? 0) > 0 && h264 === 0;
  const noViewer = !lan && h264 === 0 && (info.mjpegViewers ?? 0) === 0;
  if (what === 'decoder') {
    if (lan) return 'Not decoding — JPEG frames are passed through';
    if (noViewer) return 'Not decoding — no viewer';
    return 'Not decoding — no JPEG frames arrive';
  }
  if (lan) return 'Idle — not used in Lowest latency mode';
  if (noViewer) return 'Idle — no viewer';
  return 'Idle — no frames are being encoded';
}

export interface ServerInfo {
  version: string | null;
  commit: string | null;
  /** True: the config disk is read-only (settings are not kept). Null: unknown. */
  configReadOnly: boolean | null;
}

// eslint-disable-next-line @typescript-eslint/no-explicit-any
export function serverFromStats(s: any): ServerInfo {
  const x = s?.server;
  return {
    version: str(x?.version),
    commit: str(x?.commit),
    configReadOnly: typeof x?.config_read_only === 'boolean' ? x.config_read_only : null,
  };
}

export interface LinkInfo {
  protocol: 'udp' | 'tcp' | null;
  network: 'local' | 'external' | null;
  rttMs: number | null;
}

/** This page's WebRTC session in the server's list: by client id, or the only one there is. */
// eslint-disable-next-line @typescript-eslint/no-explicit-any
export function ownSession(s: any, clientId: string | null): any | null {
  const list: any[] = Array.isArray(s?.webrtc?.sessions) ? s.webrtc.sessions : [];
  const mine = clientId ? list.find((x) => x?.client_id === clientId) : undefined;
  return mine ?? (list.length === 1 ? list[0] : null);
}

// eslint-disable-next-line @typescript-eslint/no-explicit-any
export function linkFromStats(s: any, clientId: string | null): LinkInfo {
  const x = ownSession(s, clientId);
  const c = x?.candidate;
  return {
    protocol: c?.protocol === 'udp' || c?.protocol === 'tcp' ? c.protocol : null,
    network: c?.network === 'local' || c?.network === 'external' ? c.network : null,
    rttMs: num(x?.rtt_ms),
  };
}

export const CHOICES: { value: JpegChoice; label: string }[] = [
  { value: 'auto', label: 'Auto' },
  { value: 'software', label: 'Software' },
  { value: 'hardware', label: 'Hardware' },
];

export const ENCODER_CHOICES: { value: EncoderChoice; label: string }[] = [
  { value: 'auto', label: 'Auto' },
  { value: 'hardware', label: 'Hardware (H.264)' },
  { value: 'software', label: 'Software (VP8)' },
];

export const ENCODER_HELP =
  'Hardware encodes H.264 on the video chip and uses little CPU; Software encodes VP8 on the CPU. Auto picks hardware when the device has a hardware encoder. The change applies at once: the picture continues in the new codec from its next keyframe.';

/** `encoder_unavailable` of the settings reply: why a choice cannot be made here, by choice. */
export function encoderUnavailable(v: unknown): Partial<Record<EncoderChoice, string>> {
  const out: Partial<Record<EncoderChoice, string>> = {};
  if (v && typeof v === 'object') {
    for (const [k, why] of Object.entries(v)) {
      const c = parseEncoderChoice(k);
      if (c && typeof why === 'string') out[c] = why;
    }
  }
  return out;
}

export const CHOICE_HELP =
  'Hardware uses little CPU but slightly softens fine detail; Software is exact but uses more CPU. Auto picks hardware when the GPU has enough memory.';

export function retryText(ms: number | null): string {
  if (ms === null) return '';
  return ms >= 1000 ? `retrying in ${Math.round(ms / 1000)} s` : 'retrying now';
}
