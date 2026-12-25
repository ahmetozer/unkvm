<!--
  SPDX-License-Identifier: GPL-3.0-only
  SPDX-FileCopyrightText: 2026 Ahmet OZER
-->
<script lang="ts">
  // On the main screen: AI pairing requests waiting for an answer. Connected AI clients are the
  // toolbar's AI button (views/Toolbar.svelte). docs/mcp.md.
  import McpRequest from './McpRequest.svelte';
  import type { McpState } from '../lib/mcp';
  import { request } from '../lib/link';

  let {
    st,
    req = request,
    onChange = () => {},
  }: {
    st: McpState | null;
    req?: (input: string, init?: RequestInit) => Promise<Response>;
    onChange?: () => void;
  } = $props();

  const pending = $derived(st?.enabled ? (st.pending ?? []) : []);
</script>

{#if pending.length > 0}
  <div class="pending" role="alertdialog" aria-label="AI access requests" data-testid="mcp-pending">
    <h2>AI access request{pending.length > 1 ? 's' : ''}</h2>
    {#each pending as p (p.code)}<McpRequest pending={p} {req} onDone={onChange} />{/each}
  </div>
{/if}
<style>
  .pending {
    position: absolute;
    /* Below the toolbar while it is at the top (set by Main). */
    top: var(--notice-top, calc(8px + var(--sat)));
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
</style>
