<!--
  SPDX-License-Identifier: GPL-3.0-only
  SPDX-FileCopyrightText: 2026 Ahmet OZER
-->
<script lang="ts">
  // "Lowest latency": caps for this viewer, enforced by the server by dropping pictures
  // (never queueing them). What is actually received is under "Live figures".
  import HelpTip from './HelpTip.svelte';
  import Fold from './Fold.svelte';
  import { fmtKbps } from '../lib/bandwidth';
  import type { MjpegStats } from '../lib/mjpeg';
  import { FPS_CHOICES, KBPS_CHOICES, MIN_KBPS, fpsLabel, kbpsLabel, withCurrent, type MjpegLimits } from '../lib/mjpegcap';

  let {
    limits,
    stats,
    onChange,
    remote = false,
  }: { limits: MjpegLimits; stats: MjpegStats; onChange: (l: MjpegLimits) => void; /** Reached through the remote tunnel. */ remote?: boolean } = $props();

  const fmtFps = (v: number | null) => (v === null ? '-' : v.toFixed(0));
  const transportLabel = (t: string | null) => (t === 'datachannel' ? 'data channel' : t === 'ws' ? 'WebSocket' : '-');
  const now = $derived(stats.kbps === null ? '' : `${fmtKbps(stats.kbps)} · ${fmtFps(stats.fps)} fps`);
</script>

<div class="limits" role="group" aria-label="Limits for this viewer">
  <HelpTip label="Lowest latency and its limits">
    {#snippet head()}<label for="mjpeg-kbps">Bandwidth limit</label>{/snippet}
    {#snippet value()}
      <select id="mjpeg-kbps" value={limits.maxKbps} onchange={(e) => onChange({ ...limits, maxKbps: Number(e.currentTarget.value) })}>
        {#each withCurrent(KBPS_CHOICES, limits.maxKbps) as k}<option value={k}>{kbpsLabel(k)}</option>{/each}
      </select>
    {/snippet}
    <p>Lowest latency: the capture device's JPEG frames go straight to this browser, with no encoding on the device and several times the bandwidth of H.264. Use the limits on a slow link.</p>
    {#if remote}
      <p data-testid="mjpeg-remote">Over remote access the pictures travel in the connection's data channel. Set a bandwidth limit below the upload speed of the device's internet connection; if far too little gets through, the page switches to H.264.</p>
    {/if}
    <p>The limits apply to this browser only. The device sends the newest picture when the limit allows and drops the ones in between; a still picture is refreshed at least every 4 seconds, so a limit below {MIN_KBPS} kbit/s is raised to {MIN_KBPS}.</p>
  </HelpTip>
  <label class="row">
    <span>Frame rate limit</span>
    <select value={limits.maxFps} onchange={(e) => onChange({ ...limits, maxFps: Number(e.currentTarget.value) })}>
      {#each withCurrent(FPS_CHOICES, limits.maxFps) as f}<option value={f}>{fpsLabel(f)}</option>{/each}
    </select>
  </label>
  <Fold label="Live figures" summary={now} testid="mjpeg-figures">
    <dl class="figs">
      <dt>Received</dt><dd data-testid="rx-kbps">{stats.kbps === null ? '-' : fmtKbps(stats.kbps)}</dd>
      <dt>Frame rate</dt><dd data-testid="rx-fps">{fmtFps(stats.fps)} fps</dd>
      <dt>Held back by the limit</dt><dd data-testid="dropped-cap">{stats.droppedCap ?? '-'}</dd>
      <dt>Skipped (slow link)</dt><dd data-testid="dropped-bp">{stats.droppedBackpressure ?? '-'}</dd>
      <dt>Delivery</dt><dd data-testid="mjpeg-transport">{transportLabel(stats.transport)}</dd>
    </dl>
  </Fold>
</div>

<style>
  .limits { display: grid; grid-template-columns: minmax(0, 1fr); gap: 8px; }
  .row { display: grid; grid-template-columns: 1fr auto; align-items: center; gap: 8px; }
  .row span, .limits :global(.helprow label) { color: var(--muted); }
  select { min-height: var(--ctl, 44px); min-width: 9em; background: var(--panel-2); color: var(--text); border: 1px solid var(--line); border-radius: 8px; padding: 6px 8px; font: inherit; }
</style>
