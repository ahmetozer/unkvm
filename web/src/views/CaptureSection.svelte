<!--
  SPDX-License-Identifier: GPL-3.0-only
  SPDX-FileCopyrightText: 2026 Ahmet OZER
-->
<script lang="ts">
  // Capture mode: resolution and frame rate of the capture device, from the modes it offers.
  // Applied at once by the server (the capture restarts, viewers stay connected). Below it the
  // device's JPEG quality, where it can be set.
  import { parseCapture, parseQuality, type JpegQuality, captureSummary, modeForSize, rateOptions, shownMode, sizeKey, sizeOptions, type CaptureInfo, type CaptureMode } from '../lib/capturemode';

  // Self-contained: loads the modes from GET /api/video/settings and switches with PUT, so it can
  // be mounted in any panel. `initial` and `onNote` are for tests and for a host that shows notes.
  import { onDestroy, onMount } from 'svelte';
  import HelpTip from './HelpTip.svelte';
  import { sizeShapeLabel } from '../lib/shape';
  import { getSettings, putSettings, saveNote } from '../lib/bandwidth';

  let { initial = null, initialQuality = null, onNote }: { initial?: CaptureInfo | null; initialQuality?: JpegQuality | null; onNote?: (n: string) => void } = $props();
  // svelte-ignore state_referenced_locally
  let loaded = $state<CaptureInfo | null>(initial);
  let busy = $state(false);
  let error = $state('');
  const info = $derived(loaded);
  // svelte-ignore state_referenced_locally
  let quality = $state<JpegQuality | null>(initialQuality);
  // The slider's value while it is being moved.
  let drag = $state<number | null>(null);
  let qualityError = $state('');
  let timer: ReturnType<typeof setTimeout> | undefined;
  // Writes go one after another: the device takes about half a second for one.
  let writing: Promise<void> = Promise.resolve();

  onMount(async () => {
    if (loaded) return;
    try {
      const r = await getSettings();
      loaded = parseCapture(r);
      quality = parseQuality(r);
    } catch {
      /* section stays hidden */
    }
  });
  onDestroy(() => clearTimeout(timer));

  /** Send `v` once the slider has rested (arrow keys change it step by step). */
  function pickQuality(v: number) {
    drag = v;
    clearTimeout(timer);
    timer = setTimeout(() => {
      writing = writing.then(() => sendQuality(v));
    }, 400);
  }

  async function sendQuality(v: number) {
    qualityError = '';
    try {
      const r = await putSettings({ jpeg_quality: v });
      quality = parseQuality(r);
      onNote?.(saveNote(r));
    } catch (e) {
      qualityError = (e as Error).message;
    }
    if (drag === v) drag = null;
  }

  async function onPick(m: CaptureMode) {
    error = '';
    busy = true;
    try {
      const r = await putSettings({ capture: m });
      loaded = parseCapture(r);
      onNote?.(saveNote(r));
    } catch (e) {
      error = (e as Error).message;
      try {
        loaded = parseCapture(await getSettings());
      } catch {
        /* keep what is shown */
      }
    } finally {
      busy = false;
    }
  }

  const shown = $derived(info ? shownMode(info) : { width: 0, height: 0, fps: 0 });
  const key = $derived(sizeKey(shown.width, shown.height));
  const sizes = $derived(info ? sizeOptions(info) : []);
  const rates = $derived(info ? rateOptions(info) : []);

  function pickSize(k: string) {
    const m = info ? modeForSize(info, k, shown.fps) : null;
    if (m) onPick(m);
  }
</script>

{#if info && info.modes.length > 0}
<div class="capture" role="group" aria-label="Capture mode">
  <HelpTip label="Capture mode">
    {#snippet head()}<span>Capture</span>{/snippet}
    {#snippet value()}
      <select aria-label="Resolution" value={key} disabled={busy} onchange={(e) => pickSize(e.currentTarget.value)} data-testid="capture-size">
        {#each sizes as s}<option value={sizeKey(s.width, s.height)}>{sizeShapeLabel(s)}</option>{/each}
      </select>
      <select aria-label="Frame rate" value={shown.fps} disabled={busy} onchange={(e) => onPick({ width: shown.width, height: shown.height, fps: Number(e.currentTarget.value) })} data-testid="capture-fps">
        {#each rates as f}<option value={f}>{f} fps</option>{/each}
      </select>
    {/snippet}
    <p>Resolution and frame rate of the capture device. The shape in brackets is the frame's. The dongle stretches the screen to fill it, so a 4:3 mode squeezes a 16:9 screen; Picture shape below can undo that in the page.</p>
    <p>Smaller or slower capture means less bandwidth and less work for the device, in both video modes.</p>
  </HelpTip>
  <!-- The selects already say what is captured; a line only for what they cannot say. -->
  {#if busy}<p class="why" role="status">Switching the capture...</p>
  {:else if !info.current}<p class="why" role="status" data-testid="capture-summary">{captureSummary(info)}</p>{/if}
  {#if error}<p class="err" role="alert">{error}</p>{:else if info.error}<p class="why">Last change failed: {info.error}</p>{/if}
</div>
{/if}

{#if quality}
{@const q = drag ?? quality.value}
<div class="capture" role="group" aria-label="JPEG quality">
  <HelpTip label="JPEG quality">
    {#snippet head()}<span>JPEG quality</span>{/snippet}
    {#snippet value()}
      <b data-testid="jpeg-quality-value">{q === 0 ? 'device default' : q}</b>
      {#if quality && quality.value !== 0}
        <button type="button" onclick={() => pickQuality(0)}>Default</button>
      {/if}
    {/snippet}
    <p>Quality of the pictures the capture device compresses, 1 to 100. Lower means less bandwidth in Lowest latency, and a coarser picture in both video modes.</p>
    <p>Default leaves the device's own quality; some devices only go back to it when they are re-plugged.</p>
  </HelpTip>
  <input type="range" min="1" max="100" step="1" aria-label="JPEG quality" value={q || 50} oninput={(e) => pickQuality(Number(e.currentTarget.value))} data-testid="jpeg-quality" />
  {#if qualityError}<p class="err" role="alert">{qualityError}</p>{:else if quality.error}<p class="why">{quality.error}</p>{/if}
</div>
{/if}

<style>
  .capture { display: grid; grid-template-columns: minmax(0, 1fr); gap: 8px; }
  .capture :global(.helprow) { flex-wrap: wrap; row-gap: 6px; }
  .capture :global(.helpvalue) { gap: 6px; }
  select { min-height: var(--ctl, 44px); min-width: 0; background: var(--panel-2); color: var(--text); border: 1px solid var(--line); border-radius: 8px; padding: 6px 8px; font: inherit; }
  select:disabled { opacity: 0.6; }
  button { min-height: var(--ctl, 44px); background: var(--panel-2); color: var(--text); border: 1px solid var(--line); border-radius: 8px; padding: 6px 10px; font: inherit; cursor: pointer; }
  input[type='range'] { width: 100%; min-height: var(--ctl, 44px); margin: 0; accent-color: var(--accent); }
  .why { margin: 0; color: var(--muted); font-size: 0.8rem; }
  .err { margin: 0; color: var(--danger); }
</style>
