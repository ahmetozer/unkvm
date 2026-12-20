<!--
  SPDX-License-Identifier: GPL-3.0-only
  SPDX-FileCopyrightText: 2026 Ahmet OZER
-->
<script lang="ts">
  // Toolbar speaker: turns the target's sound on and off. Without an audio source on the device it
  // opens Settings > Sound, which says why.
  import type { SoundView } from '../lib/sound';

  let { view, onToggle, onExplain }: { view: SoundView; onToggle: () => void; onExplain: () => void } = $props();
</script>

<button
  class:on={view.icon === 'on'}
  class:blocked={view.icon === 'blocked'}
  class:none={view.icon === 'none'}
  aria-pressed={view.usable ? view.icon === 'on' : undefined}
  aria-label={view.title}
  title={view.title}
  data-testid="sound-button"
  onclick={() => (view.usable ? onToggle() : onExplain())}
>
  <svg viewBox="0 0 24 24" aria-hidden="true">
    <path d="M4 9.5h3.5L12 5.5v13l-4.5-4H4z" />
    {#if view.icon === 'on'}
      <path d="M15.5 9a4 4 0 0 1 0 6M18 6.5a7.5 7.5 0 0 1 0 11" />
    {:else if view.icon === 'blocked'}
      <path d="M16 9.5l2.5 2.5L16 14.5M19.5 12h0" />
    {:else}
      <path d="M16 9.5l5 5M21 9.5l-5 5" />
    {/if}
  </svg>
</button>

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
  button.blocked { color: var(--warn); }
  button.none { opacity: 0.5; }
  svg { width: 22px; height: 22px; fill: none; stroke: currentColor; stroke-width: 1.8; stroke-linecap: round; stroke-linejoin: round; }
</style>
