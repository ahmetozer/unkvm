<!--
  SPDX-License-Identifier: GPL-3.0-only
  SPDX-FileCopyrightText: 2026 Ahmet OZER
-->
<script lang="ts">
  // Settings > Video: mode, presets, bitrate cap, frame rate limit, Auto, the limits of "Lowest
  // latency", the capture mode and the picture shape. The cap / network / encoder figures (from
  // the panel's stats poll) are behind "Live figures"; a line says why the rate is lower than
  // the cap only when it is.
  import {
    fmtKbps,
    matchPreset,
    reasonText,
    SLIDER_MAX,
    SLIDER_MIN,
    type BandwidthView,
    type Settings,
  } from '../lib/bandwidth';
  import type { ModeState, VideoMode } from '../lib/videomode';
  import type { MjpegStats } from '../lib/mjpeg';
  import type { MjpegLimits } from '../lib/mjpegcap';
  import { MODES, RATIOS, defaultShape, type ShapePref } from '../lib/shape';
  import CaptureSection from './CaptureSection.svelte';
  import ViewerLimits from './ViewerLimits.svelte';
  import HelpTip from './HelpTip.svelte';
  import Fold from './Fold.svelte';

  let {
    mode,
    setMode,
    mjpegStats,
    limits,
    setLimits,
    shape = defaultShape,
    setShape = () => {},
    shapeText = 'as captured',
    settings,
    view,
    change,
    onNote,
    remote = false,
    codec = null,
  }: {
    mode: ModeState;
    setMode: (m: VideoMode) => void;
    mjpegStats: MjpegStats;
    limits: MjpegLimits;
    setLimits: (l: MjpegLimits) => void;
    shape: ShapePref;
    setShape: (s: ShapePref) => void;
    shapeText: string;
    settings: Settings | null;
    view: BandwidthView;
    /** `PUT /api/video/settings`; the panel shows errors and the "Not saved" note. */
    change: (patch: { preset?: string; bitrate_kbps?: number; fps_limit?: number; auto?: boolean }) => void;
    onNote: (n: string) => void;
    /** Reached through the remote tunnel. */
    remote?: boolean;
    /** The codec this page receives over WebRTC ("H.264", "VP8"), null while unknown. */
    codec?: string | null;
  } = $props();

  const FPS = [0, 10, 15, 30, 60];
  const preset = $derived(settings ? matchPreset(settings, settings.presets) : null);
  // The slider shows what is being dragged; the server's value when it is let go.
  let drag = $state<number | null>(null);
  const cap = $derived(drag ?? settings?.bitrate_kbps ?? 4000);
</script>

<div class="video">
  {#if mode.available}
    <div class="modes" role="radiogroup" aria-label="Video mode">
      <button class="chip" role="radio" aria-checked={mode.pref === 'h264'} class:sel={mode.pref === 'h264'} onclick={() => setMode('h264')}>
        {codec ? `WebRTC (${codec})` : 'WebRTC'}<small>least bandwidth</small>
      </button>
      <button class="chip" role="radio" aria-checked={mode.pref === 'mjpeg'} class:sel={mode.pref === 'mjpeg'} onclick={() => setMode('mjpeg')}>
        Lowest latency<small>JPEG frames as captured</small>
      </button>
    </div>
  {/if}
  {#if mode.active === 'mjpeg'}
    <ViewerLimits {limits} stats={mjpegStats} onChange={setLimits} {remote} />
  {:else if settings}
    <div class="presets" role="group" aria-label="Presets">
      {#each settings.presets as p}
        <button class="chip" class:sel={preset === p.name} aria-pressed={preset === p.name} onclick={() => change({ preset: p.name })}>
          {p.name}<small>{fmtKbps(p.bitrate_kbps)}{p.fps_limit ? ` · ${p.fps_limit} fps` : ''}</small>
        </button>
      {/each}
    </div>
    <label class="row slider">
      <span>Bitrate cap <b>{fmtKbps(cap)}</b></span>
      <input
        type="range"
        min={SLIDER_MIN}
        max={SLIDER_MAX}
        step="100"
        value={cap}
        oninput={(e) => (drag = Number(e.currentTarget.value))}
        onchange={(e) => {
          change({ bitrate_kbps: Number(e.currentTarget.value) });
          drag = null;
        }}
      />
    </label>
    <label class="row inline">
      <span>Frame rate limit</span>
      <select value={settings.fps_limit} onchange={(e) => change({ fps_limit: Number(e.currentTarget.value) })}>
        {#each FPS as f}<option value={f}>{f === 0 ? 'none' : `${f} fps`}</option>{/each}
        {#if !FPS.includes(settings.fps_limit)}<option value={settings.fps_limit}>{settings.fps_limit} fps</option>{/if}
      </select>
    </label>
    <label class="row inline">
      <span>Auto (follow the network)</span>
      <input type="checkbox" role="switch" checked={settings.auto} onchange={(e) => change({ auto: e.currentTarget.checked })} />
    </label>
  {/if}
  {#if mode.active !== 'mjpeg'}
    <!-- Only what the controls above do not say: the network, not the cap, sets the rate. -->
    {#if view.reason === 'estimate' || view.reason === 'floor'}
      <p class="why" role="status" data-testid="rate-reason">
        {reasonText(view)}{#if view.effectiveKbps !== null}: set to {fmtKbps(view.effectiveKbps)}{/if}
      </p>
    {/if}
    {#if view.sharedLimit}
      <p class="why">{view.viewers} viewers share one encoder; the slowest connection sets the rate for all.</p>
    {/if}
    <Fold label="Live figures" summary={view.measuredKbps === null ? '' : `sending ${fmtKbps(view.measuredKbps)}`} testid="rate-figures">
      <dl class="figs">
        <dt>Cap in force</dt><dd>{fmtKbps(view.capKbps)}{#if view.reason === 'cap'} (your cap){/if}</dd>
        <dt>Network estimate</dt><dd>{fmtKbps(view.estimateKbps)}</dd>
        <dt>Encoder output</dt><dd>{fmtKbps(view.measuredKbps)}</dd>
      </dl>
    </Fold>
  {/if}
  <div class="sub">
    <CaptureSection {onNote} />
    <div class="shape" data-testid="picture-shape">
      <HelpTip label="Picture shape">
        {#snippet head()}<span>Picture shape</span>{/snippet}
        {#snippet value()}
          <span class="shapes" role="radiogroup" aria-label="Picture shape">
            {#each MODES as o}
              <button class="chip seg" role="radio" aria-checked={shape.mode === o.value} class:sel={shape.mode === o.value} onclick={() => setShape({ ...shape, mode: o.value })}>{o.label}</button>
            {/each}
          </span>
        {/snippet}
        Only changes how this page draws the picture, in both video modes; Off shows the frame as captured. The capture dongle may stretch the screen to fill smaller capture sizes, which squeezes it. Auto measures the screen's shape from black bars in the picture (sampled about once a second, nothing is sent to the device) and remembers it in this browser; until it has measured something it assumes 16:9 when the device offers 16:9 and other sizes and the size in use is not 16:9. Mouse and touch positions stay exact.
      </HelpTip>
      {#if shape.mode === 'manual'}
        <div class="ratios" role="radiogroup" aria-label="Manual picture shape">
          {#each RATIOS as o}
            <button class="chip seg" role="radio" aria-checked={shape.manual === o.value} class:sel={shape.manual === o.value} onclick={() => setShape({ ...shape, manual: o.value })}>{o.label}</button>
          {/each}
        </div>
      {/if}
      <!-- Auto: what it found. Manual and Off are said by the buttons themselves. -->
      {#if shape.mode === 'auto'}<p class="why" data-testid="shape-now">Now: {shapeText}</p>{/if}
    </div>
  </div>
</div>

<style>
  .video { display: grid; grid-template-columns: minmax(0, 1fr); gap: 10px; }
  .presets, .modes { display: grid; grid-template-columns: repeat(2, 1fr); gap: 8px; }
  .chip {
    min-height: var(--ctl, 44px);
    padding: 6px 10px;
    display: grid;
    justify-items: start;
    align-content: center;
    text-align: left;
    background: var(--panel-2);
    border: 1px solid var(--line);
    border-radius: 10px;
    color: var(--text);
    font: inherit;
    cursor: pointer;
  }
  .chip small { color: var(--muted); font-size: 0.75rem; }
  .chip.sel { border-color: var(--accent); color: var(--accent); }
  .chip.seg { justify-items: center; text-align: center; padding: 6px 12px; font-size: 0.85rem; }
  .row { display: grid; gap: 4px; }
  .row.inline { grid-template-columns: 1fr auto; align-items: center; gap: 8px; min-height: var(--ctl, 44px); }
  /* Label and value on the left, the slider beside it: one line. */
  .row.slider { grid-template-columns: minmax(9.5em, auto) minmax(0, 1fr); align-items: center; gap: 10px; }
  .row span { color: var(--muted); }
  .row b { color: var(--text); font-weight: 600; font-variant-numeric: tabular-nums; }
  input[type='range'] { width: 100%; min-height: var(--ctl, 44px); margin: 0; accent-color: var(--accent); }
  input[type='checkbox'] { width: 28px; height: 28px; accent-color: var(--accent); }
  select { min-height: var(--ctl, 44px); min-width: 9em; background: var(--panel-2); color: var(--text); border: 1px solid var(--line); border-radius: 8px; padding: 6px 8px; font: inherit; }
  .why { margin: 0; color: var(--muted); font-size: 0.8rem; }
  /* Capture and picture shape: about the source, not the stream. */
  .sub { display: grid; grid-template-columns: minmax(0, 1fr); gap: 10px; padding-top: 10px; border-top: 1px solid var(--line); }
  .shape { display: grid; grid-template-columns: minmax(0, 1fr); gap: 8px; }
  .shape :global(.helprow) { flex-wrap: wrap; row-gap: 6px; }
  .shapes { display: inline-flex; gap: 6px; }
  .ratios { display: grid; grid-template-columns: repeat(4, 1fr); gap: 6px; }
</style>
