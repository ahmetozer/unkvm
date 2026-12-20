<!--
  SPDX-License-Identifier: GPL-3.0-only
  SPDX-FileCopyrightText: 2026 Ahmet OZER
-->
<script lang="ts">
  // "Lowest latency": caps for this viewer, enforced by the server by dropping pictures
  // (never queueing them), and what is actually received.
  import HelpTip from './HelpTip.svelte';
  import { fmtKbps } from '../lib/bandwidth';
  import type { MjpegStats } from '../lib/mjpeg';
  import { FPS_CHOICES, KBPS_CHOICES, MIN_KBPS, fpsLabel, kbpsLabel, withCurrent, type MjpegLimits } from '../lib/mjpegcap';

  let { limits, stats, onChange }: { limits: MjpegLimits; stats: MjpegStats; onChange: (l: MjpegLimits) => void } = $props();

  const fmtFps = (v: number | null) => (v === null ? '-' : v.toFixed(0));
  const transportLabel = (t: string | null) => (t === 'datachannel' ? 'data channel' : t === 'ws' ? 'WebSocket' : '-');
</script>

<div class="limits" role="group" aria-label="Limits for this viewer">
  <HelpTip label="Limits for this viewer">
    {#snippet head()}<span>Limits for this viewer</span>{/snippet}
    The limit applies to this browser only. The device sends the newest picture when the limit allows and drops the ones in between; a still picture is refreshed at least every 4 seconds, so a limit below {MIN_KBPS} kbit/s is raised to {MIN_KBPS}.
  </HelpTip>
  <label class="row">
    <span>Bandwidth limit</span>
    <select value={limits.maxKbps} onchange={(e) => onChange({ ...limits, maxKbps: Number(e.currentTarget.value) })}>
      {#each withCurrent(KBPS_CHOICES, limits.maxKbps) as k}<option value={k}>{kbpsLabel(k)}</option>{/each}
    </select>
  </label>
  <label class="row">
    <span>Frame rate limit</span>
    <select value={limits.maxFps} onchange={(e) => onChange({ ...limits, maxFps: Number(e.currentTarget.value) })}>
      {#each withCurrent(FPS_CHOICES, limits.maxFps) as f}<option value={f}>{fpsLabel(f)}</option>{/each}
    </select>
  </label>
  <dl>
    <div><dt>Received</dt><dd data-testid="rx-kbps">{stats.kbps === null ? '-' : fmtKbps(stats.kbps)}</dd></div>
    <div><dt>Frame rate</dt><dd data-testid="rx-fps">{fmtFps(stats.fps)} fps</dd></div>
    <div><dt>Held back</dt><dd data-testid="dropped-cap">{stats.droppedCap ?? '-'}</dd></div>
    <div><dt>Skipped (link)</dt><dd data-testid="dropped-bp">{stats.droppedBackpressure ?? '-'}</dd></div>
    <div><dt>Delivery</dt><dd data-testid="mjpeg-transport">{transportLabel(stats.transport)}</dd></div>
  </dl>
</div>

<style>
  .limits { display: grid; gap: 8px; }
  .row { display: grid; grid-template-columns: 1fr auto; align-items: center; gap: 8px; }
  .row span { color: var(--muted); }
  select { min-height: 44px; min-width: 9em; background: var(--panel-2); color: var(--text); border: 1px solid var(--line); border-radius: 8px; padding: 6px 8px; font: inherit; }
  dl { display: grid; grid-template-columns: repeat(3, 1fr); gap: 6px; margin: 0; }
  dl div { padding: 6px; border: 1px solid var(--line); border-radius: 8px; }
  dt { color: var(--muted); font-size: 0.75rem; }
  dd { margin: 0; font: 600 0.85rem/1.3 var(--mono); font-variant-numeric: tabular-nums; }
</style>
