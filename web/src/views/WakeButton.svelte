<!--
  SPDX-License-Identifier: GPL-3.0-only
  SPDX-FileCopyrightText: 2026 Ahmet OZER
-->
<script lang="ts">
  // "Wake target": a Left Shift tap and a mouse nudge that returns, then the result in words.
  // Used in the Settings panel's Input section and next to the still-picture hint.
  import { onDestroy } from 'svelte';
  import { WakeFlow, type WakeView } from '../lib/hidwake';

  let { compact = false, flow = new WakeFlow() }: { compact?: boolean; flow?: WakeFlow } = $props();

  let view = $state<WakeView>({ phase: 'idle', message: '', code: '', offerReset: false });
  // svelte-ignore state_referenced_locally
  const off = flow.view.subscribe((v) => (view = v));
  onDestroy(off);

  // On the picture the input layer listens on the surface: keep our own presses from reaching it.
  function ownPresses(node: HTMLElement) {
    const keep = (e: Event) => e.stopPropagation();
    const types = ['pointerdown', 'pointerup', 'pointermove', 'touchstart', 'mousedown', 'contextmenu', 'wheel'];
    types.forEach((t) => node.addEventListener(t, keep));
    return { destroy: () => types.forEach((t) => node.removeEventListener(t, keep)) };
  }
</script>

<span class="wake" class:compact use:ownPresses aria-live="polite">
  <button type="button" class="text" disabled={view.phase === 'running'} onclick={() => flow.wake()} data-testid="wake-button">Wake target</button>
  {#if view.phase === 'running'}<span class="msg" role="status">{view.message}</span>{/if}
  {#if view.phase === 'done'}<span class="msg ok" role="status" data-testid="wake-result">{view.message}</span>{/if}
  {#if view.phase === 'failed'}<span class="msg err" role="alert" data-testid="wake-result">{view.message}</span>{/if}
  {#if view.offerReset && !compact}<span class="msg" data-testid="wake-next">Next step: Reset HID, beside it.</span>{/if}
  {#if view.offerReset && compact}<span class="msg">Next: Settings, Input, Reset HID.</span>{/if}
</span>

<style>
  .wake { display: grid; gap: 6px; pointer-events: auto; }
  .wake.compact { display: inline-flex; flex-wrap: wrap; align-items: center; gap: 6px; margin-left: 8px; }
  button.text {
    min-height: var(--ctl, 44px);
    padding: 0 12px;
    background: var(--panel-2, #1c2027);
    border: 1px solid var(--line, #3a414b);
    border-radius: 10px;
    color: var(--text, #e8eaed);
    font: inherit;
    cursor: pointer;
  }
  .compact button.text { min-height: 32px; padding: 0 10px; font-size: 0.78rem; }
  button:disabled { opacity: 0.6; }
  .msg { color: var(--muted, #c9ced6); font-size: 0.8rem; }
  .ok { color: var(--ok, #6fcf97); }
  .err { color: var(--danger, #f2786b); }
</style>
