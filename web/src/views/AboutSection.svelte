<!--
  SPDX-License-Identifier: GPL-3.0-only
  SPDX-FileCopyrightText: 2026 Ahmet OZER
-->
<script lang="ts">
  // Settings > About: version and build, the connection of this page, the config storage state,
  // the statistics overlay and log out.
  import type { ControlState } from '../lib/control';
  import type { VideoStats } from '../lib/stats';
  import type { LinkInfo, ServerInfo } from '../lib/processing';

  let {
    server,
    link,
    stats,
    control,
    mjpeg = false,
    mjpegTransport = null,
    statsOn = $bindable(false),
    signOut,
    resetToolbar,
  }: {
    server: ServerInfo;
    link: LinkInfo;
    stats: VideoStats;
    control: ControlState;
    mjpeg?: boolean;
    /** 'ws' or 'datachannel' (the remote tunnel), from the server's stats. */
    mjpegTransport?: string | null;
    statsOn?: boolean;
    signOut: () => void;
    resetToolbar?: () => void;
  } = $props();

  const rtt = (v: number | null) => (v === null ? null : `${v.toFixed(v < 10 ? 1 : 0)} ms`);
  // The browser's own figure when it has one (H.264); else the server's view of the session.
  const videoRtt = $derived(rtt(stats.rttMs ?? link.rttMs));
  const protocol = $derived((stats.transport ?? link.protocol)?.toUpperCase() ?? null);
  const net = $derived(link.network === 'local' ? 'local network' : link.network === 'external' ? 'outside the local network' : null);
</script>

<div class="about">
  <dl class="rows" aria-label="About">
    <dt>Version</dt>
    <dd data-testid="about-version">{[server.version ?? '-', server.commit ? `(${server.commit})` : null].filter(Boolean).join(' ')}</dd>
    <dt>Config storage</dt>
    <dd data-testid="about-storage">
      {#if server.configReadOnly === true}read-only: settings last until restart
      {:else if server.configReadOnly === false}writable: Save keeps settings
      {:else}unknown{/if}
    </dd>
    <dt>Control link</dt>
    <dd data-testid="about-control">{control.open ? `open${rtt(control.rttMs) ? `, round trip ${rtt(control.rttMs)}` : ''}` : 'closed'}</dd>
    {#if mjpeg}
      <dt>Video link</dt><dd data-testid="about-mjpeg-link">Lowest latency ({mjpegTransport === 'datachannel' ? 'remote data channel' : 'WebSocket'})</dd>
    {:else if protocol || videoRtt || net}
      <dt>Video link</dt>
      <dd data-testid="about-link">{[protocol, net, videoRtt ? `round trip ${videoRtt}` : null].filter(Boolean).join(', ')}</dd>
    {/if}
    {#if control.clients !== null}<dt>Connected pages</dt><dd>{control.clients}</dd>{/if}
  </dl>
  <label class="row">
    <span>Statistics overlay</span>
    <input type="checkbox" role="switch" bind:checked={statsOn} />
  </label>
  {#if resetToolbar}<button class="text" onclick={resetToolbar} data-testid="reset-toolbar">Reset toolbar position</button>{/if}
  <button class="text" onclick={signOut}>Log out</button>
</div>

<style>
  .about { display: grid; gap: 10px; }
  dl.rows { display: grid; grid-template-columns: auto 1fr; gap: 4px 12px; margin: 0; }
  dt { color: var(--muted); font-size: 0.8rem; }
  dd { margin: 0; font: 0.85rem/1.4 var(--ui); overflow-wrap: anywhere; }
  .row { display: grid; grid-template-columns: 1fr auto; align-items: center; gap: 8px; min-height: var(--ctl, 44px); }
  .row span { color: var(--muted); }
  input[type='checkbox'] { width: 28px; height: 28px; accent-color: var(--accent); }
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
</style>
