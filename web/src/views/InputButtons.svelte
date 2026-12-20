<!--
  SPDX-License-Identifier: GPL-3.0-only
  SPDX-FileCopyrightText: 2026 Ahmet OZER
-->
<script lang="ts">
  // Toolbar buttons for input (on-screen keys, fit the screen after a pinch zoom); rendered into the toolbar's `extra` slot.
  import type { InputController } from '../lib/input';

  let { input, keysOpen = $bindable() }: { input: InputController; keysOpen: boolean } = $props();

  // svelte-ignore state_referenced_locally
  const zoomed = input.zoomed;
</script>

<button
  aria-pressed={keysOpen}
  class:on={keysOpen}
  onclick={() => (keysOpen = !keysOpen)}
  aria-label="On-screen keys"
  title="On-screen keys"
>
  <svg viewBox="0 0 24 24" aria-hidden="true"><rect x="2.5" y="6" width="19" height="12" rx="2" /><path d="M6 10h.01M10 10h.01M14 10h.01M18 10h.01M7 14h10" /></svg>
</button>
{#if $zoomed}
  <button onclick={() => input.resetView()} aria-label="Fit the screen" title="Fit the screen (undo pinch zoom)">
    <svg viewBox="0 0 24 24" aria-hidden="true"><path d="M4 9V4h5M20 15v5h-5M4 4l6 6M20 20l-6-6" /></svg>
  </button>
{/if}

<style>
  button {
    flex: none;
    width: 44px;
    height: 44px;
    display: grid;
    place-items: center;
    background: none;
    border: 0;
    border-radius: 10px;
    color: var(--muted);
    cursor: pointer;
  }
  button:hover { background: var(--panel-2); color: var(--text); }
  button.on { color: var(--accent); }
  svg { width: 22px; height: 22px; fill: none; stroke: currentColor; stroke-width: 1.8; stroke-linecap: round; stroke-linejoin: round; }
</style>
