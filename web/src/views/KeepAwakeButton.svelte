<!--
  SPDX-License-Identifier: GPL-3.0-only
  SPDX-FileCopyrightText: 2026 Ahmet OZER
-->
<script lang="ts">
  // Toolbar keep-awake: a cup. One press goes to the next mode of Settings > Input > Keep awake
  // (lib/keepawake.ts): Off (gray), While streaming (blue), Always (orange: it also runs with no
  // page open). Same PUT as the section; the `keep_awake` control message keeps both in step.
  // The steam moves while the device circles the target's pointer.
  import type { ControlState } from '../lib/control';
  import { buttonText, indicatorShown, nextMode, putKeepAwake, shownInfo, type KeepAwakeInfo } from '../lib/keepawake';

  let { control, put = putKeepAwake }: { control: ControlState; put?: typeof putKeepAwake } = $props();

  const pushed = $derived(control.keepAwake ?? null);
  // The device's answer to our last press, shown until a newer `keep_awake` message arrives.
  let answer = $state<{ info: KeepAwakeInfo; after: KeepAwakeInfo | null } | null>(null);
  const k = $derived(shownInfo(pushed, answer));
  let busy = $state(false);
  let error = $state('');
  const text = $derived(k ? `${buttonText(k)}${error ? ` Not changed: ${error}` : ''}` : '');

  async function press() {
    if (!k || busy) return;
    busy = true;
    error = '';
    const r = await put({ mode: nextMode(k.mode) });
    busy = false;
    if (r.ok && r.info) answer = { info: r.info, after: pushed };
    else error = r.error ?? 'the device refused';
  }
</script>

{#if k}
  <button class={k.mode} class:moving={indicatorShown(k)} class:failed={!!error} disabled={busy} onclick={press}
    aria-label={text} title={text} data-testid="keep-awake-button" data-mode={k.mode}>
    <svg viewBox="0 0 24 24" aria-hidden="true">
      <path d="M5 10h11v5a4 4 0 0 1-4 4H9a4 4 0 0 1-4-4z" />
      <path d="M16 11.5h1.5a2.25 2.25 0 0 1 0 4.5H16" />
      {#if k.mode === 'off'}
        <path d="M4 4l16 16" />
      {:else}
        <path class="steam" d="M8.5 3.5c-.8 1 .8 2 0 3.5M12.5 3.5c-.8 1 .8 2 0 3.5" />
      {/if}
    </svg>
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
    --always: #f2903d;
  }
  @media (prefers-color-scheme: light) { button { --always: #c2570c; } }
  button:hover { background: var(--panel-2); }
  button.off:hover { color: var(--text); }
  button.on_stream { color: var(--accent); }
  button.always { color: var(--always); }
  button.failed { outline: 1px solid var(--danger); outline-offset: -6px; }
  button:disabled { cursor: default; opacity: 0.7; }
  svg { width: 22px; height: 22px; fill: none; stroke: currentColor; stroke-width: 1.8; stroke-linecap: round; stroke-linejoin: round; }
  .moving .steam { animation: steam 1.6s ease-in-out infinite; }
  @keyframes steam { 50% { opacity: 0.25; transform: translateY(-1px); } }
  @media (prefers-reduced-motion: reduce) { .moving .steam { animation: none; } }
</style>
