<!--
  SPDX-License-Identifier: GPL-3.0-only
  SPDX-FileCopyrightText: 2026 Ahmet OZER
-->
<script lang="ts">
  // On the main screen: AI pairing requests waiting for an answer, and an "AI connected" badge
  // while an AI client may use the tools (a click opens Settings > AI access). docs/mcp.md.
  import McpRequest from './McpRequest.svelte';
  import { aiIndicator, type McpState } from '../lib/mcp';
  import { request } from '../lib/link';

  let {
    st,
    req = request,
    onOpen = () => {},
    onChange = () => {},
  }: {
    st: McpState | null;
    req?: (input: string, init?: RequestInit) => Promise<Response>;
    onOpen?: () => void;
    onChange?: () => void;
  } = $props();

  const pending = $derived(st?.enabled ? (st.pending ?? []) : []);
  const badge = $derived(aiIndicator(st));
</script>

{#if pending.length > 0}
  <div class="pending" role="alertdialog" aria-label="AI access requests" data-testid="mcp-pending">
    <h2>AI access request{pending.length > 1 ? 's' : ''}</h2>
    {#each pending as p (p.code)}<McpRequest pending={p} {req} onDone={onChange} />{/each}
  </div>
{/if}
{#if badge}
  <button class="badge" onclick={onOpen} title="AI clients connected over MCP: see Settings > AI access" data-testid="mcp-badge">
    <i></i>{badge}
  </button>
{/if}

<style>
  .pending {
    position: absolute;
    top: calc(64px + var(--sat));
    left: 50%;
    translate: -50% 0;
    width: min(420px, calc(100vw - 16px - var(--sal) - var(--sar)));
    max-height: calc(100dvh - 80px - var(--sat) - var(--sab));
    overflow-y: auto;
    display: grid;
    gap: 8px;
    padding: 10px;
    background: color-mix(in srgb, var(--panel) 94%, transparent);
    border: 1px solid var(--line);
    border-radius: 14px;
    box-shadow: var(--shadow);
    z-index: 7;
    font-size: 0.9rem;
  }
  h2 { margin: 0; font-size: 0.95rem; font-weight: 600; }
  .badge {
    position: absolute;
    top: calc(64px + var(--sat));
    left: calc(8px + var(--sal));
    display: flex;
    align-items: center;
    gap: 6px;
    max-width: min(60vw, 20rem);
    padding: 4px 10px;
    background: var(--panel);
    border: 1px solid var(--warn);
    border-radius: 999px;
    color: var(--text);
    font: inherit;
    font-size: 0.8rem;
    white-space: nowrap;
    overflow: hidden;
    text-overflow: ellipsis;
    cursor: pointer;
    z-index: 5;
  }
  i { flex: none; width: 8px; height: 8px; border-radius: 50%; background: var(--warn); }
</style>
