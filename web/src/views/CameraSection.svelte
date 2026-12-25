<!--
  SPDX-License-Identifier: GPL-3.0-only
  SPDX-FileCopyrightText: 2026 Ahmet OZER
-->
<script lang="ts">
  // Settings > Camera: on/off, a line when something needs saying, the choices. Live figures
  // behind "Details"; explanations behind the one "?".
  import { onMount } from 'svelte';
  import HelpTip from './HelpTip.svelte';
  import Fold from './Fold.svelte';
  import {
    FPS_CHOICES,
    QUALITY_LABEL,
    RES_CHOICES,
    type CameraPrefs,
    type CameraQuality,
    type CameraRes,
    type CameraState,
    type CameraStats,
    type CameraView,
  } from '../lib/camera';

  let {
    camera,
    stats,
    onToggle,
    setPrefs,
    refresh = () => {},
  }: {
    camera: CameraState & { view: CameraView };
    stats: CameraStats;
    onToggle: () => void;
    setPrefs: (p: Partial<CameraPrefs>) => void;
    /** Ask the device for the status (polled while this section is shown). */
    refresh?: () => void;
  } = $props();

  const st = $derived(camera.status);
  const on = $derived(camera.phase === 'live' || camera.phase === 'asking');
  const live = $derived(camera.phase === 'live');
  const target = $derived.by(() => {
    const h = camera.host ?? (st?.host ? { streaming: st.host.streaming, width: st.host.width, height: st.host.height, fps: st.host.fps } : null);
    if (!h) return '-';
    if (!h.streaming) return 'not using it';
    return `${h.width ?? '?'}×${h.height ?? '?'}${h.fps ? ` @ ${h.fps}` : ''}`;
  });
  const sent = $derived(live && stats.lastBytes !== null ? `${stats.fps} fps, ${(stats.lastBytes / 1024).toFixed(0)} KB` : '-');
  const delay = $derived(live && stats.rttMs !== null ? `${stats.rttMs.toFixed(0)} ms` : '-');
  const drops = $derived.by(() => {
    const d = st?.drops;
    const dev = d ? d.no_destination + d.link_backlog + d.invalid + d.too_large + d.wrong_size : (st?.dropped ?? 0);
    const n = dev + stats.tooLarge;
    return n ? `${n}` : '0';
  });

  onMount(() => {
    refresh();
    const t = setInterval(refresh, 2000);
    return () => clearInterval(t);
  });
</script>

<div class="cam" data-testid="camera-section">
  {#if st?.source === 'off'}
    <p class="state" role="status" data-testid="camera-detail"><b>{camera.view.title}</b>{#if camera.view.detail}: {camera.view.detail}{/if}</p>
  {:else}
  <HelpTip label="Camera">
    {#snippet head()}<label for="camera-switch">Camera to the target</label>{/snippet}
    {#snippet value()}<input id="camera-switch" type="checkbox" role="switch" checked={on} disabled={!camera.view.usable && !on} onchange={onToggle} data-testid="camera-switch" />{/snippet}
    <p>Off after every reload. The target sees a USB webcam ("unkvm") and picks its size; pictures go only while it uses the camera. One page at a
    time: turning it on here takes it from another page.</p>
    <p>Capture is what this browser's camera is asked for; the picture sent is scaled to the size the target asks for. Lower frame rate or quality
    on a slow link. Remembered in this browser.</p>
    <p>Details. Sent: pictures per second and the last one's size. Delay: time until the device took it.
    Drops: pictures not used (too large, wrong size, no destination, link busy).</p>
  </HelpTip>
  <!-- Only what the switch cannot say (asking, blocked, taken, target not using it). -->
  {#if !camera.view.plain}
    <p class="state" class:warn={camera.phase === 'denied' || camera.phase === 'error' || camera.phase === 'taken' || !!camera.refused} role="status" data-testid="camera-detail">
      <b>{camera.view.title}</b>{#if camera.view.detail}: {camera.view.detail}{/if}
    </p>
  {/if}
  {#if camera.devices.length > 1}
    <label class="row wide">
      <span>Camera</span>
      <select value={camera.prefs.deviceId} onchange={(e) => setPrefs({ deviceId: e.currentTarget.value })} data-testid="camera-device">
        <option value="">Default</option>
        {#each camera.devices as d (d.id)}<option value={d.id}>{d.label}</option>{/each}
      </select>
    </label>
  {/if}
  <div class="grid">
    <label class="row">
      <span>Capture</span>
      <select value={camera.prefs.res} onchange={(e) => setPrefs({ res: e.currentTarget.value as CameraRes })} data-testid="camera-res">
        {#each RES_CHOICES as r (r)}<option value={r}>{r.replace('x', '×')}</option>{/each}
      </select>
    </label>
    <label class="row">
      <span>Frame rate</span>
      <select value={camera.prefs.fps} onchange={(e) => setPrefs({ fps: Number(e.currentTarget.value) })} data-testid="camera-fps">
        {#each FPS_CHOICES as f (f)}<option value={f}>{f} fps</option>{/each}
      </select>
    </label>
    <label class="row">
      <span>Quality</span>
      <select value={camera.prefs.quality} onchange={(e) => setPrefs({ quality: e.currentTarget.value as CameraQuality })} data-testid="camera-quality">
        {#each Object.entries(QUALITY_LABEL) as [k, l] (k)}<option value={k}>{l}</option>{/each}
      </select>
    </label>
  </div>
  {#if st}
    <Fold label="Details" summary={live && target !== '-' ? `target: ${target}` : ''} testid="camera-details">
      <dl class="figs" data-testid="camera-figures">
        <dt>Target uses</dt><dd>{target}</dd>
        <dt>Sent</dt><dd>{sent}</dd>
        <dt>Delay</dt><dd>{delay}</dd>
        <dt>Drops</dt><dd>{drops}</dd>
      </dl>
    </Fold>
  {/if}
  {/if}
</div>

<style>
  .cam { display: grid; grid-template-columns: minmax(0, 1fr); gap: 8px; }
  .row { display: grid; gap: 2px; min-width: 0; }
  .row.wide { grid-template-columns: auto minmax(0, 1fr); align-items: center; gap: 10px; }
  .row span { color: var(--muted); font-size: 0.8rem; }
  input[type='checkbox'] { width: 28px; height: 28px; accent-color: var(--accent); }
  select { min-height: var(--ctl, 44px); min-width: 0; width: 100%; background: var(--panel-2); color: var(--text); border: 1px solid var(--line); border-radius: 8px; padding: 6px 8px; font: inherit; }
  .grid { display: grid; grid-template-columns: repeat(3, 1fr); gap: 8px; }
  .state { margin: 0; font-size: 0.85rem; overflow-wrap: anywhere; }
  .state b { font-weight: 600; }
  .state.warn { color: var(--warn); }
  .cam :global(.helprow) { min-height: var(--ctl, 44px); }
</style>
