// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Ahmet OZER

// A fake device for the dev server, to look at the UI without one: `UNKVM_MOCK=1 npm run dev`.
// Serves `/api/*` from memory with the shapes the real server sends (src/web, src/control, ...)
// and a minimal control WebSocket. `apply: 'serve'`: never part of `vite build`. No video: the
// WebRTC offer is refused, the page shows its video error under the toolbar.

import { createHash, randomBytes } from 'node:crypto';
import { readFileSync } from 'node:fs';
import type { IncomingMessage, ServerResponse } from 'node:http';
import type { Duplex } from 'node:stream';
import type { Plugin } from 'vite';

type Json = Record<string, unknown>;

const now = () => Date.now();
const unix = () => Math.floor(now() / 1000);
const jitter = (v: number, spread: number) => Math.round((v + (Math.random() * 2 - 1) * spread) * 10) / 10;

// ---- state ------------------------------------------------------------------------------------

const PRESETS = [
  { name: 'LAN', bitrate_kbps: 8000, fps_limit: 60 },
  { name: 'Wi-Fi', bitrate_kbps: 4000, fps_limit: 30 },
  { name: 'Mobile', bitrate_kbps: 1000, fps_limit: 15 },
  { name: 'Minimal', bitrate_kbps: 300, fps_limit: 10 },
];

const video = { bitrate_kbps: 4000, fps_limit: 30, gop: 60, auto: true };
let jpegDecoder: 'auto' | 'software' | 'hardware' = 'auto';
let encoder: 'auto' | 'hardware' | 'software' = 'auto';
const capture = {
  modes: [
    { width: 1920, height: 1080, fps: [30, 25, 20, 10, 5] },
    { width: 1600, height: 1200, fps: [30, 20, 10, 5] },
    { width: 1360, height: 768, fps: [30, 20, 10, 5] },
    { width: 1280, height: 1024, fps: [30, 20, 10, 5] },
    { width: 1280, height: 720, fps: [60, 50, 30, 20, 10, 5] },
    { width: 1024, height: 768, fps: [60, 50, 30, 20, 10, 5] },
    { width: 800, height: 600, fps: [60, 50, 30, 20, 10, 5] },
    { width: 640, height: 480, fps: [60, 50, 30, 20, 10, 5] },
  ],
  current: { width: 1920, height: 1080, fps: 30 } as { width: number; height: number; fps: number } | null,
  wanted: { width: 1920, height: 1080, fps: 30 },
  active: true,
  error: null as string | null,
};

/** `GET /api/settings`: what differs from the config file, `{key, saved, running}`. */
const unsaved = new Map<string, { saved: unknown; running: unknown }>([
  ['video.bitrate_kbps', { saved: 8000, running: 4000 }],
  ['hid.keep_awake.mode', { saved: 'off', running: 'on_stream' }],
  ['remote.resume_days', { saved: 30, running: 14 }],
]);
const touch = (key: string, saved: unknown, running: unknown) => {
  const was = unsaved.get(key)?.saved ?? saved;
  if (JSON.stringify(was) === JSON.stringify(running)) unsaved.delete(key);
  else unsaved.set(key, { saved: was, running });
};
const unsavedJson = () => ({ unsaved: [...unsaved].map(([key, v]) => ({ key, ...v })), read_only: false });

let pointer = {
  mode: 'default' as string,
  area: [0, 0, 100, 100] as number[],
  switchable: true,
  absolute: true,
  bars: 'auto' as string,
  // A mirrored iPad: the picture inside black bars of the 1920x1080 frame.
  content: { width: 1920, height: 1080, x: 175, y: 0, w: 1570, h: 1080 } as object | null,
};
let keepAwake = { mode: 'on_stream' as string, idle_secs: 120, radius: 3, period_ms: 2000, interval_ms: 100 };

const remote = { enabled: true, resume_days: 14, port_mapping: 'auto', stun: 'auto' };
const remoteFile = { enabled: true, resume_days: 30, port_mapping: 'auto', stun: 'auto' };

const DAY = 86400;
const media = {
  available: true,
  code: null,
  reason: null,
  read_only: false,
  max_size: 16_000_000_000,
  free: 21_437_000_000,
  total: 31_268_000_000,
  images: [
    { name: 'debian-12.8.0-amd64-netinst.iso', size: 659_554_304, mtime: unix() - 12 * DAY },
    { name: 'memtest86-usb.img', size: 536_870_912, mtime: unix() - 40 * DAY },
    { name: 'ubuntu-24.04.1-live-server-amd64.iso', size: 2_773_874_688, mtime: unix() - 3 * DAY - 5000 },
  ],
  partial: [] as { name: string; size: number; mtime: number }[],
  inserted: { name: 'debian-12.8.0-amd64-netinst.iso', mode: 'cd', external: false } as { name: string; mode: string; external: boolean } | null,
  uploading: [] as string[],
};

const mcp = {
  enabled: true,
  pairing: true,
  pending: [] as Json[],
  sessions: [
    {
      id: '6f1c2a9e',
      client: { name: 'claude-code', version: '2.1.4' },
      peer: '192.168.1.23',
      auth: 'pairing',
      token: null,
      scopes: ['view', 'control'],
      since_unix: unix() - 1900,
      idle_s: 14,
      expires_in_s: 5 * 3600,
    } as Json,
  ],
  suspended: ['nightly-ci'],
  tokens: ['nightly-ci', 'home-assistant'],
  log: [
    { at_ms: now() - 95_000, session: '6f1c2a9e', client: 'claude-code', tool: 'screenshot', ok: true, detail: '1920x1080 JPEG, 212 kB' },
    { at_ms: now() - 80_000, session: '6f1c2a9e', client: 'claude-code', tool: 'mouse_click', ok: true, detail: 'left at 812,433' },
    { at_ms: now() - 62_000, session: '6f1c2a9e', client: 'claude-code', tool: 'type_text', ok: true, detail: '23 characters' },
    { at_ms: now() - 41_000, session: '6f1c2a9e', client: 'claude-code', tool: 'media_insert', ok: false, detail: 'not allowed: scope "media" not granted' },
    { at_ms: now() - 12_000, session: '6f1c2a9e', client: 'claude-code', tool: 'screenshot', ok: true, detail: '1920x1080 JPEG, 198 kB' },
  ],
  ui_scheme: 'https',
  http_port: null,
};

// The real key table (index = wire id), so typing on the page counts keys.
let keymap: string[] = [];
try {
  const csv = readFileSync(new URL('../../src/hid/keymap.csv', import.meta.url), 'utf8');
  keymap = csv.split('\n').slice(1).map((l) => l.split(',')[0]).filter(Boolean);
} catch {
  /* no keymap: the page still loads */
}

const hex = (n: number) => randomBytes(n).toString('hex');
const fingerprint = Array.from(randomBytes(32), (b) => b.toString(16).toUpperCase().padStart(2, '0')).join(':');
const gateKey = randomBytes(32).toString('base64');

// ---- HTTP -------------------------------------------------------------------------------------

function send(res: ServerResponse, status: number, body: unknown, headers: Record<string, string> = {}): void {
  const b = body === undefined ? '' : JSON.stringify(body);
  res.writeHead(status, { 'Content-Type': 'application/json', 'Cache-Control': 'no-store', ...headers });
  res.end(b);
}

function readBody(req: IncomingMessage): Promise<string> {
  return new Promise((resolve) => {
    const chunks: Buffer[] = [];
    req.on('data', (c: Buffer) => chunks.push(c));
    req.on('end', () => resolve(Buffer.concat(chunks).toString('utf8')));
    req.on('error', () => resolve(''));
  });
}

async function readJson(req: IncomingMessage): Promise<Json> {
  try {
    const j = JSON.parse((await readBody(req)) || '{}');
    return j && typeof j === 'object' ? (j as Json) : {};
  } catch {
    return {};
  }
}

function settingsJson(): Json {
  return {
    ...video,
    presets: PRESETS,
    mjpeg: { available: true, reason: null, max_clients: 4 },
    capture,
    jpeg_decoder: jpegDecoder,
    encoder,
    encoder_unavailable: {},
  };
}

function statsJson(): Json {
  const fps = capture.current?.fps ?? 30;
  const outFps = video.fps_limit > 0 ? Math.min(fps, video.fps_limit) : fps;
  const kbps = Math.round(jitter(video.bitrate_kbps * 0.62, video.bitrate_kbps * 0.15));
  const vp8 = encoder === 'software';
  const w = capture.current?.width ?? 1920;
  const h = capture.current?.height ?? 1080;
  return {
    settings: video,
    capture,
    video: {
      jpeg_decoder: jpegDecoder === 'software' ? 'software, 4 threads' : 'hardware (/dev/video10)',
      jpeg_decoder_note: jpegDecoder === 'software' ? 'software chosen in the settings' : null,
      jpeg_decoder_choice: jpegDecoder,
      jpeg_decoder_failed: false,
      encoder: vp8 ? 'software (libvpx VP8), 4 threads' : 'hardware (/dev/video11)',
      encoder_choice: encoder,
      jpeg_decode_ms: jitter(4.2, 0.6),
      decoder_active: true,
      last_decode_age_ms: Math.round(Math.random() * 30),
      running: true,
      signal: 'ok',
      fps_in: jitter(fps, 0.3),
      fps_out: jitter(outFps, 0.4),
      bitrate_kbps: kbps,
      frames_in: Math.floor(now() / 1000) * fps % 10_000_000,
      frames_out: Math.floor(now() / 1000) * outFps % 10_000_000,
      dropped: 3,
      limited: 0,
      same_skipped: 1287,
      encode_ms_last: jitter(vp8 ? 21 : 9.3, 1.5),
      encode_ms_avg: jitter(vp8 ? 19.5 : 8.8, 0.8),
      encoder_active: true,
      last_encode_age_ms: Math.round(Math.random() * 30),
      capture_to_encoded_ms_median: jitter(vp8 ? 31 : 17.1, 1.2),
      capture_to_encoded_ms_max: jitter(vp8 ? 44 : 26, 3),
      last_error: null,
      encoder_error: null,
      encoder_failures: 0,
      encoder_retry_in_ms: null,
      encoder_note: null,
      h264_viewers: 1,
      mjpeg_viewers: 0,
      picture_unchanged_ms: 0,
      width: w,
      height: h,
      codec: vp8 ? 'vp8' : 'h264',
      level_idc: vp8 ? null : 40,
    },
    audio: { enabled: true, state: 'idle', device: 'hw:CARD=MS2109,DEV=0', card: 'MS2109', error: null, listeners: 0, kbps: 0, peak_dbfs: null, bitrate_kbps: 128 },
    webrtc: {
      udp_port: 8443,
      udp_addresses: ['192.168.1.50:8443'],
      tcp_port: 8443,
      max_sessions: 8,
      sessions: [
        {
          id: 'a41f09c2',
          client_id: null,
          state: 'connected',
          connected: true,
          waiting_keyframe: false,
          frames_sent: 51_204,
          frames_skipped: 12,
          keyframes_sent: 9,
          playing: true,
          first_picture_ms: 184,
          rtt_ms: jitter(3.4, 0.8),
          send_wait_ms: jitter(1.2, 0.5),
          candidate: { protocol: 'udp', network: 'local' },
        },
      ],
      keyframes_asked: 9,
      keyframe_requests_merged: 0,
      keyframe_requests_deferred: 0,
      tx_dropped: 0,
      bandwidth: {
        auto: video.auto,
        cap_kbps: video.bitrate_kbps,
        fps_limit: video.fps_limit,
        floor_kbps: 300,
        estimate_kbps: video.auto ? jitter(video.bitrate_kbps * 2.4, 400) : null,
        limiting_session: null,
        viewers: 1,
        effective_kbps: video.bitrate_kbps,
        effective_fps_limit: video.fps_limit,
        reason: 'cap',
        auto_changes: 0,
        overshoot: 1,
      },
      throttle_kbps: null,
      throttle_dropped: 0,
      tunnels: [],
    },
    mjpeg: { available: true, reason: null, max_clients: 4, clients: 0 },
    server: { version: '0.1.0', commit: 'devmock', config_read_only: false },
  };
}

function remoteJson(): Json {
  return {
    enabled: remote.enabled,
    source: remote.enabled !== remoteFile.enabled ? 'runtime' : 'config',
    config_enabled: remoteFile.enabled,
    available: true,
    unavailable_reason: null,
    resume_days: remote.resume_days,
    port_mapping: remote.port_mapping,
    stun: remote.stun,
    nat_always_on: false,
    persisted: JSON.stringify(remote) === JSON.stringify(remoteFile),
    via_tunnel: false,
    tunnels: 0,
  };
}

function natJson(): Json {
  const mapped = remote.port_mapping === 'auto';
  return {
    enabled: true,
    state: 'running',
    gateway: '192.168.1.1',
    gateway_found_by: 'route lookup toward the internet (table 200, eth0)',
    lan_ip: '192.168.1.50',
    mapping_state: mapped ? 'active' : 'off',
    method: mapped ? 'upnp' : null,
    mappings: mapped
      ? [
          { proto: 'udp', internal_port: 8443, external_port: 38443, lease_secs: 3600, permanent: false, expires_unix: unix() + 3100 },
          { proto: 'tcp', internal_port: 8443, external_port: 38443, lease_secs: 3600, permanent: false, expires_unix: unix() + 3100 },
        ]
      : [],
    router_ip: '203.0.113.47',
    stun: remote.stun === 'auto' ? { server: 'stun.l.google.com:19302', seen: '203.0.113.47:38443' } : null,
    stun_resolve: ['stun.l.google.com: 74.125.250.129 via system resolver'],
    stun_shared_socket: true,
    public_ip: '203.0.113.47',
    public_addrs: ['203.0.113.47:38443'],
    cgnat_suspected: false,
    note: null,
    last_error: null,
    address_changes: 1,
    mapping_losses: 0,
    last_renew_unix: unix() - 500,
    last_check_unix: unix() - 20,
    binding_made_before_mapping: false,
  };
}

function keepAwakeInfo(): Json {
  return {
    ...keepAwake,
    status: { mode: keepAwake.mode, active: false, by: 'local', supported: true, streaming: true },
  };
}

const VIDEO_KEYS: [string, string][] = [
  ['bitrate_kbps', 'video.bitrate_kbps'],
  ['fps_limit', 'video.fps_limit'],
  ['gop', 'video.gop'],
  ['auto', 'video.auto_bitrate'],
];

async function putVideo(req: IncomingMessage, res: ServerResponse): Promise<void> {
  const p = await readJson(req);
  const before = { ...video };
  if (typeof p.preset === 'string') {
    const pr = PRESETS.find((x) => x.name === p.preset);
    if (!pr) return send(res, 400, { error: `no preset named "${p.preset}"` });
    video.bitrate_kbps = pr.bitrate_kbps;
    video.fps_limit = pr.fps_limit;
  }
  if (typeof p.auto === 'boolean') video.auto = p.auto;
  if (typeof p.bitrate_kbps === 'number') {
    if (p.bitrate_kbps < 100 || p.bitrate_kbps > 20000) return send(res, 400, { error: 'bitrate_kbps must be 100 to 20000' });
    video.bitrate_kbps = p.bitrate_kbps;
  }
  if (typeof p.fps_limit === 'number') video.fps_limit = p.fps_limit;
  if (typeof p.gop === 'number') video.gop = p.gop;
  for (const [f, key] of VIDEO_KEYS) {
    const k = f as keyof typeof video;
    if (before[k] !== video[k]) touch(key, before[k], video[k]);
  }
  if (p.jpeg_decoder === 'auto' || p.jpeg_decoder === 'software' || p.jpeg_decoder === 'hardware') {
    if (p.jpeg_decoder !== jpegDecoder) touch('video.jpeg_decoder', jpegDecoder, p.jpeg_decoder);
    jpegDecoder = p.jpeg_decoder;
  }
  if (p.encoder === 'auto' || p.encoder === 'hardware' || p.encoder === 'software') {
    if (p.encoder !== encoder) touch('video.encoder', encoder, p.encoder);
    encoder = p.encoder;
  }
  const c = p.capture as { width?: number; height?: number; fps?: number } | undefined;
  if (c) {
    const size = capture.modes.find((m) => m.width === c.width && m.height === c.height);
    if (!size || !size.fps.includes(Number(c.fps))) return send(res, 400, { error: `the device does not offer MJPEG ${c.width}x${c.height}@${c.fps} (see capture.modes)` });
    const m = { width: size.width, height: size.height, fps: Number(c.fps) };
    touch('video.capture', `${capture.wanted.width}x${capture.wanted.height}@${capture.wanted.fps}`, `${m.width}x${m.height}@${m.fps}`);
    capture.wanted = m;
    capture.current = { ...m };
  }
  const r = settingsJson();
  if (c) r.capture_pending = false;
  send(res, 200, r);
}

async function route(req: IncomingMessage, res: ServerResponse): Promise<void> {
  const url = new URL(req.url ?? '/', 'http://x');
  const path = url.pathname;
  const m = req.method ?? 'GET';
  const is = (method: string, p: string) => m === method && path === p;

  if (is('GET', '/api/session')) return send(res, 200, { authenticated: true, refresh_s: 300 });
  if (is('GET', '/api/health')) return send(res, 200, { status: 'ok', version: '0.1.0' });
  if (is('POST', '/api/login') || is('POST', '/api/setup') || is('POST', '/api/logout')) return send(res, 200, { ok: true });
  if (is('GET', '/api/keymap')) return send(res, 200, { keys: keymap });

  // USB helper (docs/link.md): the health GET; the `helper` control message is sent below.
  if (is('GET', '/api/link'))
    return send(res, 200, {
      health: { temp_c: 41.3, throttled: '0x0', wifi_rssi_dbm: -50, wifi_power_save: false, uptime_s: 9 * 3600, load1: 0.16, mem_free_mb: 307, clock_synced: true, watchdog_releases: 1 },
    });

  // video
  if (is('GET', '/api/video/settings')) return send(res, 200, settingsJson());
  if (is('PUT', '/api/video/settings')) return putVideo(req, res);
  if (is('GET', '/api/video/stats')) return send(res, 200, statsJson());
  if (is('POST', '/api/webrtc/offer')) return send(res, 503, { error: 'No video: this is the dev mock (UNKVM_MOCK).' });
  if (path.startsWith('/api/webrtc/session/')) return send(res, 404, { error: 'no such session' });

  // save
  if (is('GET', '/api/settings')) return send(res, 200, unsavedJson());
  if (is('POST', '/api/settings/save')) {
    unsaved.clear();
    Object.assign(remoteFile, remote);
    return send(res, 200, unsavedJson());
  }

  // input
  if (is('GET', '/api/mock/digitizer')) return send(res, 200, digitizer);
  if (is('GET', '/api/hid/pointer')) return send(res, 200, pointer);
  if (is('PUT', '/api/hid/pointer')) {
    const p = await readJson(req);
    if (typeof p.mode === 'string') {
      if (p.mode !== pointer.mode) touch('hid.pointer', pointer.mode, p.mode);
      pointer = { ...pointer, mode: p.mode, absolute: p.mode !== 'relative' };
    }
    if (Array.isArray(p.area) && p.area.length === 4) {
      touch('hid.pointer_area', pointer.area, p.area);
      pointer = { ...pointer, area: p.area.map(Number) };
    }
    if (p.bars === 'auto' || p.bars === 'off') {
      if (p.bars !== pointer.bars) touch('hid.pointer_bars', pointer.bars, p.bars);
      pointer = { ...pointer, bars: p.bars };
    }
    broadcast({ type: 'pointer', ...pointer });
    return send(res, 200, pointer);
  }
  if (is('GET', '/api/hid/keep_awake')) return send(res, 200, keepAwakeInfo());
  if (is('PUT', '/api/hid/keep_awake')) {
    const p = await readJson(req);
    for (const k of ['mode', 'idle_secs', 'radius', 'period_ms', 'interval_ms'] as const) {
      if (p[k] !== undefined && p[k] !== keepAwake[k]) {
        touch(`hid.keep_awake.${k}`, keepAwake[k], p[k]);
        (keepAwake as Json)[k] = p[k];
      }
    }
    broadcast({ type: 'keep_awake', ...keepAwakeInfo() });
    return send(res, 200, keepAwakeInfo());
  }
  if (is('POST', '/api/hid/wake')) {
    return send(res, 200, {
      ok: true,
      code: 'sent',
      message: 'Sent and acknowledged by the MCU; the target is reading the keyboard and mouse',
      sent: { key_presses: 1, mouse_moves: 2 },
      acknowledged: true,
      keyboard_online: true,
      mouse_online: true,
    });
  }
  if (is('PUT', '/api/hid/digitizer')) {
    const mode = String((await readJson(req)).mode);
    if (!DIGITIZER_MODES.includes(mode)) return send(res, 400, { ok: false, code: 'bad_request', error: 'mode is off, pen, touch or pen+touch' });
    if (HID.digitizer_note) return send(res, 409, { ok: false, code: 'refused', error: HID.digitizer_note });
    if (digitizerSwitching) return send(res, 409, { ok: false, code: 'busy', error: 'Another switch is running' });
    // The target sees the device re-plug: keyboard and mouse drop for a moment.
    digitizerSwitching = true;
    const was = HID.digitizer_mode;
    Object.assign(HID, { keyboard_online: false, mouse_online: false, digitizer: null });
    broadcast({ type: 'hid', ...HID });
    await new Promise((r) => setTimeout(r, 2000));
    Object.assign(HID, { keyboard_online: true, mouse_online: true, digitizer: digitizerCaps(mode), digitizer_mode: mode });
    digitizerSwitching = false;
    touch('hid.otg.digitizer', was, mode);
    broadcast({ type: 'hid', ...HID });
    return send(res, 200, { ok: true, mode, by: 'local', message: `The target sees the digitizer as ${mode} now`, took_ms: 2000 });
  }
  if (is('POST', '/api/hid/reset')) {
    hidStats.resets++;
    return send(res, 200, { ok: true, by: 'local', took_ms: 1200, message: 'the keyboard and mouse were re-plugged' });
  }
  if (is('POST', '/api/hid/paste')) {
    await readBody(req);
    return send(res, 200, { ok: true });
  }
  if (is('POST', '/api/client-log')) {
    await readBody(req);
    return send(res, 204, undefined);
  }

  // sound, microphone, camera
  if (is('GET', '/api/audio')) return send(res, 200, (statsJson() as { audio: Json }).audio);
  if (is('GET', '/api/mic')) {
    return send(res, 200, {
      source: 'local',
      why: 'the USB gadget has a microphone function',
      ready: true,
      reason: null,
      holder: null,
      packets: 0,
      dropped: 0,
      drops: { no_destination: 0, link_backlog: 0, player_queue_full: 0 },
      playout: { state: 'idle', host_reading: true, latency_ms_p50: null, underruns: 0, concealed: 0, peak_dbfs: null },
    });
  }
  if (is('GET', '/api/camera')) {
    return send(res, 200, {
      source: 'local',
      why: 'the USB gadget has a camera function',
      ready: false,
      reason: 'the target has not opened the camera',
      holder: null,
      frames: 0,
      ignored: 0,
      dropped: 0,
      drops: { no_destination: 0, link_backlog: 0, invalid: 0, too_large: 0, wrong_size: 0 },
      link_backlog_bytes: null,
      host: { streaming: false, width: null, height: null, fps: null, frames_sent: 0, repeats: 0, placeholder: 0, latency_ms_p50: null, latency_ms_max: null, state: 'idle', error: null },
      sizes: [[640, 480], [1280, 720]],
      max_bytes: 1_000_000,
    });
  }

  // virtual media
  if (is('GET', '/api/media')) return send(res, 200, media);
  if (is('POST', '/api/media/insert')) {
    const p = await readJson(req);
    if (!media.images.some((i) => i.name === p.name)) return send(res, 404, { error: `no image named ${String(p.name)}` });
    media.inserted = { name: String(p.name), mode: p.mode === 'flash' ? 'flash' : 'cd', external: false };
    return send(res, 200, media);
  }
  if (is('POST', '/api/media/eject')) {
    media.inserted = null;
    return send(res, 200, media);
  }
  if (path.startsWith('/api/media/images/')) {
    const name = decodeURIComponent(path.slice('/api/media/images/'.length));
    const img = media.images.find((i) => i.name === name);
    if (m === 'HEAD') {
      if (!img) return send(res, 404, undefined);
      res.writeHead(200, { 'upload-offset': String(img.size), 'upload-complete': '1', 'upload-total': String(img.size) });
      return void res.end();
    }
    if (m === 'DELETE') {
      if (!img) return send(res, 404, { error: 'no such image' });
      if (media.inserted?.name === name) return send(res, 409, { error: 'the image is inserted; eject it first' });
      media.images = media.images.filter((i) => i.name !== name);
      return send(res, 200, { ok: true });
    }
    if (m === 'PUT') {
      let size = 0;
      req.on('data', (c: Buffer) => (size += c.length));
      await new Promise((r) => req.on('end', r));
      const total = Number(/\/(\d+)$/.exec(String(req.headers['content-range'] ?? ''))?.[1] ?? size);
      media.images = [...media.images.filter((i) => i.name !== name), { name, size: total, mtime: unix() }].sort((a, b) => a.name.localeCompare(b.name));
      media.free = Math.max(0, (media.free ?? 0) - total);
      return send(res, 201, { ok: true, complete: true });
    }
  }

  // AI access
  if (is('GET', '/api/mcp')) return send(res, 200, mcp);
  if (path.startsWith('/api/mcp/')) {
    const p = await readJson(req);
    const d = /^\/api\/mcp\/sessions\/([^/]+)\/disconnect$/.exec(path);
    if (d) mcp.sessions = mcp.sessions.filter((s) => s.id !== decodeURIComponent(d[1]));
    const t = /^\/api\/mcp\/tokens\/([^/]+)\/resume$/.exec(path);
    if (t) mcp.suspended = mcp.suspended.filter((s) => s !== decodeURIComponent(t[1]));
    if (path.endsWith('/pairing/approve') || path.endsWith('/pairing/deny')) mcp.pending = mcp.pending.filter((x) => x.code !== p.code);
    return send(res, 200, { ok: true });
  }

  // remote access, NAT, TLS
  if (is('GET', '/api/remote/settings')) return send(res, 200, remoteJson());
  if (is('PUT', '/api/remote/settings')) {
    const p = await readJson(req);
    const keys: [keyof typeof remote, string][] = [
      ['enabled', 'remote.enabled'],
      ['resume_days', 'remote.resume_days'],
      ['port_mapping', 'nat.port_mapping'],
      ['stun', 'nat.stun'],
    ];
    for (const [k, key] of keys) {
      if (p[k] !== undefined && p[k] !== remote[k]) {
        touch(key, remoteFile[k], p[k]);
        (remote as Json)[k] = p[k];
      }
    }
    return send(res, 200, remoteJson());
  }
  if (is('GET', '/api/remote/endpoint')) {
    if (!remote.enabled) return send(res, 200, { version: 1, enabled: false, reason: 'remote access is off' });
    return send(res, 200, {
      version: 1,
      enabled: true,
      reason: null,
      dtls_fingerprint: fingerprint,
      gate_key: gateKey,
      udp_port: 8443,
      tcp_port: 8443,
      public_addresses: [{ addr: '203.0.113.47:38443', protocol: 'udp', source: 'upnp' }],
      local_addresses: ['192.168.1.50'],
      candidates: [
        { protocol: 'udp', ip: '192.168.1.50', port: 8443, kind: 'host' },
        { protocol: 'udp', ip: '203.0.113.47', port: 38443, kind: 'public' },
      ],
      server_time: unix(),
      clock_synchronized: true,
      via_tunnel: false,
    });
  }
  if (is('POST', '/api/remote/resume-token')) return send(res, 200, { token: `mock.${hex(24)}`, id: hex(16), expires: unix() + remote.resume_days * DAY });
  if (is('POST', '/api/remote/resume')) return send(res, 200, { authenticated: true });
  if (is('POST', '/api/remote/revoke-resume')) return send(res, 200, { ok: true, revoked: 'all' });
  if (is('GET', '/api/nat/status')) return send(res, 200, natJson());
  if (is('GET', '/api/tls')) {
    return send(res, 200, {
      ca_present: true,
      ca_fingerprint: fingerprint,
      ca_not_after: '2036-12-20T10:00:00Z',
      leaf_present: true,
      leaf_not_after: '2027-12-20T10:00:00Z',
      days_left: 360,
      chains_to_ca: true,
      chain_error: null,
      names: ['unkvm.local', '192.168.1.50'],
      warning: null,
    });
  }

  send(res, 404, { error: `not in the dev mock: ${m} ${path}` });
}

// ---- control WebSocket ------------------------------------------------------------------------

const hidStats = {
  can_reset: true,
  events_sent: 1834,
  pings_sent: 7211,
  ok_replies: 9045,
  error_replies: 2,
  errors: { no_response: 1, bad_crc: 0, timeout: 1, crc_error: 0, unknown: 0, rebooted: 0, invalid: 0 },
  last_ok_age_ms: 40 as number | null,
  last_error: 'timeout' as string | null,
  last_error_age_ms: 3_600_000 as number | null,
  resets: 0,
  reset_levels: ['reset', 'replug'],
  reset_by: 'local',
};

const HID = {
  online: true,
  busy: false,
  keyboard_online: true,
  mouse_online: true,
  leds: { caps: false, num: true, scroll: false },
  mouse_absolute: true,
  keyboard_output: 'usb',
  mouse_output: 'usb',
  connected: true,
  mouse_switchable: true,
  digitizer: { pen: true, touch: true, contacts: 10 } as { pen: boolean; touch: boolean; contacts: number } | null,
  // Switchable at run time (docs/digitizer.md, "Changing the mode at run time"); PUT /api/hid/digitizer.
  digitizer_mode: 'pen+touch' as string,
  digitizer_note: null as string | null,
};
const DIGITIZER_MODES = ['off', 'pen', 'touch', 'pen+touch'];
let digitizerSwitching = false;
const digitizerCaps = (mode: string) =>
  mode === 'off' ? null : { pen: mode.includes('pen'), touch: mode.includes('touch'), contacts: mode.includes('touch') ? 10 : 0 };

interface Client {
  sock: Duplex;
  buf: Buffer;
  input: { keys: number; key_presses: number; moves: number; buttons: number; wheel: number; lastKey: number | null; lastInput: number | null };
  inputDirty: boolean;
}

const clients = new Set<Client>();

function frame(text: string, opcode = 0x1): Buffer {
  const p = Buffer.from(text, 'utf8');
  const n = p.length;
  const head = n < 126 ? Buffer.from([0x80 | opcode, n]) : n < 65536 ? Buffer.alloc(4) : Buffer.alloc(10);
  if (n >= 126 && n < 65536) {
    head[0] = 0x80 | opcode;
    head[1] = 126;
    head.writeUInt16BE(n, 2);
  } else if (n >= 65536) {
    head[0] = 0x80 | opcode;
    head[1] = 127;
    head.writeBigUInt64BE(BigInt(n), 2);
  }
  return Buffer.concat([head, p]);
}

function sendTo(c: Client, m: Json): void {
  if (!c.sock.destroyed) c.sock.write(frame(JSON.stringify(m)));
}

function broadcast(m: Json): void {
  for (const c of clients) sendTo(c, m);
}

const helperSince = Date.now() - 180_000;
function helperInfo(): Json {
  return {
    type: 'helper',
    connected: true,
    since_s: Math.round((Date.now() - helperSince) / 1000),
    rtt_ms_p50: 4.1,
    rtt_ms_p99: 256.9,
    reconnects: 4,
    usb_state: 'configured',
    functions: { offered: ['keyboard', 'pointer', 'microphone', 'camera'], used: ['keyboard', 'pointer', 'microphone', 'camera'] },
    version: '0.1.0',
    address: '192.168.1.21:45295',
    error: null,
    events_sent: 1284,
    events_merged: 37,
    events_dropped: 0,
  };
}

function inputStats(c: Client): Json {
  const i = c.input;
  return {
    type: 'input_stats',
    keys: i.keys,
    key_presses: i.key_presses,
    moves: i.moves,
    buttons: i.buttons,
    wheel: i.wheel,
    last_key_age_ms: i.lastKey === null ? null : now() - i.lastKey,
    last_input_age_ms: i.lastInput === null ? null : now() - i.lastInput,
  };
}

/** Pen and touch messages taken (docs/digitizer.md), shown by `GET /api/mock/digitizer`. */
const digitizer = { pen_messages: 0, pen_samples: 0, touch_frames: 0, last_pen: null as Json | null, last_touch: null as Json[] | null };

/** A type 8 or 9 message; false when it is malformed. */
function onDigitizer(d: Buffer): boolean {
  if (d[0] === 8) {
    const n = (d.length - 1) / 9;
    if (!Number.isInteger(n) || n < 1 || n > 32) return false;
    digitizer.pen_messages++;
    digitizer.pen_samples += n;
    const at = d.length - 9;
    digitizer.last_pen = {
      flags: d[at], x: d.readInt16BE(at + 1), y: d.readInt16BE(at + 3), pressure: d.readUInt16BE(at + 5),
      tilt_x: d.readInt8(at + 7), tilt_y: d.readInt8(at + 8),
    };
    return true;
  }
  const n = d[1];
  if (d.length < 2 || n > 10 || d.length !== 2 + 6 * n) return false;
  digitizer.touch_frames++;
  digitizer.last_touch = Array.from({ length: n }, (_, i) => {
    const at = 2 + 6 * i;
    return { id: d[at], tip: d[at + 1] & 1, x: d.readInt16BE(at + 2), y: d.readInt16BE(at + 4) };
  });
  return true;
}

/** One binary input message from the page (lib/control.ts `Msg`). */
function onInput(c: Client, d: Buffer): void {
  const i = c.input;
  const t = d[0];
  if (t === 7 && d.length === 9) {
    sendTo(c, { type: 'pong', t: Number(d.readBigUInt64BE(1)) });
    return;
  }
  if (t === 1) {
    i.keys++;
    if (d[2] === 1) i.key_presses++;
    i.lastKey = now();
  } else if (t === 2) i.buttons++;
  else if (t === 3 || t === 4) i.moves++;
  else if (t === 5) i.wheel++;
  else if (t === 8 || t === 9) {
    if (!onDigitizer(d)) return;
  } else if (t !== 6) return;
  i.lastInput = now();
  hidStats.events_sent++;
  hidStats.ok_replies++;
  c.inputDirty = true;
}

/** Client frames are masked; text, binary, ping and close are handled, the rest ignored. */
function onData(c: Client, chunk: Buffer): void {
  c.buf = Buffer.concat([c.buf, chunk]);
  for (;;) {
    const b = c.buf;
    if (b.length < 2) return;
    const op = b[0] & 0x0f;
    const masked = (b[1] & 0x80) !== 0;
    let len = b[1] & 0x7f;
    let at = 2;
    if (len === 126) {
      if (b.length < 4) return;
      len = b.readUInt16BE(2);
      at = 4;
    } else if (len === 127) {
      if (b.length < 10) return;
      len = Number(b.readBigUInt64BE(2));
      at = 10;
    }
    const key = masked ? b.subarray(at, at + 4) : null;
    if (masked) at += 4;
    if (b.length < at + len) return;
    const data = Buffer.from(b.subarray(at, at + len));
    if (key) for (let j = 0; j < data.length; j++) data[j] ^= key[j & 3];
    c.buf = b.subarray(at + len);
    if (op === 0x2) onInput(c, data);
    else if (op === 0x9) c.sock.write(Buffer.concat([Buffer.from([0x8a, data.length]), data.subarray(0, 125)]));
    else if (op === 0x8) {
      c.sock.end(Buffer.concat([Buffer.from([0x88, Math.min(data.length, 2)]), data.subarray(0, 2)]));
      return;
    }
  }
}

function upgrade(req: IncomingMessage, sock: Duplex): void {
  const key = req.headers['sec-websocket-key'];
  if (typeof key !== 'string') {
    sock.end('HTTP/1.1 400 Bad Request\r\n\r\n');
    return;
  }
  const accept = createHash('sha1').update(key + '258EAFA5-E914-47DA-95CA-C5AB0DC85B11').digest('base64');
  sock.write(`HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: ${accept}\r\n\r\n`);
  const c: Client = {
    sock,
    buf: Buffer.alloc(0),
    input: { keys: 0, key_presses: 0, moves: 0, buttons: 0, wheel: 0, lastKey: null, lastInput: null },
    inputDirty: false,
  };
  clients.add(c);
  sock.on('data', (d: Buffer) => onData(c, d));
  const gone = () => {
    clients.delete(c);
    broadcast({ type: 'clients', count: clients.size });
  };
  sock.on('close', gone);
  sock.on('error', () => sock.destroy());
  // What the real server sends on connect (src/control/mod.rs).
  sendTo(c, { type: 'hid', ...HID });
  sendTo(c, { type: 'hid_stats', ...hidStats });
  sendTo(c, { type: 'video', source: 'v4l2', signal: 'ok', width: capture.current?.width ?? 1920, height: capture.current?.height ?? 1080, still_s: 0 });
  broadcast({ type: 'clients', count: clients.size });
  sendTo(c, inputStats(c));
  sendTo(c, { type: 'pointer', ...pointer });
  sendTo(c, { type: 'keep_awake', ...keepAwakeInfo() });
  sendTo(c, helperInfo());
}

let timers: ReturnType<typeof setInterval>[] = [];

function startTimers(): void {
  // The MCU is polled; counters move every 2 s like the real `hid_stats`.
  timers.push(
    setInterval(() => {
      if (!clients.size) return;
      hidStats.pings_sent += 4;
      hidStats.ok_replies += 4;
      hidStats.last_ok_age_ms = Math.round(Math.random() * 250);
      if (hidStats.last_error_age_ms !== null) hidStats.last_error_age_ms += 2000;
      broadcast({ type: 'hid_stats', ...hidStats });
      broadcast({ type: 'keep_awake', ...keepAwakeInfo() });
    }, 2000),
    setInterval(() => {
      for (const c of clients) {
        if (c.inputDirty) {
          c.inputDirty = false;
          sendTo(c, inputStats(c));
        }
      }
    }, 500),
    setInterval(() => {
      broadcast({ type: 'hid', ...HID });
      broadcast(helperInfo());
      broadcast({ type: 'video', source: 'v4l2', signal: 'ok', width: capture.current?.width ?? 1920, height: capture.current?.height ?? 1080, still_s: 0 });
    }, 10_000),
  );
}

// ---- plugin -----------------------------------------------------------------------------------

export function devMockPlugin(): Plugin {
  return {
    name: 'unkvm-devmock',
    apply: 'serve',
    configureServer(server) {
      server.config.logger.info('  unkvm dev mock: /api is served from memory (UNKVM_MOCK), no device used');
      server.middlewares.use((req, res, next) => {
        if (!req.url || !(req.url === '/api' || req.url.startsWith('/api/'))) return next();
        route(req, res).catch((e: unknown) => send(res, 500, { error: String(e) }));
      });
      server.httpServer?.on('upgrade', (req: IncomingMessage, sock: Duplex) => {
        const path = (req.url ?? '').split('?')[0];
        if (path === '/api/control') upgrade(req, sock);
        else if (path.startsWith('/api/')) sock.end('HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n');
        // Anything else (Vite's HMR socket) is left alone.
      });
      if (!timers.length) startTimers();
      server.httpServer?.on('close', () => {
        timers.forEach(clearInterval);
        timers = [];
      });
    },
  };
}
