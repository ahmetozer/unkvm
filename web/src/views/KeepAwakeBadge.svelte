<!--
  SPDX-License-Identifier: GPL-3.0-only
  SPDX-FileCopyrightText: 2026 Ahmet OZER
-->
<script lang="ts">
  // Toolbar indicator: shown while keep-awake moves the target's pointer (lib/keepawake.ts). A tap
  // opens Settings at its Input section, where it is set.
  import type { ControlState } from '../lib/control';
  import { indicatorShown } from '../lib/keepawake';

  let { control, onOpen }: { control: ControlState; onOpen: () => void } = $props();

  const k = $derived(control.keepAwake ?? null);
  const by = $derived(k?.status.by === 'helper' ? ' by the USB helper' : '');
</script>

{#if indicatorShown(k)}
  <button class="ka" onclick={onOpen} aria-label={`Keep awake: moving the pointer${by}. Open input settings`}
    title={`Keep awake: moving the pointer in a small circle${by}; any input stops it`} data-testid="keep-awake-badge">
    <svg viewBox="0 0 24 24" aria-hidden="true"><circle cx="12" cy="12" r="6" /><circle class="dot" cx="18" cy="12" r="2" /></svg>
  </button>
{/if}

<style>
  button {
    flex: none;
    width: 36px;
    height: 44px;
    display: grid;
    place-items: center;
    background: none;
    border: 0;
    border-radius: 10px;
    color: var(--accent);
    cursor: pointer;
  }
  button:hover { background: var(--panel-2); }
  svg { width: 20px; height: 20px; fill: none; stroke: currentColor; stroke-width: 1.6; }
  .dot { fill: currentColor; stroke: none; transform-origin: 12px 12px; animation: orbit 2s linear infinite; }
  @keyframes orbit { to { transform: rotate(360deg); } }
  @media (prefers-reduced-motion: reduce) { .dot { animation: none; } }
</style>
