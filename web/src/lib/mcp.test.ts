// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Ahmet OZER

import { describe, expect, it } from 'vitest';
import {
  accessText,
  aiIndicator,
  approvePairing,
  denyPairing,
  disconnectSession,
  durationText,
  endpoints,
  fetchMcp,
  resumeToken,
  scopesText,
  type McpSession,
  type McpState,
} from './mcp';

const session = (over: Partial<McpSession> = {}): McpSession => ({
  id: 'a1b2c3',
  client: { name: 'claude-code', version: '2.0.0' },
  peer: '192.168.1.20',
  auth: 'pairing',
  token: null,
  scopes: ['view', 'control'],
  since_unix: 1_766_000_000,
  idle_s: 5,
  expires_in_s: 3500,
  ...over,
});

function fakeReq(status = 200, body: unknown = { ok: true }) {
  const calls: { url: string; init?: RequestInit }[] = [];
  const req = async (url: string, init?: RequestInit) => {
    calls.push({ url, init });
    return new Response(JSON.stringify(body), { status, headers: { 'Content-Type': 'application/json' } });
  };
  return { req, calls };
}

describe('mcp', () => {
  it('names the connected AI clients, not the ones waiting for a login', () => {
    expect(aiIndicator(null)).toBeNull();
    expect(aiIndicator({ enabled: false })).toBeNull();
    const st: McpState = { enabled: true, sessions: [session({ auth: 'none', scopes: [] })] };
    expect(aiIndicator(st)).toBeNull();
    st.sessions!.push(session());
    expect(aiIndicator(st)).toBe('AI connected (claude-code)');
    st.sessions!.push(session({ id: 'x', auth: 'token', token: 'ci', client: { name: '', version: '' } }));
    expect(aiIndicator(st)).toBe('2 AI clients connected');
  });

  it('says how a session got in and for how long', () => {
    expect(accessText(session())).toBe('paired, 58 min left');
    expect(accessText(session({ expires_in_s: null }))).toBe('paired until restart');
    expect(accessText(session({ auth: 'token', token: 'laptop' }))).toBe('token "laptop"');
    expect(durationText(30)).toBe('30 s');
    expect(durationText(7500)).toBe('2 h 5 min');
    expect(durationText(3 * 86400)).toBe('3 d');
    expect(scopesText(['view', 'media'])).toBe('see the screen, virtual media');
    expect(scopesText([])).toBe('nothing');
  });

  it('sends the approval, denial, disconnect and resume', async () => {
    const { req, calls } = fakeReq();
    await approvePairing(req, 'K7M-4Q2', ['view'], 3600);
    await approvePairing(req, 'K7M-4Q2', ['view', 'control'], null);
    await denyPairing(req, 'ABC-DEF');
    await disconnectSession(req, 'a1/b');
    await resumeToken(req, 'laptop');
    expect(calls.map((c) => c.url)).toEqual([
      '/api/mcp/pairing/approve',
      '/api/mcp/pairing/approve',
      '/api/mcp/pairing/deny',
      '/api/mcp/sessions/a1%2Fb/disconnect',
      '/api/mcp/tokens/laptop/resume',
    ]);
    expect(JSON.parse(calls[0].init!.body as string)).toEqual({ code: 'K7M-4Q2', scopes: ['view'], duration_s: 3600 });
    expect(JSON.parse(calls[1].init!.body as string).duration_s).toBeNull();
    expect(calls.every((c) => c.init?.method === 'POST')).toBe(true);
  });

  it('reports the device error', async () => {
    const { req } = fakeReq(404, { error: 'no pending request with this code' });
    await expect(approvePairing(req, 'X', ['view'], null)).rejects.toThrow('no pending request with this code');
    const ok = fakeReq(200, { enabled: false });
    expect(await fetchMcp(ok.req)).toEqual({ enabled: false });
  });

  it('lists the addresses a client connects to', () => {
    const loc = { protocol: 'https:', hostname: 'kvm.lan', port: '8443' };
    expect(endpoints({ enabled: false }, loc)).toEqual([]);
    expect(endpoints({ enabled: true, http_port: null }, loc)).toEqual(['https://kvm.lan:8443/mcp']);
    expect(endpoints({ enabled: true, http_port: 8081 }, { ...loc, hostname: 'fe80::1', port: '' })).toEqual([
      'https://[fe80::1]/mcp',
      'http://[fe80::1]:8081/mcp',
    ]);
  });
});
