<!--
  SPDX-License-Identifier: GPL-3.0-only
  SPDX-FileCopyrightText: 2026 Ahmet OZER
-->
<script lang="ts">
  // Toolbar button with the keyboard and mouse lights (kvmd meanings, see lib/hidstatus.ts).
  // A tap opens the Settings panel at its Input section, which says it all in words.
  import type { ControlState } from '../lib/control';
  import { hidIndicators, type Led } from '../lib/hidstatus';

  let { control, onOpen }: { control: ControlState; onOpen: () => void } = $props();

  const ind = $derived(hidIndicators(control.open, control.hid, control.helper ?? null));
  const title = $derived(`${ind.keyboard.detail}. ${ind.mouse.detail}.`);
  const ledName: Record<Led, string> = { green: 'green', yellow: 'yellow', red: 'red', gray: 'gray' };
</script>

<button class="hidbtn" onclick={onOpen} aria-label={`Keyboard and mouse: ${ind.keyboard.label}, ${ind.mouse.label}. Open input settings`} {title}>
  <span class="pair" aria-hidden="true">
    <span><b>K</b><i class="led {ledName[ind.keyboard.led]}"></i></span>
    <span><b>M</b><i class="led {ledName[ind.mouse.led]}"></i></span>
  </span>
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
  .pair { display: grid; gap: 3px; }
  .pair span { display: flex; align-items: center; gap: 4px; font: 600 0.68rem/1 var(--mono); }
  .pair b { font-weight: 600; }
  /* Shape as well as colour: green circle, yellow diamond, red square, gray ring. */
  .led { flex: none; width: 9px; height: 9px; border-radius: 50%; display: inline-block; }
  .led.green { background: var(--ok); }
  .led.yellow { background: var(--warn); border-radius: 1px; transform: rotate(45deg) scale(0.9); }
  .led.red { background: var(--danger); border-radius: 1px; }
  .led.gray { border: 1.5px solid var(--muted); }
</style>
