<!--
  SPDX-License-Identifier: GPL-3.0-only
  SPDX-FileCopyrightText: 2026 Ahmet OZER
-->
<script lang="ts">
  // The toolbar: snapped to one of six docks or free where it was dropped (lib/toolbardock.ts),
  // moved by its handle, its status or its pill, hidden to a pill when unused and reachable there.
  // Only what is drawn takes clicks.
  import { onMount, tick, type Snippet } from 'svelte';
  import { linkLabel } from '../lib/linktext';
  import type { LinkKind } from '../lib/link';
  import {
    centreOf,
    clampCentre,
    DEFAULT_TOOLBAR,
    dockText,
    isDrag,
    MARGIN,
    nearestDock,
    nextDock,
    released,
    revealHit,
    snapDock,
    type Area,
    type Dock,
    type ToolbarPrefs,
  } from '../lib/toolbardock';

  let {
    status,
    tone,
    onSettings,
    extra,
    keep = false,
    linkKind = null,
    prefs = DEFAULT_TOOLBAR,
    onPrefs = () => {},
    onDragging = () => {},
    onBox = () => {},
    lift = null,
    ai = null,
    onAi = () => {},
  }: {
    status: string;
    tone: 'ok' | 'warn' | 'bad';
    /** Open the Settings panel (the gear). */
    onSettings: () => void;
    /** More buttons, placed before the built-in ones (K/M lights, on-screen keys). */
    extra?: Snippet;
    /** Stay shown (a panel that is in use is open). */
    keep?: boolean;
    /** How the device is reached (badge beside the status, not for a direct link). */
    linkKind?: LinkKind | null;
    prefs?: ToolbarPrefs;
    onPrefs?: (p: ToolbarPrefs) => void;
    /** A drag started or ended (input to the target is paused meanwhile). */
    onDragging?: (dragging: boolean) => void;
    /** Where the toolbar (or its pill) rests, in viewport px: the notices keep clear of it. */
    onBox?: (box: { top: number; bottom: number }) => void;
    /** Distance in px the toolbar keeps from the bottom, to clear the on-screen keys. */
    lift?: number | null;
    /** AI clients with access, in words; the AI button is shown while there is one. */
    ai?: string | null;
    /** Open Settings at AI access. */
    onAi?: () => void;
  } = $props();
  const badge = $derived(linkKind && linkKind !== 'direct' ? linkLabel(linkKind) : null);

  let shown = $state(true);
  let fullscreen = $state(false);
  let announce = $state('');
  let barEl = $state<HTMLElement>();
  let pillEl = $state<HTMLButtonElement>();
  let handleEl = $state<HTMLButtonElement>();
  let timer: ReturnType<typeof setTimeout> | undefined;
  let tapTimer: ReturnType<typeof setTimeout> | undefined;
  const doc = typeof document === 'undefined' ? null : (document as Document & { webkitFullscreenEnabled?: boolean });
  const canFullscreen = !!(doc?.fullscreenEnabled || doc?.webkitFullscreenEnabled);
  const pill = $derived(prefs.collapsed || !shown);

  interface Press { id: number; x: number; y: number; from: 'handle' | 'status' | 'pill'; box: DOMRect }
  let press: Press | null = null;
  let drag = $state<{ dx: number; dy: number; centre: { x: number; y: number }; snap: Dock | null; width: number; height: number } | null>(null);

  // The viewport and the drawn sizes: a free position is kept on screen through resize and rotation.
  let view = $state({ width: 0, height: 0 });
  let insets = $state({ top: 0, right: 0, bottom: 0, left: 0 });
  let barW = $state(0);
  let barH = $state(0);
  let pillW = $state(0);
  let pillH = $state(0);
  function measure() {
    view = { width: window.innerWidth, height: window.innerHeight };
    const probe = document.createElement('div');
    probe.style.cssText = 'position:fixed;visibility:hidden;padding:var(--sat) var(--sar) var(--sab) var(--sal)';
    document.body.appendChild(probe);
    const s = getComputedStyle(probe);
    const px = (v: string) => parseFloat(v) || 0;
    insets = { top: px(s.paddingTop), right: px(s.paddingRight), bottom: px(s.paddingBottom), left: px(s.paddingLeft) };
    probe.remove();
  }
  const area = $derived<Area>({
    left: MARGIN + insets.left,
    top: MARGIN + insets.top,
    right: view.width - MARGIN - insets.right,
    bottom: view.height - (lift ?? MARGIN + insets.bottom),
  });
  const size = $derived(prefs.collapsed ? { width: pillW, height: pillH } : { width: barW, height: barH });
  $effect(() => {
    if (!view.height || !size.height) return;
    const c = centreOf(prefs, view, area, size);
    onBox({ top: c.y - size.height / 2, bottom: c.y + size.height / 2 });
  });
  /** A free box's corner, from its own size (the bar and the pill share the centre). */
  function freeAt(width: number, height: number): { left: string; top: string } | null {
    if (prefs.mode !== 'free' || !view.width) return null;
    const c = centreOf(prefs, view, area, { width, height });
    return { left: `${c.x - width / 2}px`, top: `${c.y - height / 2}px` };
  }
  const barAt = $derived(freeAt(barW, barH));
  const pillAt = $derived(freeAt(pillW, pillH));

  function wake() {
    shown = true;
    clearTimeout(timer);
    timer = setTimeout(function hide() {
      // A keyboard user inside the bar, or a drag, keeps it.
      if (press || barEl?.querySelector(':focus-visible')) timer = setTimeout(hide, 3500);
      else shown = keep;
    }, 3500);
  }
  $effect(() => {
    if (keep) shown = true;
    else wake();
  });
  function onPointer(e: PointerEvent) {
    if (press || prefs.collapsed) return;
    const el = shown ? barEl : pillEl;
    if (!el) return;
    // A tap on the pill is the pill's own (revealing here would take it away before the tap ends).
    if (e.type === 'pointerdown' && !shown && el.contains(e.target as Node)) return;
    if (revealHit({ x: e.clientX, y: e.clientY }, el.getBoundingClientRect())) wake();
  }

  async function setPrefs(p: ToolbarPrefs, focus = false) {
    if (p.collapsed !== prefs.collapsed) announce = p.collapsed ? 'Toolbar collapsed' : 'Toolbar expanded';
    else announce = p.mode === 'dock' ? `Toolbar at the ${dockText(p.dock)}` : 'Toolbar moved';
    onPrefs(p);
    wake();
    if (focus) {
      await tick();
      (p.collapsed ? pillEl : handleEl)?.focus({ preventScroll: true });
    }
  }
  const toggle = (focus = false) => setPrefs({ ...prefs, collapsed: !prefs.collapsed }, focus);
  function expand(focus = false) {
    if (prefs.collapsed) void setPrefs({ ...prefs, collapsed: false }, focus);
    else {
      wake();
      if (focus) void tick().then(() => handleEl?.focus({ preventScroll: true }));
    }
  }
  /** The handle: a tap collapses (after the time a second tap could come), a double tap resets. */
  function tapHandle() {
    if (tapTimer !== undefined) {
      clearTimeout(tapTimer);
      tapTimer = undefined;
      void setPrefs({ ...DEFAULT_TOOLBAR });
      return;
    }
    tapTimer = setTimeout(() => {
      tapTimer = undefined;
      void toggle();
    }, 300);
  }

  function down(e: PointerEvent, from: Press['from']) {
    if (e.button !== 0 || press) return;
    const el = e.currentTarget as HTMLElement;
    const box = (from === 'pill' ? el : barEl!).getBoundingClientRect();
    press = { id: e.pointerId, x: e.clientX, y: e.clientY, from, box };
    el.setPointerCapture?.(e.pointerId);
  }
  function move(e: PointerEvent) {
    if (!press || e.pointerId !== press.id) return;
    const dx = e.clientX - press.x;
    const dy = e.clientY - press.y;
    if (!drag && !isDrag(dx, dy)) return;
    if (!drag) {
      measure();
      onDragging(true);
    }
    const { box } = press;
    const from = { x: box.left + box.width / 2, y: box.top + box.height / 2 };
    const centre = clampCentre({ x: from.x + dx, y: from.y + dy }, area, box);
    drag = { dx: centre.x - from.x, dy: centre.y - from.y, centre, snap: snapDock(centre, area, box), width: box.width, height: box.height };
  }
  /** `up`: a release (snap or tap); else the drag is abandoned. */
  function end(e: PointerEvent, up: boolean) {
    if (!press || e.pointerId !== press.id) return;
    const { from } = press;
    const d = drag;
    press = null;
    drag = null;
    if (d) {
      onDragging(false);
      if (up) void setPrefs(released(d.centre, view, area, d, prefs.collapsed));
      else wake();
    } else if (up) {
      if (from === 'handle') tapHandle();
      else if (from === 'pill') expand();
      else wake();
    }
  }
  const dragging = (from: Press['from']) => ({
    onpointerdown: (e: PointerEvent) => down(e, from),
    onpointermove: move,
    onpointerup: (e: PointerEvent) => end(e, true),
    onpointercancel: (e: PointerEvent) => end(e, false),
    onlostpointercapture: (e: PointerEvent) => end(e, false),
  });

  // The handle's and the pill's keys stay in the page: they are not typed on the target.
  function onKey(e: KeyboardEvent) {
    // The arrows move from the nearest dock when the toolbar is free.
    const at = prefs.mode === 'dock' ? prefs.dock : nearestDock(centreOf(prefs, view, area, size), area, size);
    const to = nextDock(at, e.key);
    const activate = e.key === 'Enter' || e.key === ' ';
    if (!to && !activate) return;
    e.preventDefault();
    e.stopPropagation();
    if (to) void setPrefs({ mode: 'dock', dock: to, collapsed: prefs.collapsed }, true);
    else if (!e.repeat) {
      if (pill) expand(true);
      else void toggle(true);
    }
  }
  function onKeyUp(e: KeyboardEvent) {
    if (e.key !== 'Enter' && e.key !== ' ' && !nextDock('tc', e.key)) return;
    e.preventDefault();
    e.stopPropagation();
  }

  async function toggleFullscreen() {
    const root = document.documentElement as HTMLElement & { webkitRequestFullscreen?: () => Promise<void> };
    const d = document as Document & { webkitExitFullscreen?: () => void; webkitFullscreenElement?: Element };
    if (d.fullscreenElement || d.webkitFullscreenElement) {
      await (d.exitFullscreen?.() ?? d.webkitExitFullscreen?.());
    } else {
      await (root.requestFullscreen?.() ?? root.webkitRequestFullscreen?.());
    }
  }
  onMount(() => {
    measure();
    window.addEventListener('resize', measure);
    wake();
    const fs = () => (fullscreen = !!(document.fullscreenElement || (document as any).webkitFullscreenElement));
    window.addEventListener('pointermove', onPointer, { passive: true });
    window.addEventListener('pointerdown', onPointer, { passive: true });
    document.addEventListener('fullscreenchange', fs);
    document.addEventListener('webkitfullscreenchange', fs);
    return () => {
      clearTimeout(timer);
      clearTimeout(tapTimer);
      if (drag) onDragging(false);
      window.removeEventListener('resize', measure);
      window.removeEventListener('pointermove', onPointer);
      window.removeEventListener('pointerdown', onPointer);
      document.removeEventListener('fullscreenchange', fs);
      document.removeEventListener('webkitfullscreenchange', fs);
    };
  });
  const place = (d: Dock) => `${d[0] === 't' ? 'top' : 'bottom'} col-${d[1]}`;
  const at = $derived(prefs.mode === 'dock' ? place(prefs.dock) : 'free');
  const moved = $derived(drag ? `translate(${drag.dx}px, ${drag.dy}px)` : null);
</script>

{#if drag?.snap}
  <div class="ghost dock {place(drag.snap)}" data-testid="toolbar-ghost" style:width="{drag.width}px" style:height="{drag.height}px" style:--lift={lift === null ? null : `${lift}px`} aria-hidden="true"></div>
{/if}
{#if pill}
  <button
    bind:this={pillEl}
    bind:offsetWidth={pillW}
    bind:offsetHeight={pillH}
    class="pill dock {at}"
    style:left={pillAt?.left}
    style:top={pillAt?.top}
    style:--lift={lift === null ? null : `${lift}px`}
    style:transform={moved}
    aria-label={ai ? `Show toolbar. ${ai}` : 'Show toolbar'}
    title="Show toolbar (drag to move)"
    data-testid="toolbar-pill"
    {...dragging('pill')}
    onclick={(e) => e.detail === 0 && expand(true)}
    onkeydown={onKey}
    onkeyup={onKeyUp}
  >
    <span class="grip" aria-hidden="true">⋮⋮</span><i class={tone}></i>{#if ai}<b class="ai-mark">AI</b>{/if}
  </button>
{/if}
<div
  bind:this={barEl}
  bind:offsetWidth={barW}
  bind:offsetHeight={barH}
  class="bar dock {at}"
  style:left={barAt?.left}
  style:top={barAt?.top}
  class:hidden={pill}
  class:dragging={!!drag}
  style:--lift={lift === null ? null : `${lift}px`}
  style:transform={moved}
  role="group"
  aria-label="Remote screen"
  onfocusin={wake}
  onpointerenter={wake}
>
  <button
    bind:this={handleEl}
    class="handle"
    aria-label="Move toolbar"
    title="Drag to move; tap to collapse; double-tap to reset"
    data-testid="toolbar-handle"
    {...dragging('handle')}
    onclick={(e) => e.detail === 0 && void toggle(true)}
    onkeydown={onKey}
    onkeyup={onKeyUp}>⋮⋮</button>
  <span class="status" title={status} role="presentation" {...dragging('status')}><i class={tone}></i><span>{status}</span></span>
  {#if badge}<span class="link {linkKind}" title={badge.title} data-testid="link-badge">{badge.text}</span>{/if}
  <span class="sp"></span>
  {@render extra?.()}
  {#if ai}
    <button class="ai" onclick={onAi} aria-label={ai} aria-haspopup="dialog" title="{ai}: see Settings > AI access" data-testid="ai-button"><b>AI</b></button>
  {/if}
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
<span class="sr" aria-live="polite">{announce}</span>

<style>
  .dock { position: absolute; z-index: 5; }
  .top { top: calc(8px + var(--sat)); }
  .bottom { bottom: var(--lift, calc(8px + var(--sab))); }
  .col-l { left: calc(8px + var(--sal)); }
  .col-c { left: 50%; translate: -50% 0; }
  .col-r { right: calc(8px + var(--sar)); }
  .free { left: 0; top: 0; }
  .bar, .pill, .ghost { --tb: 36px; }
  @media (any-pointer: coarse) { .bar, .pill, .ghost { --tb: 44px; } }
  .bar, .pill {
    background: color-mix(in srgb, var(--panel) 90%, transparent);
    backdrop-filter: blur(12px);
    -webkit-backdrop-filter: blur(12px);
    border: 1px solid var(--line);
    box-shadow: var(--shadow);
    user-select: none;
    -webkit-user-select: none;
  }
  .bar {
    width: max-content;
    max-width: calc(100vw - 16px - var(--sal) - var(--sar));
    display: flex;
    align-items: center;
    padding: 2px 4px;
    border-radius: 12px;
    transition: opacity 0.18s, visibility 0.18s;
  }
  .bar.hidden { opacity: 0; visibility: hidden; pointer-events: none; }
  .bar.dragging, .pill:active { cursor: grabbing; }
  .ghost { border: 1.5px dashed var(--accent); border-radius: 12px; opacity: 0.6; pointer-events: none; }
  .sp { flex: 1 0 4px; }
  .status { flex: 0 1 auto; display: flex; align-items: center; align-self: stretch; gap: 6px; min-width: 8px; padding: 0 2px; font-size: 0.75rem; color: var(--muted); cursor: grab; touch-action: none; }
  .status span { max-width: 11rem; overflow: hidden; text-overflow: ellipsis; white-space: nowrap; }
  .link {
    flex: 0 1 auto;
    min-width: 0;
    margin-left: 4px;
    padding: 0 6px;
    border: 1px solid var(--line);
    border-radius: 999px;
    font-size: 0.7rem;
    color: var(--muted);
    white-space: nowrap;
    overflow: hidden;
    text-overflow: ellipsis;
  }
  .link.remote { border-color: var(--accent); color: var(--text); }
  .link.unreachable { border-color: var(--danger); }
  i { flex: none; width: 8px; height: 8px; border-radius: 50%; background: var(--muted); }
  i.ok { background: var(--ok); }
  i.warn { background: var(--warn); }
  i.bad { background: var(--danger); }
  button {
    flex: none;
    width: var(--tb, 36px);
    height: var(--tb, 36px);
    display: grid;
    place-items: center;
    padding: 0;
    background: none;
    border: 0;
    border-radius: 9px;
    color: var(--muted);
    cursor: pointer;
  }
  button:hover { background: var(--panel-2); color: var(--text); }
  /* The buttons of other components (the `extra` slot) take the same size. */
  .bar :global(button) { width: var(--tb); height: var(--tb); }
  .bar .handle { width: calc(var(--tb) - 12px); cursor: grab; touch-action: none; font-size: 0.95rem; letter-spacing: -2px; }
  .ai b, .ai-mark { padding: 1px 6px; border-radius: 6px; background: var(--ai); color: var(--ai-text); font-size: 0.75rem; font-weight: 700; }
  .ai, .pill { --ai: #f2903d; --ai-text: #1b1007; }
  @media (prefers-color-scheme: light) { .ai, .pill { --ai: #c2570c; --ai-text: #fff; } }
  .pill {
    width: auto;
    min-width: var(--tb);
    height: var(--tb);
    display: flex;
    align-items: center;
    justify-content: center;
    gap: 6px;
    padding: 0 12px;
    border-radius: 999px;
    border: 1px solid var(--line);
    opacity: 0.85;
    touch-action: none;
  }
  .pill:hover { background: var(--panel); }
  .pill .grip { font-size: 0.85rem; letter-spacing: -2px; }
  svg { width: 20px; height: 20px; fill: none; stroke: currentColor; stroke-width: 1.8; stroke-linecap: round; stroke-linejoin: round; }
  .bar :global(svg) { width: 20px; height: 20px; }
  .sr { position: absolute; width: 1px; height: 1px; overflow: hidden; clip-path: inset(50%); white-space: nowrap; }
  /* A narrow phone: the bar spans the screen (only top and bottom differ) and the buttons share it. */
  @media (max-width: 480px) {
    .bar.dock { left: calc(8px + var(--sal)); right: calc(8px + var(--sar)); width: auto; translate: none; }
    .ghost.dock { left: 8px; right: 8px; width: auto !important; translate: none; }
    .bar :global(button) { flex: 1 1 36px; width: auto; min-width: 0; max-width: var(--tb); }
    .bar .handle { flex: 0 0 30px; }
    .status { flex: 0 100 auto; overflow: hidden; }
    .sp { flex-basis: 0; }
  }
</style>
