<!--
  SPDX-License-Identifier: GPL-3.0-only
  SPDX-FileCopyrightText: 2026 Ahmet OZER
-->
<script lang="ts">
  // Settings > AI access (MCP): requests waiting, the AI clients connected (with a disconnect
  // each), tokens held off, how to connect Claude Code, and the recent tool calls. docs/mcp.md.
  import McpRequest from './McpRequest.svelte';
  import Fold from './Fold.svelte';
  import {
    accessText,
    authorised,
    clientName,
    disconnectSession,
    durationText,
    endpoints,
    resumeToken,
    scopesText,
    timeText,
    type McpState,
  } from '../lib/mcp';
  import { request } from '../lib/link';

  let {
    st,
    req = request,
    remote = false,
    onChange = () => {},
    loc = typeof location === 'undefined' ? { protocol: 'https:', hostname: 'unkvm.local', port: '' } : location,
  }: {
    st: McpState | null;
    req?: (input: string, init?: RequestInit) => Promise<Response>;
    /** Through the remote tunnel: the page's address is not the device's. */
    remote?: boolean;
    onChange?: () => void;
    loc?: { protocol: string; hostname: string; port: string };
  } = $props();

  let busy = $state(false);
  let error = $state('');
  const live = $derived(authorised(st));
  const waiting = $derived((st?.sessions ?? []).length - live.length);
  const urls = $derived(endpoints(st, loc));

  async function act(f: () => Promise<void>) {
    busy = true;
    error = '';
    try {
      await f();
      onChange();
    } catch (e) {
      error = (e as Error).message;
    }
    busy = false;
  }
</script>

<div class="mcp" data-testid="mcp-section">
  {#if !st}
    <p class="why">Reading…</p>
  {:else if !st.enabled}
    <p class="why" data-testid="mcp-off">Off. To let an AI client such as Claude Code use this KVM, set <code>[mcp] enabled = true</code> in the config file and restart unkvm (docs/mcp.md).</p>
  {:else}
    {#each st.pending ?? [] as p (p.code)}<McpRequest pending={p} {req} onDone={onChange} />{/each}

    {#if live.length === 0}
      <p class="why" data-testid="mcp-none">No AI client is connected.</p>
    {:else}
      <ul class="list">
        {#each live as s (s.id)}
          <li data-testid="mcp-session">
            <div class="head">
              <strong>{clientName(s.client)}</strong>{#if s.client.version}<small> {s.client.version}</small>{/if}
              {#if s.peer}<small> from {s.peer}</small>{/if}
            </div>
            <small>{accessText(s)}; may: {scopesText(s.scopes)}; last request {durationText(s.idle_s)} ago</small>
            <div class="actions">
              <button type="button" class="text danger" disabled={busy} onclick={() => act(() => disconnectSession(req, s.id))} data-testid="mcp-disconnect">
                {s.auth === 'token' ? 'Disconnect and hold the token' : 'Disconnect'}
              </button>
            </div>
          </li>
        {/each}
      </ul>
    {/if}
    {#if waiting > 0}<p class="why">{waiting} client{waiting > 1 ? 's' : ''} connected without access (not logged in).</p>{/if}

    {#each st.suspended ?? [] as name (name)}
      <div class="held" data-testid="mcp-suspended">
        <span>Token "{name}" is held off until unkvm restarts.</span>
        <button type="button" class="text" disabled={busy} onclick={() => act(() => resumeToken(req, name))}>Allow again</button>
      </div>
    {/each}

    {#if !remote && urls.length > 0}
      <Fold label="Connect Claude Code">
        <p class="why">On the AI client's computer{st.pairing ? ' (it then asks for a code to approve here)' : ''}:</p>
        {#each urls as u (u)}<pre data-testid="mcp-command">claude mcp add --transport http unkvm {u}</pre>{/each}
        <p class="why">With a token from <code>unkvm mcp-token add</code> add <code>--header "Authorization: Bearer …"</code>. HTTPS needs the device's CA: see docs/mcp.md.</p>
      </Fold>
    {/if}

    {#if (st.log ?? []).length > 0}
      <Fold label="Recent tool calls" summary={String((st.log ?? []).length)}>
        <ul class="log" data-testid="mcp-log">
          {#each st.log ?? [] as e, i (i)}
            <li class:fail={!e.ok}><small>{timeText(e.at_ms)}</small> {e.client || 'AI'}: <code>{e.tool}</code>{#if e.detail} <small>{e.detail}</small>{/if}{#if !e.ok} <small class="bad">failed</small>{/if}</li>
          {/each}
        </ul>
      </Fold>
    {/if}
    {#if error}<p class="err" role="alert">{error}</p>{/if}
  {/if}
</div>

<style>
  .mcp { display: grid; grid-template-columns: minmax(0, 1fr); gap: 10px; }
  p { margin: 0; }
  .why { color: var(--muted); font-size: 0.85rem; }
  small { color: var(--muted); font-size: 0.75rem; }
  .list { list-style: none; margin: 0; padding: 0; display: grid; gap: 6px; }
  .list li { display: grid; gap: 4px; padding: 8px; border: 1px solid var(--line); border-radius: 8px; min-width: 0; overflow-wrap: anywhere; }
  /* The client on the left, its Disconnect on the right. */
  .list li { grid-template-columns: minmax(0, 1fr) auto; column-gap: 8px; }
  .list li > .head, .list li > small { grid-column: 1; }
  .actions { grid-column: 2; grid-row: 1 / span 2; align-self: center; display: flex; gap: 8px; flex-wrap: wrap; }
  .held { display: flex; gap: 8px; align-items: center; justify-content: space-between; flex-wrap: wrap; font-size: 0.85rem; }
  pre { margin: 4px 0; padding: 6px 8px; background: var(--panel-2); border-radius: 6px; font-family: var(--mono); font-size: 0.75rem; white-space: pre-wrap; overflow-wrap: anywhere; }
  code { font-family: var(--mono); font-size: 0.8rem; }
  .log { list-style: none; margin: 0; padding: 0; display: grid; gap: 2px; font-size: 0.8rem; }
  .log li { overflow-wrap: anywhere; }
  .bad, .err { color: var(--danger); }
  button.text { min-height: var(--ctl, 44px); padding: 0 12px; background: var(--panel-2); border: 1px solid var(--line); border-radius: 10px; color: var(--text); font: inherit; cursor: pointer; }
  button.danger { border-color: var(--danger); color: var(--danger); }
  button:disabled { opacity: 0.6; }
</style>
