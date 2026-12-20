<!--
  SPDX-License-Identifier: GPL-3.0-only
  SPDX-FileCopyrightText: 2026 Ahmet OZER
-->
<script lang="ts">
  // On-screen keys: sticky modifiers, Esc/Tab, arrows, function keys, shortcuts, system keyboard.
  // Buttons keep focus where it is (pointerdown is cancelled) so the system keyboard stays open.
  import type { InputController } from '../lib/input';
  import { FUNCTION_KEYS, MAIN_KEYS, MOD_KEYS, NAV_KEYS, SHORTCUTS } from '../lib/input/layout';

  let {
    input,
    height = $bindable(0),
    onPaste,
  }: { input: InputController; height?: number; onPaste: () => void } = $props();

  // svelte-ignore state_referenced_locally
  const mods = input.mods;
  // svelte-ignore state_referenced_locally
  const soft = input.softKeyboard;
  // svelte-ignore state_referenced_locally
  const inset = input.keyboardInset;
  // Wire button ids: 0 left, 1 right, 2 middle. `fill` marks the button on the mouse outline.
  const MOUSE_KEYS = [
    { button: 0, label: 'Left click', fill: 'M6.5 10V9a5.5 5.5 0 0 1 5.5-5.5V10z' },
    { button: 1, label: 'Right click', fill: 'M17.5 10V9A5.5 5.5 0 0 0 12 3.5V10z' },
    { button: 2, label: 'Middle click', fill: 'M11 4v6M13 4v6' },
  ];
  let fn = $state(false);
  let menu = $state(false);
  const keep = (e: Event) => e.preventDefault();
</script>

<div class="bar" style:bottom="{$inset}px" bind:clientHeight={height} role="toolbar" aria-label="On-screen keys">
  {#if menu}
    <div class="menu" role="menu">
      {#each SHORTCUTS as s}
        <button role="menuitem" onpointerdown={keep} onclick={() => { input.chord(s.codes); menu = false; }}>{s.label}</button>
      {/each}
    </div>
  {/if}
  {#if fn}
    <div class="row">
      {#each FUNCTION_KEYS as k}
        <button onpointerdown={keep} onclick={() => input.press(k.code)}>{k.label}</button>
      {/each}
    </div>
  {/if}
  <div class="row">
    <button class="icon" class:on={$soft} onpointerdown={keep} onclick={() => input.toggleSoftKeyboard()} aria-pressed={$soft} aria-label="System keyboard" title="System keyboard">
      <svg viewBox="0 0 24 24" aria-hidden="true"><rect x="2.5" y="6" width="19" height="12" rx="2" /><path d="M6 10h.01M10 10h.01M14 10h.01M18 10h.01M7 14h10" /></svg>
    </button>
    {#each MAIN_KEYS as k}
      <button onpointerdown={keep} onclick={() => input.press(k.code)} title={k.title}>{k.label}</button>
    {/each}
    <span class="sep"></span>
    {#each MOUSE_KEYS as m}
      <button class="icon" onpointerdown={keep} onclick={() => input.click(m.button)} aria-label={m.label} title="{m.label} at the pointer">
        <svg viewBox="0 0 24 24" aria-hidden="true">
          <rect x="6" y="2.5" width="12" height="19" rx="6" />
          <path d="M6 10h12M12 2.5V10" />
          <path class="fill" d={m.fill} />
        </svg>
      </button>
    {/each}
    <span class="sep"></span>
    {#each MOD_KEYS as k}
      <button
        class="mod"
        class:once={$mods[k.code] === 'once'}
        class:locked={$mods[k.code] === 'locked'}
        aria-pressed={$mods[k.code] !== 'off'}
        title={k.title ?? `${k.label}: tap for the next key, tap twice to hold`}
        onpointerdown={keep}
        onclick={() => input.tapModifier(k.code)}>{k.label}{#if $mods[k.code] === 'locked'}<i aria-hidden="true">&#128274;</i>{/if}</button>
    {/each}
    <span class="sep"></span>
    {#each NAV_KEYS as k}
      <button onpointerdown={keep} onclick={() => input.press(k.code)} title={k.title}>{k.label}</button>
    {/each}
    <span class="sep"></span>
    <button class:on={fn} aria-pressed={fn} onpointerdown={keep} onclick={() => (fn = !fn)}>Fn</button>
    <button class:on={menu} aria-haspopup="menu" aria-expanded={menu} onpointerdown={keep} onclick={() => (menu = !menu)}>Keys</button>
    <button onpointerdown={keep} onclick={onPaste} title="Type the clipboard text on the target">Paste</button>
  </div>
</div>

<style>
  .bar {
    position: fixed;
    left: 0;
    right: 0;
    padding: 6px calc(8px + var(--sar)) calc(6px + var(--sab)) calc(8px + var(--sal));
    background: color-mix(in srgb, var(--panel) 94%, transparent);
    border-top: 1px solid var(--line);
    z-index: 6;
    user-select: none;
    -webkit-user-select: none;
    touch-action: pan-x;
  }
  .row { display: flex; gap: 4px; overflow-x: auto; scrollbar-width: none; padding: 2px 0; }
  .row::-webkit-scrollbar { display: none; }
  button {
    flex: none;
    min-width: 44px;
    height: 44px;
    padding: 0 10px;
    background: var(--panel-2);
    border: 1px solid var(--line);
    border-radius: 9px;
    color: var(--text);
    font-size: 0.875rem;
    cursor: pointer;
  }
  button:active { background: var(--line); }
  button.on, button.once { color: var(--accent); border-color: var(--accent); }
  button.locked { background: var(--accent); color: var(--accent-text); border-color: var(--accent); }
  button i { font-style: normal; font-size: 0.7em; margin-left: 3px; }
  .icon { width: 48px; padding: 0; display: grid; place-items: center; }
  svg { width: 24px; height: 24px; fill: none; stroke: currentColor; stroke-width: 1.7; stroke-linecap: round; stroke-linejoin: round; }
  svg .fill { fill: currentColor; }
  .sep { flex: none; width: 6px; }
  .menu {
    position: absolute;
    bottom: calc(100% + 6px);
    right: calc(8px + var(--sar));
    display: grid;
    grid-template-columns: repeat(2, minmax(0, 1fr));
    gap: 4px;
    padding: 6px;
    max-width: calc(100vw - 16px);
    background: var(--panel);
    border: 1px solid var(--line);
    border-radius: 12px;
    box-shadow: var(--shadow);
  }
  .menu button { text-align: left; }
</style>
