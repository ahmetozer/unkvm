<!--
  SPDX-License-Identifier: GPL-3.0-only
  SPDX-FileCopyrightText: 2026 Ahmet OZER
-->
<script lang="ts">
  // A small "?" button that shows an explanation inline, right below the setting it belongs to.
  // Inline (not a floating popover) so it works the same on a phone, an iPad and in a scrolling
  // panel: nothing to position, nothing to clip, nothing to dismiss by tapping elsewhere. The
  // text stays in the page (hidden) so the button's aria-controls points at something real.
  //
  //   <HelpTip label="Capture mode">Explanation...</HelpTip>
  //     the button and the text, as siblings (put it in a flex-wrap or grid row of your own)
  //   <HelpTip label="Capture mode" head={cap} value={now}>Explanation...</HelpTip>
  //     a row: head content, the "?", and (right-aligned) the value or control; text below it
  //
  // The hit area is 36 px; the drawn button is 20 px, so it costs no row height.
  import type { Snippet } from 'svelte';
  import { onDestroy } from 'svelte';
  import { noteClosed, noteOpened } from '../lib/helptip';

  let {
    label,
    head,
    value,
    children,
  }: {
    /** What the help is about; the button's accessible name is "Help: <label>". */
    label: string;
    /** Left part of the row (a caption or a label), the "?" follows it. */
    head?: Snippet;
    /** Right part of the row: a live value or a control. */
    value?: Snippet;
    children: Snippet;
  } = $props();

  const id = $props.id();
  let open = $state(false);
  const close = () => (open = false);

  function toggle() {
    open = !open;
    if (open) noteOpened(close);
    else noteClosed(close);
  }
  // Outside the Settings panel (which handles Escape itself, in the capture phase) Escape closes it.
  $effect(() => {
    if (!open) return;
    const onKey = (e: KeyboardEvent) => {
      if (e.key === 'Escape') close();
    };
    window.addEventListener('keydown', onKey);
    return () => window.removeEventListener('keydown', onKey);
  });
  onDestroy(() => noteClosed(close));
</script>

{#snippet button()}
  <button type="button" class="helpq" class:on={open} aria-label={`Help: ${label}`} aria-expanded={open} aria-controls={`${id}-text`} onclick={toggle}>
    <span aria-hidden="true">?</span>
  </button>
{/snippet}

{#if head || value}
  <div class="helprow">
    {#if head}{@render head()}{/if}
    {@render button()}
    {#if value}<span class="helpvalue">{@render value()}</span>{/if}
  </div>
{:else}
  {@render button()}
{/if}
<div class="helptext" id={`${id}-text`} hidden={!open} data-testid="help-text">{@render children()}</div>

<style>
  .helprow { display: flex; align-items: center; gap: 6px; min-width: 0; color: var(--muted); }
  .helpvalue :global(b) { color: var(--text); font-weight: 600; }
  .helprow > :global(span:not(.helpvalue)) { white-space: nowrap; }
  .helpvalue { margin-left: auto; min-width: 0; display: inline-flex; align-items: center; text-align: right; }
  .helpq {
    flex: none;
    box-sizing: border-box;
    width: 36px;
    height: 36px;
    margin: -8px;
    padding: 0;
    display: inline-grid;
    place-items: center;
    background: none;
    border: 0;
    color: var(--muted);
    font: inherit;
    cursor: pointer;
    -webkit-tap-highlight-color: transparent;
  }
  .helpq span {
    width: 20px;
    height: 20px;
    display: grid;
    place-items: center;
    border: 1px solid var(--line);
    border-radius: 50%;
    background: var(--panel-2);
    font-size: 0.75rem;
    font-weight: 600;
    line-height: 1;
  }
  .helpq:hover span { color: var(--text); }
  .helpq.on span { color: var(--accent); border-color: var(--accent); }
  .helpq:focus-visible { outline: 2px solid var(--accent); outline-offset: -4px; border-radius: 50%; }
  .helptext {
    flex: 0 0 100%;
    grid-column: 1 / -1;
    margin: 0;
    padding: 2px 0 2px 10px;
    border-left: 2px solid var(--line);
    color: var(--muted);
    font-size: 0.8rem;
    line-height: 1.4;
  }
  .helptext[hidden] { display: none; }
  .helptext :global(p) { margin: 0 0 6px; }
  .helptext :global(p:last-child) { margin-bottom: 0; }
</style>
