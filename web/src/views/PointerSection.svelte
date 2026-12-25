<!--
  SPDX-License-Identifier: GPL-3.0-only
  SPDX-FileCopyrightText: 2026 Ahmet OZER
-->
<script lang="ts">
  // Settings > Input > Pointer: absolute or relative pointer, the relative pointer's lock, and the
  // part of the target's absolute range the captured display covers (several displays), and whether
  // the pointer goes through the picture inside black bars (a mirrored tablet). Kept on the device for
  // every viewer (lib/pointer.ts); the lock is this browser's.
  import type { ControlState } from '../lib/control';
  import type { InputController } from '../lib/input';
  import { FULL, PRESETS, areaFromPixels, areaProblem, presetOf, putPointer, round2, type Area, type BarsMode, type PointerMode } from '../lib/pointer';
  import { barsOn, barsText } from '../lib/bars';
  import HelpTip from './HelpTip.svelte';
  import Fold from './Fold.svelte';

  let { control, input = null }: { control: ControlState; input?: InputController | null } = $props();

  const info = $derived(control.pointer ?? null);
  const area = $derived<Area>(info?.area ?? FULL);
  const preset = $derived(presetOf(area));
  const v = $derived(control.video);
  const bars = $derived(barsOn(info?.content, v && v.width > 0 ? { width: v.width, height: v.height } : null));
  // svelte-ignore state_referenced_locally
  const lock = input?.pointerLock;

  let busy = $state(false);
  let error = $state('');
  let custom = $state(false);
  let draft = $state<Area>([...FULL]);
  let px = $state({ dw: 0, dh: 0, x: 0, y: 0, w: 0, h: 0 });
  const draftProblem = $derived(areaProblem(draft));
  const fromPx = $derived(areaFromPixels({ w: px.dw, h: px.dh }, { x: px.x, y: px.y, w: px.w, h: px.h }));

  async function save(patch: { mode?: PointerMode; area?: Area; bars?: BarsMode }) {
    busy = true;
    error = '';
    const r = await putPointer(patch);
    busy = false;
    if (!r.ok) error = r.error ?? 'Not changed.';
  }

  function pick(id: string) {
    if (id === 'custom') {
      draft = [...area];
      const v = control.video;
      px = { dw: 0, dh: 0, x: 0, y: 0, w: v?.width ?? 0, h: v?.height ?? 0 };
      custom = true;
      return;
    }
    custom = false;
    const p = PRESETS.find((p) => p.id === id);
    if (p) void save({ area: p.area });
  }

  const labels = ['X', 'Y', 'Width', 'Height'];
</script>

<div class="pointer" data-testid="pointer-section">
  <HelpTip label="Pointer">
    {#snippet head()}<span>Pointer</span>{/snippet}
    {#snippet value()}
      <span class="chips" role="radiogroup" aria-label="Pointer">
        {#each [['absolute', 'Absolute'], ['relative', 'Relative']] as [m, name] (m)}
          <button class="chip" role="radio" aria-checked={info?.absolute === (m === 'absolute')} class:sel={info?.absolute === (m === 'absolute')}
            disabled={busy || !info?.switchable} onclick={() => save({ mode: m as PointerMode })} data-testid="pointer-{m}">{name}</button>
        {/each}
      </span>
    {/snippet}
    Absolute puts the target's pointer where you point. Relative moves it by your own mouse's travel, like a
    plain mouse; use it when the target maps the absolute pointer to another display than the captured one.
    The target always has both; the choice is kept on the device for every viewer.
  </HelpTip>
  {#if info && !info.switchable}<p class="why">This device's HID has one kind of pointer ({info.absolute ? 'absolute' : 'relative'}).</p>{/if}

  {#if info && !info.absolute && lock && input}
    <HelpTip label="Lock the pointer on click">
      {#snippet head()}<label for="pointer-lock">Lock the pointer on click</label>{/snippet}
      {#snippet value()}<input id="pointer-lock" type="checkbox" role="switch" checked={$lock} onchange={(e) => input.setPointerLock(e.currentTarget.checked)} data-testid="pointer-lock" />{/snippet}
      On: a click on the picture hides your pointer and hands the mouse to the target until Esc; the target's pointer
      then follows exactly. Off: your pointer stays visible and its moves are sent as they happen, so at the picture's
      edges the two pointers can drift apart (move out and back in to line them up). This browser remembers it.
    </HelpTip>
  {/if}

  {#if info?.bars && info.absolute}
    <HelpTip label="Black bars">
      {#snippet head()}<span>Black bars</span>{/snippet}
      {#snippet value()}
        <span class="chips" role="radiogroup" aria-label="Black bars">
          {#each [['auto', 'Auto'], ['off', 'Off']] as [m, name] (m)}
            <button class="chip" role="radio" aria-checked={info.bars === m} class:sel={info.bars === m}
              disabled={busy} onclick={() => save({ bars: m as BarsMode })} data-testid="pointer-bars-{m}">{name}</button>
          {/each}
        </span>
      {/snippet}
      A tablet or phone mirrored over HDMI fills only part of the captured frame, with black bars beside or above
      it, and takes the absolute pointer over its own screen. Auto: the device finds the bars and puts the pointer
      through the picture inside them, so it lands under yours across the whole width. Off: the whole frame is the
      target's screen (if dark edges of the target's own picture are ever taken for bars).
    </HelpTip>
    <p class="why" data-testid="pointer-bars-now">Now: {barsText(bars)}{bars && info.bars === 'off' ? ' (not used)' : ''}</p>
  {/if}

  <HelpTip label="Captured display">
    {#snippet head()}<label for="pointer-area">Captured display</label>{/snippet}
    {#snippet value()}
      <select id="pointer-area" value={custom ? 'custom' : preset} disabled={busy || !info} onchange={(e) => pick(e.currentTarget.value)} data-testid="pointer-area">
        {#each PRESETS as p (p.id)}<option value={p.id}>{p.label}</option>{/each}
        <option value="custom">Custom…</option>
      </select>
    {/snippet}
    For a target with several displays: where the captured one lies in the target's absolute pointer range. Linux
    spreads that range over all displays. macOS and Windows usually give it to the main display only; if the pointer
    stays on another display whatever you pick, make the captured display the main one on the target (macOS: drag
    the menu bar onto it in Displays › Arrange; Windows: "Make this my main display") and pick Whole range, or use
    Relative.
  </HelpTip>
  {#if !custom && preset === 'custom'}
    <p class="why" data-testid="pointer-area-now">X {area[0]} %, Y {area[1]} %, width {area[2]} %, height {area[3]} %</p>
  {/if}

  {#if custom}
    <div class="grid" data-testid="pointer-custom">
      {#each labels as l, i (l)}
        <label>{l} %<input type="number" min="0" max="100" step="0.01" bind:value={draft[i]} /></label>
      {/each}
    </div>
    <Fold label="From the target's display settings">
      <div class="grid">
        <label>Desktop width px<input type="number" min="0" bind:value={px.dw} /></label>
        <label>Desktop height px<input type="number" min="0" bind:value={px.dh} /></label>
        <label>Display X px<input type="number" min="0" bind:value={px.x} /></label>
        <label>Display Y px<input type="number" min="0" bind:value={px.y} /></label>
        <label>Display width px<input type="number" min="0" bind:value={px.w} /></label>
        <label>Display height px<input type="number" min="0" bind:value={px.h} /></label>
      </div>
      <p class="why">The desktop is the box around all displays as arranged; X and Y are the captured display's top left corner in it.</p>
      <button class="text" disabled={!fromPx} onclick={() => fromPx && (draft = [...fromPx])} data-testid="pointer-from-px">
        {fromPx ? `Use ${fromPx.map(round2).join(', ')} %` : 'Enter the sizes'}
      </button>
    </Fold>
    {#if draftProblem}<p class="err">{draftProblem}</p>{/if}
    <div class="actions">
      <button class="text" onclick={() => (custom = false)}>Cancel</button>
      <button class="text" disabled={busy || !!draftProblem} onclick={async () => { await save({ area: draft.map(round2) as Area }); if (!error) custom = false; }} data-testid="pointer-apply">Apply</button>
    </div>
  {/if}
  {#if error}<p class="err" role="alert">{error}</p>{/if}
</div>

<style>
  .pointer { display: grid; gap: 8px; border-top: 1px solid var(--line); padding-top: 10px; }
  /* The choices sit on the label's line; narrow screens wrap them below it. */
  .pointer :global(.helprow) { flex-wrap: wrap; row-gap: 6px; }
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
  select, input[type='number'] {
    min-height: var(--ctl, 44px);
    padding: 0 8px;
    background: var(--panel-2);
    border: 1px solid var(--line);
    border-radius: 10px;
    color: var(--text);
    font-size: 16px; /* no zoom on focus in iOS */
  }
  input[type='number'] { width: 100%; box-sizing: border-box; }
  .grid { display: grid; grid-template-columns: repeat(2, minmax(0, 1fr)); gap: 6px 8px; }
  .grid label { display: grid; gap: 2px; color: var(--muted); font-size: 0.8rem; }
  .actions { display: grid; grid-template-columns: 1fr 1fr; gap: 8px; }
  button.text {
    min-height: var(--ctl, 44px);
    padding: 0 12px;
    background: var(--panel-2);
    border: 1px solid var(--line);
    border-radius: 10px;
    color: var(--text);
    font: inherit;
    cursor: pointer;
  }
  button.text:disabled { opacity: 0.6; cursor: default; }
  .why { margin: 0; color: var(--muted); font-size: 0.8rem; }
  .err { margin: 0; color: var(--danger); font-size: 0.8rem; }
</style>
