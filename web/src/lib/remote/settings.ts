// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Ahmet OZER

// Settings > Remote access: the run-time switch (`GET/PUT /api/remote/settings`, docs/remote.md "Turning it
// on"), its confirmations, what is said about saving it, and the status block fed by `GET /api/nat/status`.
// Pure apart from the injected request() and key-value store, so it is tested without a page.

import { writable, type Readable } from 'svelte/store';
import { STATUS, type Kv, type ServerStatus } from './record';
import { readInfo, refreshRecord } from './keeper';
import { obtainToken } from './resume';

type Req = (path: string, init?: RequestInit) => Promise<Response>;

export type Mode = 'auto' | 'off';

export interface RemoteSettings {
  enabled: boolean;
  source: 'config' | 'runtime';
  configEnabled: boolean;
  available: boolean;
  unavailableReason: string | null;
  resumeDays: number;
  portMapping: Mode;
  stun: Mode;
  natAlwaysOn: boolean;
  persisted: boolean;
  persistReason: string | null;
  viaTunnel: boolean;
  tunnels: number;
  closingTunnel: boolean;
}

export interface SettingsPatch {
  enabled?: boolean;
  resume_days?: number;
  port_mapping?: Mode;
  stun?: Mode;
}

const mode = (v: unknown): Mode => (v === 'off' ? 'off' : 'auto');

export function parseSettings(j: Record<string, unknown> | null): RemoteSettings | null {
  if (!j || typeof j.enabled !== 'boolean') return null;
  const enabled = j.enabled;
  const configEnabled = typeof j.config_enabled === 'boolean' ? j.config_enabled : enabled;
  return {
    enabled,
    source: j.source === 'runtime' ? 'runtime' : 'config',
    configEnabled,
    available: j.available !== false,
    unavailableReason: typeof j.unavailable_reason === 'string' ? j.unavailable_reason : null,
    resumeDays: Number.isFinite(Number(j.resume_days)) ? Number(j.resume_days) : 30,
    portMapping: mode(j.port_mapping),
    stun: mode(j.stun),
    natAlwaysOn: j.nat_always_on === true,
    persisted: j.persisted !== false,
    persistReason: typeof j.persist_reason === 'string' ? j.persist_reason : null,
    viaTunnel: j.via_tunnel === true,
    tunnels: Number(j.tunnels) || 0,
    closingTunnel: j.closing_tunnel === true,
  };
}

export type PutResult = { ok: true; settings: RemoteSettings } | { ok: false; status: number; error: string };

async function body(r: Response): Promise<Record<string, unknown> | null> {
  return (await r.json().catch(() => null)) as Record<string, unknown> | null;
}

export async function fetchSettings(request: Req): Promise<RemoteSettings | null> {
  try {
    const r = await request('/api/remote/settings', { credentials: 'same-origin', cache: 'no-store' });
    return r.ok ? parseSettings(await body(r)) : null;
  } catch {
    return null;
  }
}

export async function putSettings(request: Req, patch: SettingsPatch): Promise<PutResult> {
  let r: Response;
  try {
    r = await request('/api/remote/settings', {
      method: 'PUT',
      credentials: 'same-origin',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify(patch),
    });
  } catch {
    return { ok: false, status: 0, error: 'Cannot reach the device.' };
  }
  const j = await body(r);
  if (r.ok) {
    const s = parseSettings(j);
    return s ? { ok: true, settings: s } : { ok: false, status: r.status, error: 'The device sent an answer this page cannot use.' };
  }
  const err = typeof j?.error === 'string' && j.error ? j.error : `The device refused (HTTP ${r.status}).`;
  return { ok: false, status: r.status, error: err };
}

/** What is said about keeping the setting after a restart; "" when the config file agrees. */
export function persistNote(s: RemoteSettings): string {
  if (s.enabled === s.configEnabled) return '';
  const hint = `To keep it ${s.enabled ? 'on' : 'off'} after a restart, set [remote] enabled = ${s.enabled} in the config file.`;
  const lead = s.enabled ? 'On until the device restarts.' : 'Off until the device restarts.';
  if (!s.persisted && s.persistReason && s.persistReason !== 'read_only') {
    return `${lead} It could not be saved (${s.persistReason}). ${hint}`;
  }
  return `${lead} ${hint}`;
}

/** The one-time explanation before turning it on. */
export function enableExplanation(s: Pick<RemoteSettings, 'portMapping' | 'stun'>): string {
  const parts: string[] = [];
  if (s.portMapping === 'auto') parts.push('ask the router to open a port');
  if (s.stun === 'auto') parts.push('contact public STUN servers every 15 s to learn its internet address');
  parts.push('accept connections from the internet, protected by the password');
  const list = parts.length > 1 ? `${parts.slice(0, -1).join(', ')}, and ${parts[parts.length - 1]}` : parts[0];
  const manual = s.portMapping === 'off' && s.stun === 'off' ? ' With port mapping and STUN off, outside connections need a port forward on the router.' : '';
  return `With remote access on, the device will ${list}.${manual}`;
}

export const TUNNEL_OFF_WARNING =
  'You are connected from outside. Turning remote access off disconnects you, and it can only be turned on again from the home network or VPN.';

/** The NAT status block's lines. */
export interface NatView {
  mapping: string;
  publicAddress: string;
  cgnat: boolean;
}

export const CGNAT_WARNING =
  "Another router (often the provider's) is in front of yours. Outside connections come in on the public address shown, kept open by this device; whether the provider lets them in depends on the provider.";

export function natView(n: Record<string, unknown> | null, portMapping: Mode): NatView {
  const maps = Array.isArray(n?.mappings) ? (n!.mappings as Record<string, unknown>[]) : [];
  const names: Record<string, string> = { upnp: 'UPnP', 'nat-pmp': 'NAT-PMP', pcp: 'PCP' };
  const method = typeof n?.method === 'string' ? (names[n.method] ?? n.method) : null;
  let mapping: string;
  if (portMapping === 'off') mapping = 'off';
  else if (maps.length && method) mapping = `${method}, external port ${maps.map((m) => `${String(m.external_port)} (${String(m.proto)})`).join(', ')}`;
  else mapping = 'not mapped';
  const stun = n?.stun as { seen?: unknown } | null | undefined;
  const publicAddress = typeof stun?.seen === 'string' ? stun.seen : 'not known yet';
  return { mapping, publicAddress, cgnat: n?.cgnat_suspected === true };
}

export async function fetchNat(request: Req): Promise<Record<string, unknown> | null> {
  try {
    const r = await request('/api/nat/status', { credentials: 'same-origin', cache: 'no-store' });
    return r.ok ? await body(r) : null;
  } catch {
    return null;
  }
}

/** What the switch shows and asks. */
export interface SwitchState {
  settings: RemoteSettings | null;
  /** A confirmation waits for a tap: the explanation (on) or the tunnel warning (off). */
  confirm: 'on' | 'off' | null;
  busy: boolean;
  error: string;
  /** Saved-or-not note after a change. */
  note: string;
}

/**
 * The switch's behaviour: turning on asks once (the explanation) and then saves what a dial needs (record,
 * remembered login); turning off from outside warns first, then marks the device off in this browser
 * (the saved address is kept, the tunnel closes by itself).
 */
export class RemoteSwitch {
  private s = writable<SwitchState>({ settings: null, confirm: null, busy: false, error: '', note: '' });
  readonly state: Readable<SwitchState> = { subscribe: this.s.subscribe };
  private cur: SwitchState = { settings: null, confirm: null, busy: false, error: '', note: '' };

  constructor(
    private request: Req,
    private kv: Kv,
    private tunnelled: () => boolean,
    private now: () => number = Date.now,
  ) {}

  get current(): SwitchState {
    return this.cur;
  }

  private set(p: Partial<SwitchState>): void {
    this.cur = { ...this.cur, ...p };
    this.s.set(this.cur);
  }

  async load(): Promise<void> {
    const st = await fetchSettings(this.request);
    if (st) this.set({ settings: st, note: persistNote(st) });
  }

  /** A tap on the switch. */
  toggle(): void {
    const st = this.cur.settings;
    if (!st || this.cur.busy) return;
    this.set({ error: '' });
    if (!st.enabled) {
      this.set({ confirm: 'on' });
    } else if (this.tunnelled()) {
      this.set({ confirm: 'off' });
    } else {
      void this.apply(false);
    }
  }

  cancel(): void {
    this.set({ confirm: null });
  }

  /** The confirmation tap. */
  async confirmed(): Promise<void> {
    const c = this.cur.confirm;
    if (!c) return;
    this.set({ confirm: null });
    await this.apply(c === 'on');
  }

  async change(patch: Omit<SettingsPatch, 'enabled'>): Promise<void> {
    this.set({ busy: true, error: '' });
    const r = await putSettings(this.request, patch);
    if (r.ok) this.set({ settings: r.settings, busy: false, note: persistNote(r.settings) });
    else this.set({ busy: false, error: r.error });
  }

  private async apply(on: boolean): Promise<void> {
    this.set({ busy: true, error: '' });
    const r = await putSettings(this.request, { enabled: on });
    if (!r.ok) {
      this.set({ busy: false, error: r.error });
      return;
    }
    this.set({ settings: r.settings, note: persistNote(r.settings) });
    if (on) {
      // Save what a dial from outside needs now, not only at the next login.
      await refreshRecord(this.kv, this.request, this.now);
      await obtainToken(this.kv, this.request, this.now);
    } else {
      // Keep the saved address (the same device can be turned on again); remember that it is off, so a
      // failed dial says why.
      await this.kv
        .set(STATUS, { enabled: false, reason: 'turned off in Settings', checkedAt: this.now() } satisfies ServerStatus)
        .catch(() => {});
    }
    await readInfo(this.kv).catch(() => {});
    this.set({ busy: false });
  }
}
