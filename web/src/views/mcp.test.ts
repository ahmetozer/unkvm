// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Ahmet OZER

// AI access (MCP), rendered on the server side: the request on the main screen, the badge, and
// Settings > AI access.
import { describe, expect, it } from 'vitest';
import { render } from 'svelte/server';
import McpNotice from './McpNotice.svelte';
import McpSection from './McpSection.svelte';
import type { McpState } from '../lib/mcp';

const st: McpState = {
  enabled: true,
  pairing: true,
  pending: [{ code: 'K7M-4Q2', client: { name: 'claude-code', version: '2.0.0' }, peer: '192.168.1.20', created_unix: 1, expires_in_s: 290 }],
  sessions: [
    { id: 's1', client: { name: 'claude-code', version: '2.0.0' }, peer: '192.168.1.21', auth: 'token', token: 'laptop', scopes: ['view'], since_unix: 1, idle_s: 3, expires_in_s: null },
    { id: 's2', client: { name: 'other', version: '' }, peer: null, auth: 'none', token: null, scopes: [], since_unix: 1, idle_s: 3, expires_in_s: null },
  ],
  suspended: ['old'],
  tokens: ['laptop'],
  log: [{ at_ms: 1_766_000_000_000, session: 's1', client: 'claude-code', tool: 'screenshot', ok: true, detail: '1920x1080, 210 kB' }],
  http_port: 8081,
};

// eslint-disable-next-line @typescript-eslint/no-explicit-any
const html = (c: any, props: any) => render(c as never, { props }).body;
const count = (h: string, id: string) => (h.match(new RegExp(`data-testid="${id}"`, 'g')) ?? []).length;

describe('McpNotice', () => {
  it('shows a pending request with its code, the scope choice and approve/deny, and the badge', () => {
    const h = html(McpNotice, { st });
    expect(count(h, 'mcp-request')).toBe(1);
    expect(h).toContain('K7M-4Q2');
    expect(h).toContain('from 192.168.1.20');
    expect(h).toMatch(/data-testid="mcp-scope-view"/);
    expect(h).toMatch(/checked[^>]*data-testid="mcp-scope-control"|data-testid="mcp-scope-control"[^>]*checked/);
    expect(count(h, 'mcp-approve')).toBe(1);
    expect(count(h, 'mcp-deny')).toBe(1);
    expect(h).toContain('Until restart');
    expect(h).toMatch(/data-testid="mcp-badge"[^>]*>.*AI connected \(claude-code\)/s);
  });
  it('shows nothing without requests or connected clients, or when MCP is off', () => {
    expect(count(html(McpNotice, { st: { enabled: false } }), 'mcp-pending')).toBe(0);
    const h = html(McpNotice, { st: { ...st, pending: [], sessions: [] } });
    expect(count(h, 'mcp-pending') + count(h, 'mcp-badge')).toBe(0);
  });
});

describe('McpSection', () => {
  it('lists the connected clients with a disconnect each, held tokens, set-up and the log', () => {
    const h = html(McpSection, { st, loc: { protocol: 'https:', hostname: 'kvm.lan', port: '8443' } });
    expect(count(h, 'mcp-session')).toBe(1);
    expect(h).toContain('token "laptop"');
    expect(h).toContain('Disconnect and hold the token');
    expect(h).toContain('1 client connected without access');
    expect(count(h, 'mcp-suspended')).toBe(1);
    expect(h).toContain('claude mcp add --transport http unkvm https://kvm.lan:8443/mcp');
    expect(h).toContain('claude mcp add --transport http unkvm http://kvm.lan:8081/mcp');
    expect(h).toContain('screenshot');
    expect(h).toContain('1920x1080, 210 kB');
  });
  it('says how to turn it on when off, and hides the set-up through the tunnel', () => {
    expect(count(html(McpSection, { st: { enabled: false } }), 'mcp-off')).toBe(1);
    expect(count(html(McpSection, { st, remote: true }), 'mcp-command')).toBe(0);
    expect(count(html(McpSection, { st: { ...st, sessions: [] } }), 'mcp-none')).toBe(1);
  });
});
