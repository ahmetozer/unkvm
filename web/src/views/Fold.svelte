<!--
  SPDX-License-Identifier: GPL-3.0-only
  SPDX-FileCopyrightText: 2026 Ahmet OZER
-->
<script lang="ts">
  // A line that opens what is rarely needed: live figures, device details, advanced numbers.
  // Closed by default. A plain button (aria-expanded, aria-controls), not <details>: the Settings
  // panel's Tab rule only knows buttons and fields. The content stays in the page (hidden), like
  // HelpTip's text, so nothing is fetched or built on opening.
  //
  //   <Fold label="Details" summary="Opus 64 kbit/s">...</Fold>
  //
  // `summary` is the one figure worth seeing without opening it (muted, right-aligned).
  import type { Snippet } from 'svelte';

  let {
    label,
    summary = '',
    warn = false,
    open = $bindable(false),
    testid = undefined,
    children,
  }: {
    label: string;
    /** Shown on the closed and the open line, after the label. */
    summary?: string;
    /** The summary names a problem. */
    warn?: boolean;
    open?: boolean;
    testid?: string;
    children: Snippet;
  } = $props();

  const id = $props.id();
</script>

<div class="fold">
  <button type="button" class="foldbtn" aria-expanded={open} aria-controls={`${id}-body`} onclick={() => (open = !open)} data-testid={testid}>
    <svg viewBox="0 0 12 12" aria-hidden="true" class:open><path d="M4 2l4 4-4 4" /></svg>
    <span class="lbl">{label}</span>
    {#if summary}<span class="sum" class:warn>{summary}</span>{/if}
  </button>
  <div class="foldbody" id={`${id}-body`} hidden={!open}>{@render children()}</div>
</div>

<style>
  .fold { display: grid; grid-template-columns: minmax(0, 1fr); min-width: 0; }
  .foldbtn {
    display: flex;
    align-items: center;
    gap: 6px;
    min-width: 0;
    min-height: 36px;
    margin: -4px 0;
    padding: 0;
    background: none;
    border: 0;
    border-radius: 6px;
    color: var(--muted);
    font: inherit;
    font-size: 0.85rem;
    text-align: left;
    cursor: pointer;
    -webkit-tap-highlight-color: transparent;
  }
  .foldbtn:hover .lbl { color: var(--text); }
  .foldbtn:focus-visible { outline: 2px solid var(--accent); outline-offset: 0; }
  svg { flex: none; width: 12px; height: 12px; fill: none; stroke: currentColor; stroke-width: 1.6; stroke-linecap: round; stroke-linejoin: round; transition: transform 0.12s; }
  svg.open { transform: rotate(90deg); }
  .lbl { flex: none; }
  .sum { margin-left: auto; min-width: 0; overflow: hidden; text-overflow: ellipsis; white-space: nowrap; font-size: 0.8rem; font-variant-numeric: tabular-nums; }
  .sum.warn { color: var(--warn); }
  .foldbody { display: grid; grid-template-columns: minmax(0, 1fr); gap: 8px; padding: 8px 0 2px 18px; min-width: 0; }
  .foldbody[hidden] { display: none; }
  /* Figures inside: label and value lines (<dl class="figs">). */
  .foldbody :global(dl.figs) { display: grid; grid-template-columns: max-content minmax(0, 1fr); gap: 3px 12px; margin: 0; font-size: 0.82rem; line-height: 1.4; }
  .foldbody :global(dl.figs dt) { color: var(--muted); }
  .foldbody :global(dl.figs dd) { margin: 0; overflow-wrap: anywhere; font-variant-numeric: tabular-nums; }
  .foldbody :global(dl.figs dd.warn) { color: var(--warn); }
  .foldbody :global(dl.figs dd.bad) { color: var(--danger); }
  .foldbody :global(dl.figs dd.idle) { color: var(--muted); }
  .foldbody :global(dl.figs dd.old) { color: var(--muted); font-style: italic; }
  .foldbody :global(dl.figs dd.mono) { font-family: var(--mono); font-size: 0.78rem; }
  @media (prefers-reduced-motion: reduce) { svg { transition: none; } }
</style>
