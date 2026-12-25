<!--
  SPDX-License-Identifier: GPL-3.0-only
  SPDX-FileCopyrightText: 2026 Ahmet OZER
-->
<script lang="ts">
  import type { VideoStats } from '../lib/stats';
  import type { ControlState } from '../lib/control';
  import { onMount } from 'svelte';
  import { emptyView, fmtKbps, getStats, totalDelayMs, type BandwidthView } from '../lib/bandwidth';
  import { estimatedDelayMs, type MjpegStats } from '../lib/mjpeg';

  let { stats, mjpegStats, mjpeg = false, control }: { stats: VideoStats; mjpegStats: MjpegStats; mjpeg?: boolean; control: ControlState } = $props();

  // Server side: the network estimate and what the encoder is set to / makes.
  let bw = $state<BandwidthView>({ ...emptyView });
  onMount(() => {
    const poll = () => getStats().then((v) => (bw = v)).catch(() => {});
    poll();
    const t = setInterval(poll, 1000);
    return () => clearInterval(t);
  });

  const n = (v: number | null, d = 0, unit = '') => (v === null ? '-' : `${v.toFixed(d)}${unit}`);
  const m = $derived(mjpegStats);
  const mjpegRows = $derived<[string, string][]>([
    ['Mode', 'Lowest latency (MJPEG)'],
    ['Resolution', m.width ? `${m.width}x${m.height}` : '-'],
    ['Frame rate (received)', n(m.fps, 0, ' fps')],
    ['Dropped by the Pi', n(m.dropped)],
    ['Skipped (link behind)', n(m.droppedBackpressure)],
    ['Delivery', m.transport === 'datachannel' ? 'data channel (remote)' : m.transport === 'ws' ? 'WebSocket' : '-'],
    ['Frame size (avg)', m.avgFrameBytes === null ? '-' : `${(m.avgFrameBytes / 1024).toFixed(0)} KiB`],
    ['Bitrate', fmtKbps(m.kbps)],
    ['Decode (browser)', n(m.decodeMs, 1, ' ms')],
    ['Ack round trip', n(m.ackRttMs, 0, ' ms')],
    ['Pi: capture to sent', m.captureToSentMs === null ? '-' : `${m.captureToSentMs.toFixed(0)} / ${n(m.captureToSentMaxMs, 0)} max ms`],
    ['Round trip (control)', n(control.rttMs, 0, ' ms')],
  ]);
  const h264Rows = $derived<[string, string][]>([
    ['Codec', stats.codec ? `${stats.codec}${stats.decoder ? ` (${stats.decoder})` : ''}` : '-'],
    ['Resolution', stats.width ? `${stats.width}x${stats.height}` : '-'],
    ['Frame rate', n(stats.fps, 0, ' fps')],
    ['Bitrate', stats.kbps === null ? '-' : stats.kbps >= 1000 ? `${(stats.kbps / 1000).toFixed(1)} Mbit/s` : `${stats.kbps.toFixed(0)} kbit/s`],
    ['Packets lost', n(stats.packetsLost)],
    ['NACK / PLI', `${n(stats.nack)} / ${n(stats.pli)}`],
    ['Jitter buffer', n(stats.jitterBufferMs, 1, ' ms')],
    ['Decode', n(stats.decodeMs, 1, ' ms')],
    ['Round trip (video)', n(stats.rttMs, 0, ' ms')],
    ['Round trip (control)', n(control.rttMs, 0, ' ms')],
    ['Transport', stats.transport ? stats.transport.toUpperCase() : '-'],
    ['Network estimate', fmtKbps(bw.estimateKbps)],
    ['Encoder set / made', `${fmtKbps(bw.effectiveKbps)} / ${fmtKbps(bw.measuredKbps)}`],
    ['Cap', fmtKbps(bw.capKbps)],
    ['Pi: capture to encoded', n(bw.captureToEncodedMs, 0, ' ms')],
    ['Pi: send queue (max)', n(bw.sendWaitMs, 0, ' ms')],
  ]);
  const rows = $derived(mjpeg ? mjpegRows : h264Rows);
  const total = $derived(mjpeg ? estimatedDelayMs(m) : totalDelayMs(stats.estimatedDelayMs, bw));
</script>

<aside aria-label="Video statistics">
  <dl>
    {#each rows as [k, v]}
      <dt>{k}</dt><dd>{v}</dd>
    {/each}
  </dl>
  <p class="est">
    <strong>{total === null ? '-' : `~${total.toFixed(0)} ms`}</strong>
    {#if mjpeg}
      <span>estimated delay (Pi capture to sent + (ack round trip - decode) / 2 + decode; excludes the capture device and the display)</span>
    {:else}
      <span>estimated delay (Pi capture to encoded + send queue + round trip / 2 + jitter buffer + decode; excludes the capture device and the display)</span>
    {/if}
  </p>
</aside>

<style>
  aside {
    position: absolute;
    left: calc(10px + var(--sal));
    bottom: calc(10px + var(--sab) + var(--dock-clear, 0px));
    width: min(300px, calc(100vw - 20px - var(--sal) - var(--sar)));
    padding: 12px 14px;
    background: color-mix(in srgb, var(--panel) 88%, transparent);
    backdrop-filter: blur(10px);
    -webkit-backdrop-filter: blur(10px);
    border: 1px solid var(--line);
    border-radius: 12px;
    font: 12.5px/1.5 var(--mono);
    pointer-events: none;
  }
  dl { display: grid; grid-template-columns: 1fr auto; gap: 1px 14px; margin: 0; }
  dt { color: var(--muted); }
  dd { margin: 0; text-align: right; font-variant-numeric: tabular-nums; }
  .est { margin: 8px 0 0; padding-top: 8px; border-top: 1px solid var(--line); display: grid; gap: 2px; }
  .est strong { font-size: 15px; }
  .est span { color: var(--muted); font-size: 11px; }
</style>
