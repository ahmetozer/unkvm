// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Ahmet OZER

// AI access over MCP (docs/mcp.md): pairing requests waiting for approval, the AI sessions
// connected, the recent tool calls. The DOM parts are views/McpNotice.svelte (main screen) and
// views/McpSection.svelte (Settings).

export type McpScope = 'view' | 'control' | 'media';
export const SCOPES: { id: McpScope; title: string; detail: string }[] = [
  { id: 'view', title: 'See the screen', detail: 'screenshots and status' },
  { id: 'control', title: 'Keyboard and mouse', detail: 'type, press keys, click' },
  { id: 'media', title: 'Virtual media', detail: 'insert and eject images' },
];

export interface McpClient {
  name: string;
  version: string;
}

export interface McpPending {
  code: string;
  client: McpClient;
  peer: string | null;
  created_unix: number;
  expires_in_s: number;
}

export interface McpSession {
  id: string;
  client: McpClient;
  peer: string | null;
  auth: 'token' | 'pairing' | 'none';
  token: string | null;
  scopes: McpScope[];
  since_unix: number;
  idle_s: number;
  /** Pairing: seconds left; null until restart (or not paired). */
  expires_in_s: number | null;
}

export interface McpLogEntry {
  at_ms: number;
  session: string;
  client: string;
  tool: string;
  ok: boolean;
  detail: string;
}

export interface McpState {
  enabled: boolean;
  pairing?: boolean;
  pending?: McpPending[];
  sessions?: McpSession[];
  suspended?: string[];
  tokens?: string[];
  log?: McpLogEntry[];
  ui_scheme?: string;
  http_port?: number | null;
}

type Req = (input: string, init?: RequestInit) => Promise<Response>;
const json = { 'Content-Type': 'application/json' };

async function errorOf(r: Response): Promise<string> {
  const j = (await r.json().catch(() => ({}))) as { error?: string };
  return j.error ?? `Error ${r.status}`;
}

export async function fetchMcp(req: Req): Promise<McpState> {
  const r = await req('/api/mcp', { credentials: 'same-origin', cache: 'no-store' });
  if (!r.ok) throw new Error(await errorOf(r));
  return (await r.json()) as McpState;
}

async function post(req: Req, url: string, body: unknown): Promise<void> {
  const r = await req(url, { method: 'POST', credentials: 'same-origin', headers: json, body: JSON.stringify(body ?? {}) });
  if (!r.ok) throw new Error(await errorOf(r));
}

/** Approve a pairing request; `durationS` null: until the device restarts. */
export const approvePairing = (req: Req, code: string, scopes: McpScope[], durationS: number | null) =>
  post(req, '/api/mcp/pairing/approve', { code, scopes, duration_s: durationS });
export const denyPairing = (req: Req, code: string) => post(req, '/api/mcp/pairing/deny', { code });
export const disconnectSession = (req: Req, id: string) => post(req, `/api/mcp/sessions/${encodeURIComponent(id)}/disconnect`, {});
export const resumeToken = (req: Req, name: string) => post(req, `/api/mcp/tokens/${encodeURIComponent(name)}/resume`, {});

/** How long an approval lasts. */
export const DURATIONS: { s: number | null; text: string }[] = [
  { s: 3600, text: '1 hour' },
  { s: 8 * 3600, text: '8 hours' },
  { s: 24 * 3600, text: '1 day' },
  { s: null, text: 'Until restart' },
];

/** The sessions that may use tools. */
export function authorised(st: McpState | null): McpSession[] {
  return (st?.sessions ?? []).filter((s) => s.auth !== 'none');
}

/** The client's name for people: the name it gave, else "AI client". */
export function clientName(c: McpClient | null | undefined): string {
  return c?.name?.trim() || 'AI client';
}

/** The main screen's indicator: "AI connected (claude-code)", "2 AI clients connected", or null. */
export function aiIndicator(st: McpState | null): string | null {
  const a = authorised(st);
  if (a.length === 0) return null;
  if (a.length === 1) return `AI connected (${clientName(a[0].client)})`;
  return `${a.length} AI clients connected`;
}

/** Seconds as "4 min", "2 h 5 min", "3 d". */
export function durationText(s: number): string {
  if (s < 60) return `${Math.max(0, Math.round(s))} s`;
  const m = Math.floor(s / 60);
  if (m < 60) return `${m} min`;
  const h = Math.floor(m / 60);
  if (h < 48) return m % 60 ? `${h} h ${m % 60} min` : `${h} h`;
  return `${Math.floor(h / 24)} d`;
}

/** How a session got its access, in words. */
export function accessText(s: McpSession): string {
  if (s.auth === 'token') return `token "${s.token ?? '?'}"`;
  if (s.auth === 'pairing') return s.expires_in_s === null ? 'paired until restart' : `paired, ${durationText(s.expires_in_s)} left`;
  return 'waiting for approval';
}

export function scopesText(scopes: McpScope[]): string {
  if (scopes.length === 0) return 'nothing';
  return scopes.map((s) => SCOPES.find((x) => x.id === s)?.title.toLowerCase() ?? s).join(', ');
}

/** Unix ms as a local time of day: "14:05:09". */
export function timeText(ms: number): string {
  const d = new Date(ms);
  const p = (x: number) => String(x).padStart(2, '0');
  return `${p(d.getHours())}:${p(d.getMinutes())}:${p(d.getSeconds())}`;
}

/** The address a client on this network uses: `/mcp` beside the page, or the plain-HTTP port. */
export function endpoints(st: McpState | null, loc: { protocol: string; hostname: string; port: string }): string[] {
  if (!st?.enabled) return [];
  const host = loc.hostname.includes(':') ? `[${loc.hostname}]` : loc.hostname;
  const out = [`${loc.protocol}//${host}${loc.port ? `:${loc.port}` : ''}/mcp`];
  if (st.http_port) out.push(`http://${host}:${st.http_port}/mcp`);
  return out;
}
