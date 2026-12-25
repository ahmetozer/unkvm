<!--
  SPDX-License-Identifier: GPL-3.0-only
  SPDX-FileCopyrightText: 2026 Ahmet OZER
-->
<script lang="ts">
  import { onMount, type Snippet } from 'svelte';
  import { linkLabel } from '../lib/linktext';
  import type { LinkKind } from '../lib/link';

  let {
    status,
    tone,
    onSettings,
    extra,
    keep = false,
    linkKind = null,
  }: {
    status: string;
    tone: 'ok' | 'warn' | 'bad';
    /** Open the Settings panel (the gear). */
    onSettings: () => void;
    /** More buttons, placed before the built-in ones (K/M lights, on-screen keys). */
    extra?: Snippet;
    /** Stay shown (a panel that is in use is open). */
    keep?: boolean;
    /** How the device is reached (badge beside the status); none when not given. */
    linkKind?: LinkKind | null;
  } = $props();
  const badge = $derived(linkKind ? linkLabel(linkKind) : null);

  let shown = $state(true);
  let fullscreen = $state(false);
  let timer: ReturnType<typeof setTimeout> | undefined;
  const root = document.documentElement as HTMLElement & { webkitRequestFullscreen?: () => Promise<void> };
  const canFullscreen = !!(document.fullscreenEnabled || (document as any).webkitFullscreenEnabled);

  function wake() {
    shown = true;
    clearTimeout(timer);
    timer = setTimeout(() => (shown = keep), 3500);
  }
  $effect(() => {
    if (keep) shown = true;
    else wake();
  });
  function onPointer(e: PointerEvent) {
    // Reveal when the pointer is near the top edge; any touch near the top works too.
    if (e.clientY < 64) wake();
  }
  async function toggleFullscreen() {
    const d = document as Document & { webkitExitFullscreen?: () => void; webkitFullscreenElement?: Element };
    if (d.fullscreenElement || d.webkitFullscreenElement) {
      await (d.exitFullscreen?.() ?? d.webkitExitFullscreen?.());
    } else {
      await (root.requestFullscreen?.() ?? root.webkitRequestFullscreen?.());
    }
  }
  onMount(() => {
    wake();
    const fs = () => (fullscreen = !!(document.fullscreenElement || (document as any).webkitFullscreenElement));
    window.addEventListener('pointermove', onPointer, { passive: true });
    window.addEventListener('pointerdown', onPointer, { passive: true });
    document.addEventListener('fullscreenchange', fs);
    document.addEventListener('webkitfullscreenchange', fs);
    return () => {
      clearTimeout(timer);
      window.removeEventListener('pointermove', onPointer);
      window.removeEventListener('pointerdown', onPointer);
      document.removeEventListener('fullscreenchange', fs);
      document.removeEventListener('webkitfullscreenchange', fs);
    };
  });
</script>

<!-- The grip stays reachable when the bar is hidden: a tap or click brings it back. -->
<button class="grip" class:gone={shown} aria-label="Show toolbar" onclick={wake}></button>
<div class="bar" class:hidden={!shown} role="group" aria-label="Remote screen" onfocusin={wake} onpointerenter={wake}>
  <span class="status" title={status}><i class={tone}></i><span>{status}</span></span>
  {#if badge}<span class="link {linkKind}" title={badge.title} data-testid="link-badge">{badge.text}</span>{/if}
  <span class="sp"></span>
  {@render extra?.()}
  <button onclick={onSettings} aria-label="Settings" aria-haspopup="dialog" title="Settings">
    <svg viewBox="0 0 24 24" aria-hidden="true"><circle cx="12" cy="12" r="3" /><path d="M12 2.5v3M12 18.5v3M2.5 12h3M18.5 12h3M5.3 5.3l2.1 2.1M16.6 16.6l2.1 2.1M18.7 5.3l-2.1 2.1M7.4 16.6l-2.1 2.1" /></svg>
  </button>
  {#if canFullscreen}
    <button onclick={toggleFullscreen} aria-label={fullscreen ? 'Exit full screen' : 'Full screen'} title="Full screen">
      <svg viewBox="0 0 24 24" aria-hidden="true">
        {#if fullscreen}<path d="M9 4v5H4M15 4v5h5M9 20v-5H4M15 20v-5h5" />{:else}<path d="M4 9V4h5M20 9V4h-5M4 15v5h5M20 15v5h-5" />{/if}
      </svg>
    </button>
  {/if}
</div>

<style>
  .bar {
    position: absolute;
    top: calc(8px + var(--sat));
    left: 50%;
    translate: -50% 0;
    width: min(560px, calc(100vw - 16px - var(--sal) - var(--sar)));
    display: flex;
    align-items: center;
    gap: 2px;
    padding: 4px 6px 4px 12px;
    background: color-mix(in srgb, var(--panel) 90%, transparent);
    backdrop-filter: blur(12px);
    -webkit-backdrop-filter: blur(12px);
    border: 1px solid var(--line);
    border-radius: 14px;
    box-shadow: var(--shadow);
    transition: opacity 0.18s, transform 0.18s;
    z-index: 5;
  }
  .bar.hidden { opacity: 0; transform: translateY(-120%); pointer-events: none; }
  .sp { flex: 1; }
  .status { flex: 0 1 auto; display: flex; align-items: center; gap: 8px; min-width: 0; font-size: 0.875rem; color: var(--muted); }
  .status span { overflow: hidden; text-overflow: ellipsis; white-space: nowrap; }
  .link {
    flex: none;
    margin-left: 8px;
    padding: 1px 7px;
    border: 1px solid var(--line);
    border-radius: 999px;
    font-size: 0.75rem;
    color: var(--muted);
    white-space: nowrap;
  }
  .link.remote { border-color: var(--accent); color: var(--text); }
  .link.unreachable { border-color: var(--danger); }
  i { flex: none; width: 8px; height: 8px; border-radius: 50%; background: var(--muted); }
  i.ok { background: var(--ok); }
  i.warn { background: var(--warn); }
  i.bad { background: var(--danger); }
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
  svg { width: 22px; height: 22px; fill: none; stroke: currentColor; stroke-width: 1.8; stroke-linecap: round; stroke-linejoin: round; }
  /* A phone: eight buttons must fit beside the status light. */
  @media (max-width: 480px) {
    .bar { padding-left: 8px; gap: 0; }
    .bar :global(button) { width: 36px; }
    .link { flex: 0 1 auto; min-width: 0; margin-left: 4px; overflow: hidden; text-overflow: ellipsis; }
    .status { flex: 0 100 auto; }
  }
  .grip {
    position: absolute;
    top: calc(4px + var(--sat));
    left: 50%;
    translate: -50% 0;
    width: 64px;
    height: 20px;
    padding: 0;
    z-index: 4;
  }
  .grip::after {
    content: '';
    width: 32px;
    height: 4px;
    border-radius: 2px;
    background: #fff;
    opacity: 0.35;
    mix-blend-mode: difference;
  }
  .grip.gone { display: none; }
</style>
