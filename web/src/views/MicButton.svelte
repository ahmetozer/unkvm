<!--
  SPDX-License-Identifier: GPL-3.0-only
  SPDX-FileCopyrightText: 2026 Ahmet OZER
-->
<script lang="ts">
  // Toolbar microphone: sends this browser's microphone to the target computer (a USB microphone
  // it sees). Red while live. Without a destination it opens Settings > Sound, which says why.
  import type { MicView } from '../lib/mic';

  let { view, onToggle, onExplain }: { view: MicView; onToggle: () => void; onExplain: () => void } = $props();
</script>

<button
  class:live={view.icon === 'live'}
  class:asking={view.icon === 'asking'}
  class:denied={view.icon === 'denied'}
  class:none={view.icon === 'none'}
  aria-pressed={view.usable ? view.icon === 'live' || view.icon === 'asking' : undefined}
  aria-label={view.title}
  title={view.title}
  data-testid="mic-button"
  onclick={() => (view.usable ? onToggle() : onExplain())}
>
  <svg viewBox="0 0 24 24" aria-hidden="true">
    <rect x="9" y="3" width="6" height="11" rx="3" />
    <path d="M5.5 11a6.5 6.5 0 0 0 13 0M12 17.5V21M9 21h6" />
    {#if view.icon !== 'live' && view.icon !== 'asking'}
      <path d="M4 4l16 16" />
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
  button.live { color: var(--danger); }
  button.asking { color: var(--warn); }
  button.denied { color: var(--warn); }
  button.none { opacity: 0.5; }
  svg { width: 22px; height: 22px; fill: none; stroke: currentColor; stroke-width: 1.8; stroke-linecap: round; stroke-linejoin: round; }
</style>
