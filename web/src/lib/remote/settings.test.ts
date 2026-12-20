// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Ahmet OZER

import { describe, expect, it, vi } from 'vitest';
import { render } from 'svelte/server';
import RemoteSection from '../../views/RemoteSection.svelte';
import { RECORD, STATUS, type Kv } from './record';
import { RESUME } from './resume';
import { enableExplanation, natView, parseSettings, persistNote, RemoteSwitch, TUNNEL_OFF_WARNING, type SwitchState } from './settings';
import type { RemoteInfo } from './keeper';

function memKv(): Kv & { m: Map<string, unknown> } {
  const m = new Map<string, unknown>();
  return {
    m,
    get: async <T,>(k: string) => m.get(k) as T | undefined,
    set: async (k, v) => void m.set(k, v),
    del: async (k) => void m.delete(k),
  };
}

const json = (status: number, body: unknown) => new Response(JSON.stringify(body), { status, headers: { 'content-type': 'application/json' } });

const S = (o: Record<string, unknown> = {}) => ({
  enabled: false,
  source: 'config',
  config_enabled: false,
  available: true,
  unavailable_reason: null,
  resume_days: 30,
  port_mapping: 'auto',
  stun: 'auto',
  nat_always_on: false,
  persisted: true,
  persist_reason: null,
  via_tunnel: false,
  tunnels: 0,
  ...o,
});

const GATE = btoa(String.fromCharCode(...new Uint8Array(32).fill(7)));
const RECORD_JSON = {
  version: 1,
  enabled: true,
  dtls_fingerprint: Array(32).fill('AB').join(':'),
  gate_key: GATE,
  udp_port: 8090,
  tcp_port: null,
  public_addresses: [],
  candidates: [{ protocol: 'udp', ip: '192.168.1.20', port: 8090, kind: 'local' }],
  server_time: 1_800_000_000,
  clock_synchronized: true,
};

/** A device: settings state, PUT handling, record and token routes; records every call. */
function device(init: Record<string, unknown>, put: (b: Record<string, unknown>, cur: Record<string, unknown>) => Response | null = () => null) {
  let cur = S(init);
  const calls: { method: string; path: string; body?: Record<string, unknown> }[] = [];
  const request = vi.fn(async (path: string, i?: RequestInit) => {
    const method = i?.method ?? 'GET';
    const body = i?.body ? (JSON.parse(String(i.body)) as Record<string, unknown>) : undefined;
    calls.push({ method, path, body });
    if (path === '/api/remote/settings' && method === 'GET') return json(200, cur);
    if (path === '/api/remote/settings' && method === 'PUT') {
      const r = put(body!, cur);
      if (r) return r;
      cur = { ...cur, ...body };
      return json(200, cur);
    }
    if (path === '/api/remote/endpoint') return json(200, RECORD_JSON);
    if (path === '/api/remote/resume-token') return json(200, { token: 'ukr1.X', id: '0123456789abcdef0123456789abcdef', expires: 1_900_000_000 });
    return new Response('', { status: 404 });
  });
  return { request, calls, puts: () => calls.filter((c) => c.method === 'PUT') };
}

describe('parse and words', () => {
  it('parses the settings document', () => {
    const s = parseSettings(S({ enabled: true, source: 'runtime', persisted: false, persist_reason: 'read_only', tunnels: 2 }))!;
    expect(s.enabled).toBe(true);
    expect(s.source).toBe('runtime');
    expect(s.persistReason).toBe('read_only');
    expect(s.tunnels).toBe(2);
    expect(parseSettings({})).toBeNull();
  });
  it('persistence note: read-only disk, a failed save, agreement with the config file', () => {
    const ro = parseSettings(S({ enabled: true, source: 'runtime', persisted: false, persist_reason: 'read_only' }))!;
    expect(persistNote(ro)).toBe('On until the device restarts. To keep it on after a restart, set [remote] enabled = true in the config file.');
    const off = parseSettings(S({ enabled: false, config_enabled: true, source: 'runtime', persisted: false, persist_reason: 'read_only' }))!;
    expect(persistNote(off)).toContain('[remote] enabled = false');
    const failed = parseSettings(S({ enabled: true, source: 'runtime', persisted: false, persist_reason: 'permission denied' }))!;
    expect(persistNote(failed)).toContain('could not be saved (permission denied)');
    expect(persistNote(parseSettings(S({ enabled: true, config_enabled: true }))!)).toBe('');
    // reopened later: still runtime, no persist fields from a change
    expect(persistNote(parseSettings(S({ enabled: true, source: 'runtime' }))!)).toContain('On until the device restarts.');
  });
  it('the explanation follows port mapping and STUN', () => {
    const e = enableExplanation({ portMapping: 'auto', stun: 'auto' });
    expect(e).toContain('ask the router to open a port');
    expect(e).toContain('STUN servers every 15 s');
    expect(e).toContain('protected by the password');
    const none = enableExplanation({ portMapping: 'off', stun: 'off' });
    expect(none).not.toContain('router to open');
    expect(none).not.toContain('STUN servers');
    expect(none).toContain('port forward');
  });
  it('NAT status lines', () => {
    const v = natView({ method: 'upnp', mappings: [{ proto: 'udp', external_port: 8090 }], stun: { seen: '203.0.113.7:51000' }, cgnat_suspected: true }, 'auto');
    expect(v.mapping).toBe('UPnP, external port 8090 (udp)');
    expect(v.publicAddress).toBe('203.0.113.7:51000');
    expect(v.cgnat).toBe(true);
    expect(natView({ method: null, mappings: [], stun: null }, 'auto').mapping).toBe('not mapped');
    expect(natView(null, 'off').mapping).toBe('off');
  });
});

describe('the switch', () => {
  it('turning on: the explanation first, the PUT only after the tap, then record and token are saved', async () => {
    const d = device({});
    const kv = memKv();
    const sw = new RemoteSwitch(d.request, kv, () => false, () => 1_800_000_000_000);
    await sw.load();
    sw.toggle();
    expect(sw.current.confirm).toBe('on');
    expect(d.puts()).toEqual([]);
    await sw.confirmed();
    expect(d.puts().map((c) => c.body)).toEqual([{ enabled: true }]);
    expect(sw.current.settings?.enabled).toBe(true);
    const paths = d.calls.map((c) => c.path);
    expect(paths.indexOf('/api/remote/endpoint')).toBeGreaterThan(paths.indexOf('/api/remote/settings'));
    expect(paths).toContain('/api/remote/resume-token');
    expect(kv.m.has(RECORD)).toBe(true);
    expect(kv.m.has(RESUME)).toBe(true);
  });
  it('cancel sends nothing', async () => {
    const d = device({});
    const sw = new RemoteSwitch(d.request, memKv(), () => false);
    await sw.load();
    sw.toggle();
    sw.cancel();
    expect(sw.current.confirm).toBeNull();
    await sw.confirmed();
    expect(d.puts()).toEqual([]);
  });
  it('409: the reason is shown, nothing saved', async () => {
    const d = device({}, () => json(409, { error: 'no TLS private key on disk', code: 'unavailable' }));
    const kv = memKv();
    const sw = new RemoteSwitch(d.request, kv, () => false);
    await sw.load();
    sw.toggle();
    await sw.confirmed();
    expect(sw.current.error).toBe('no TLS private key on disk');
    expect(sw.current.settings?.enabled).toBe(false);
    expect(kv.m.size).toBe(0);
  });
  it('off directly: no confirmation', async () => {
    const d = device({ enabled: true, config_enabled: true });
    const sw = new RemoteSwitch(d.request, memKv(), () => false);
    await sw.load();
    sw.toggle();
    expect(sw.current.confirm).toBeNull();
    await vi.waitFor(() => expect(sw.current.busy).toBe(false));
    expect(d.puts().map((c) => c.body)).toEqual([{ enabled: false }]);
  });
  it('off through the tunnel: the warning, then STATUS off is stored and the record kept', async () => {
    const d = device({ enabled: true, config_enabled: true, via_tunnel: true }, (b, cur) => json(200, { ...cur, ...b, closing_tunnel: true }));
    const kv = memKv();
    kv.m.set(RECORD, { savedAt: 1 });
    const sw = new RemoteSwitch(d.request, kv, () => true, () => 5000);
    await sw.load();
    sw.toggle();
    expect(sw.current.confirm).toBe('off');
    expect(d.puts()).toEqual([]);
    await sw.confirmed();
    expect(d.puts().map((c) => c.body)).toEqual([{ enabled: false }]);
    expect(sw.current.settings?.closingTunnel).toBe(true);
    expect(kv.m.get(STATUS)).toEqual({ enabled: false, reason: 'turned off in Settings', checkedAt: 5000 });
    expect(kv.m.get(RECORD)).toEqual({ savedAt: 1 });
  });
  it('a setting change is a PUT of that key only', async () => {
    const d = device({ enabled: true });
    const sw = new RemoteSwitch(d.request, memKv(), () => false);
    await sw.load();
    await sw.change({ resume_days: 7 });
    expect(d.puts().map((c) => c.body)).toEqual([{ resume_days: 7 }]);
    expect(sw.current.settings?.resumeDays).toBe(7);
  });
});

describe('Settings > Remote access switch (render)', () => {
  const info: RemoteInfo = { status: null, record: null, lastDial: null, remembered: null, note: '' };
  const sw = (o: Record<string, unknown>, p: Partial<SwitchState> = {}): SwitchState => {
    const settings = parseSettings(S(o));
    return { settings, confirm: null, busy: false, error: '', note: settings ? persistNote(settings) : '', ...p };
  };
  const html = (s: SwitchState, nat: Record<string, unknown> | null = null) => render(RemoteSection, { props: { info, onForget: () => {}, sw: s, nat } }).body;
  it('off', () => {
    const h = html(sw({}));
    expect(h).toContain('role="switch"');
    expect(h).toContain('aria-checked="false"');
    expect(h).not.toContain('data-testid="remote-status"');
  });
  it('on, read-only disk, with the status block and CGNAT warning', () => {
    const h = html(sw({ enabled: true, source: 'runtime', persisted: false, persist_reason: 'read_only', tunnels: 1 }), {
      method: 'nat-pmp',
      mappings: [{ proto: 'udp', external_port: 8090 }],
      stun: { seen: '203.0.113.7:8090' },
      cgnat_suspected: true,
    });
    expect(h).toContain('aria-checked="true"');
    expect(h).toContain('On until the device restarts. To keep it on after a restart, set [remote] enabled = true in the config file.');
    expect(h).toContain('NAT-PMP, external port 8090 (udp)');
    expect(h).toContain('203.0.113.7:8090');
    expect(h).toContain('1 connection');
    expect(h).toContain("Another router (often the provider's) is in front of yours. Outside connections come in on the public address shown, kept open by this device; whether the provider lets them in depends on the provider.");
    expect(h).toContain('address not saved');
  });
  it('unavailable: disabled switch and the reason', () => {
    const h = html(sw({ available: false, unavailable_reason: 'no WebRTC engine' }));
    expect(h).toContain('Cannot be turned on: no WebRTC engine.');
    expect(h).toMatch(/role="switch"[^>]*disabled/);
  });
  it('confirmations and errors', () => {
    expect(html(sw({}, { confirm: 'on' }))).toContain('ask the router to open a port');
    expect(html(sw({ enabled: true }, { confirm: 'off' }))).toContain(TUNNEL_OFF_WARNING);
    expect(html(sw({}, { error: 'no TLS private key on disk' }))).toMatch(/role="alert"[^>]*>no TLS private key on disk/);
  });
});
