<!--
  SPDX-License-Identifier: GPL-3.0-only
  SPDX-FileCopyrightText: 2026 Ahmet OZER
-->
<script lang="ts">
  // Settings > Sound: on/off, volume (where the browser allows it); what the device reports is
  // behind "Details".
  import HelpTip from './HelpTip.svelte';
  import Fold from './Fold.svelte';
  import type { SoundState, SoundView } from '../lib/sound';

  let {
    sound,
    onToggle,
    setVolume,
    mjpeg = false,
  }: { sound: SoundState & { view: SoundView }; onToggle: () => void; setVolume: (v: number) => void; mjpeg?: boolean } = $props();

  const st = $derived(sound.status);
  const pct = $derived(Math.round(sound.pref.volume * 100));
  const level = $derived(
    st?.state === 'running' && typeof st.peak_dbfs === 'number' ? (Number.isFinite(st.peak_dbfs) ? `peak ${st.peak_dbfs.toFixed(0)} dBFS` : 'silence') : null,
  );
</script>

<div class="sound" data-testid="sound-section">
  <HelpTip label="Sound">
    {#snippet head()}<label for="sound-switch">Sound from the target</label>{/snippet}
    {#snippet value()}<input id="sound-switch" type="checkbox" role="switch" checked={sound.pref.on} disabled={!sound.view.usable} onchange={onToggle} data-testid="sound-switch" />{/snippet}
    Off by default; this browser remembers the choice. The device captures sound only while some page has it on.
    {#if mjpeg}In "Lowest latency" mode the sound comes over its own small connection and is not synchronised with the pictures.{:else}Sound and picture are played in sync.{/if}
    {#if !sound.volumeSettable}Use the volume buttons of this device: the browser does not let a page set the volume.{/if}
  </HelpTip>
  <!-- "Sound is on." next to a switch that is on says nothing: only what the switch cannot say. -->
  {#if !sound.view.plain}<p class="why" role="status" data-testid="sound-detail">{sound.view.detail}</p>{/if}
  {#if sound.volumeSettable}
    <label class="row">
      <span>Volume <b>{pct}%</b></span>
      <input type="range" min="0" max="100" step="5" value={pct} oninput={(e) => setVolume(Number((e.currentTarget as HTMLInputElement).value) / 100)} data-testid="sound-volume" />
    </label>
  {/if}
  {#if st && st.enabled && st.state !== 'off'}
    <Fold label="Details" summary={sound.pref.on ? (level ?? st.state.replace('_', ' ')) : ''} testid="sound-figures">
      <dl class="figs">
        <dt>Source</dt><dd>{st.card ?? st.device ?? '-'}</dd>
        <dt>Device</dt><dd>{st.state.replace('_', ' ')}{level ? `, ${level}` : ''}</dd>
        <dt>Stream</dt><dd>Opus {st.bitrate_kbps ?? '-'} kbit/s</dd>
      </dl>
    </Fold>
  {/if}
</div>

<style>
  .sound { display: grid; grid-template-columns: minmax(0, 1fr); gap: 8px; }
  .sound :global(.helprow) { min-height: var(--ctl, 44px); }
  .row { display: grid; grid-template-columns: minmax(7em, auto) minmax(0, 1fr); align-items: center; gap: 10px; }
  .row span { color: var(--muted); }
  .row b { color: var(--text); font-weight: 600; font-variant-numeric: tabular-nums; }
  input[type='range'] { width: 100%; min-height: var(--ctl, 44px); margin: 0; accent-color: var(--accent); }
  input[type='checkbox'] { width: 28px; height: 28px; accent-color: var(--accent); }
  .why { margin: 0; color: var(--muted); font-size: 0.8rem; }
</style>
