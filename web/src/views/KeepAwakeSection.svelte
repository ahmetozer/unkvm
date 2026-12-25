<!--
  SPDX-License-Identifier: GPL-3.0-only
  SPDX-FileCopyrightText: 2026 Ahmet OZER
-->
<script lang="ts">
  // Settings > Input > Keep awake: Off / While streaming / Always, the idle time, and (advanced) the
  // circle's size and speed. Kept on the device for every viewer (lib/keepawake.ts).
  import type { ControlState } from '../lib/control';
  import { MODES, putKeepAwake, settingsProblem, shownInfo, statusNews, statusText, type KeepAwakeInfo, type KeepAwakeSettings } from '../lib/keepawake';
  import HelpTip from './HelpTip.svelte';
  import Fold from './Fold.svelte';

  let { control }: { control: ControlState } = $props();

  const pushed = $derived(control.keepAwake ?? null);
  // The device's answer to our last change, shown until a newer `keep_awake` message arrives.
  let put = $state<{ info: KeepAwakeInfo; after: KeepAwakeInfo | null } | null>(null);
  const info = $derived(shownInfo(pushed, put));
  const line = $derived(statusText(info));

  let busy = $state(false);
  let error = $state('');

  async function save(patch: Partial<KeepAwakeSettings>) {
    const p = settingsProblem({ ...info, ...patch });
    if (p) {
      error = p;
      return;
    }
    busy = true;
    error = '';
    const r = await putKeepAwake(patch);
    busy = false;
    if (r.ok && r.info) put = { info: r.info, after: pushed };
    if (!r.ok) error = r.error ?? 'Not changed.';
  }

  // A number field: saved when it is left or Enter is pressed, if it changed.
  function num(key: keyof KeepAwakeSettings, v: string) {
    const n = Number(v);
    if (info && n !== info[key]) void save({ [key]: n });
  }
</script>

<div class="keep" data-testid="keep-awake-section">
  <HelpTip label="Keep awake">
    {#snippet head()}<span>Keep awake</span>{/snippet}
    {#snippet value()}
      <span class="chips" role="radiogroup" aria-label="Keep awake">
        {#each MODES as m (m.id)}
          <button class="chip" role="radio" aria-checked={info?.mode === m.id} class:sel={info?.mode === m.id}
            disabled={busy || !info} onclick={() => save({ mode: m.id })} data-testid="keep-awake-{m.id}">{m.name}</button>
        {/each}
      </span>
    {/snippet}
    <p>After a while without input the device moves the target's pointer in a tiny circle, so the target does not sleep.
    Any key, click or move stops it at once and puts the pointer back.</p>
    <p>{#each MODES as m, i (m.id)}{i ? '; ' : ''}{m.name}: {m.sub}{/each}. Always also works with no browser open.</p>
  </HelpTip>
  <!-- "Off." under the Off button, or the idle time that the field below shows, says nothing new. -->
  {#if statusNews(info)}<p class="why" class:on={info?.status.active} data-testid="keep-awake-status" role="status">{line}</p>{/if}
  {#if info?.status.active}<p class="why" data-testid="keep-awake-paused-hint">Input is paused while Settings is open: close it, then any touch, click or key stops the circling.</p>{/if}

  <HelpTip label="Idle time">
    {#snippet head()}<label for="keep-awake-idle">Start after idle, s</label>{/snippet}
    {#snippet value()}
      <input id="keep-awake-idle" type="number" min="1" max="86400" step="1" value={info?.idle_secs ?? 10}
        disabled={busy || !info} onchange={(e) => num('idle_secs', e.currentTarget.value)} data-testid="keep-awake-idle" />
    {/snippet}
    Seconds without any key, click, move or wheel from any viewer before the circling starts.
  </HelpTip>

  <Fold label="Advanced" summary="circle size and speed" testid="keep-awake-advanced">
    <div class="grid">
      <label>Radius px<input type="number" min="1" max="50" step="1" value={info?.radius ?? 3} disabled={busy || !info}
        onchange={(e) => num('radius', e.currentTarget.value)} data-testid="keep-awake-radius" /></label>
      <label>One circle, ms<input type="number" min="200" max="60000" step="100" value={info?.period_ms ?? 2000} disabled={busy || !info}
        onchange={(e) => num('period_ms', e.currentTarget.value)} /></label>
      <label>A move every, ms<input type="number" min="20" max="1000" step="10" value={info?.interval_ms ?? 80} disabled={busy || !info}
        onchange={(e) => num('interval_ms', e.currentTarget.value)} /></label>
    </div>
  </Fold>
  {#if error}<p class="err" role="alert">{error}</p>{/if}
</div>

<style>
  .keep { display: grid; gap: 8px; border-top: 1px solid var(--line); padding-top: 10px; }
  /* The choices sit on the label's line; narrow screens wrap them below it. */
  .keep :global(.helprow) { flex-wrap: wrap; row-gap: 6px; }
  .chips { display: inline-flex; flex-wrap: wrap; justify-content: flex-end; gap: 6px; }
  .chips .chip { justify-items: center; text-align: center; padding: 6px 12px; font-size: 0.85rem; }
  .chip {
    min-height: var(--ctl, 44px);
    padding: 8px 10px;
    display: grid;
    justify-items: start;
    text-align: left;
    background: var(--panel-2);
    border: 1px solid var(--line);
    border-radius: 10px;
    color: var(--text);
    font: inherit;
    cursor: pointer;
  }
  .chip:disabled { opacity: 0.6; cursor: default; }
  .chip.sel { border-color: var(--accent); color: var(--accent); }
  input[type='number'] {
    min-height: var(--ctl, 44px);
    width: 100%;
    box-sizing: border-box;
    padding: 0 8px;
    background: var(--panel-2);
    border: 1px solid var(--line);
    border-radius: 10px;
    color: var(--text);
    font-size: 16px; /* no zoom on focus in iOS */
  }
  #keep-awake-idle { width: 7em; }
  .grid { display: grid; grid-template-columns: repeat(3, minmax(0, 1fr)); gap: 6px 8px; }
  .grid label { display: grid; gap: 2px; color: var(--muted); font-size: 0.8rem; }
  .why { margin: 0; color: var(--muted); font-size: 0.8rem; }
  .why.on { color: var(--accent); }
  .err { margin: 0; color: var(--danger); font-size: 0.8rem; }
</style>
