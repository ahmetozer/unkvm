<!--
  SPDX-License-Identifier: GPL-3.0-only
  SPDX-FileCopyrightText: 2026 Ahmet OZER
-->
<script lang="ts">
  // Settings > Sound, microphone part: on/off, what happens, where it goes on the device.
  import HelpTip from './HelpTip.svelte';
  import { ECHO_HINT, type MicDsp, type MicState, type MicView } from '../lib/mic';

  let {
    mic,
    onToggle,
    setDsp = () => {},
  }: { mic: MicState & { view: MicView; echoHint?: boolean }; onToggle: () => void; setDsp?: (k: keyof MicDsp, v: boolean) => void } = $props();

  const dspRows: { key: keyof MicDsp; label: string; why: string }[] = [
    { key: 'echoCancellation', label: 'Echo cancellation', why: "Removes the target's sound, played here, from your voice." },
    { key: 'noiseSuppression', label: 'Noise suppression', why: 'Can mute your voice while the target plays sound here. Keep it off unless the room is noisy.' },
    { key: 'autoGainControl', label: 'Automatic level', why: 'Keeps your voice at a steady level.' },
  ];
  const shown = (k: keyof MicDsp): string => {
    const v = mic.effective?.[k];
    return v === undefined ? '' : v === mic.dsp[k] ? `in use: ${v ? 'on' : 'off'}` : `browser uses: ${v ? 'on' : 'off'}`;
  };

  const st = $derived(mic.status);
  const on = $derived(mic.phase === 'live' || mic.phase === 'asking');
  const where = $derived(
    st?.source === 'helper' ? "the USB helper's microphone" : st?.source === 'local' ? "this device's USB microphone" : 'none',
  );
  const p = $derived(st?.playout ?? null);
</script>

<div class="mic" data-testid="mic-section">
  <HelpTip label="Microphone">
    {#snippet head()}<label for="mic-switch">Microphone to the target</label>{/snippet}
    {#snippet value()}<input id="mic-switch" type="checkbox" role="switch" checked={on} disabled={!mic.view.usable && !on} onchange={onToggle} data-testid="mic-switch" />{/snippet}
    Off by default and after every reload. The target computer sees a USB microphone ("unkvm"); pick it as its input. The three switches below are remembered in this browser.
  </HelpTip>
  <p class="why" role="status" data-testid="mic-detail">{mic.view.detail}</p>
  {#if mic.echoHint}<p class="hint" data-testid="mic-echo-hint">{ECHO_HINT}</p>{/if}
  {#each dspRows as r (r.key)}
    <HelpTip label={r.label}>
      {#snippet head()}<label for="mic-dsp-{r.key}">{r.label} <small data-testid="mic-effective-{r.key}">{shown(r.key)}</small></label>{/snippet}
      {#snippet value()}<input id="mic-dsp-{r.key}" type="checkbox" role="switch" checked={mic.dsp[r.key]} onchange={(e) => setDsp(r.key, (e.currentTarget as HTMLInputElement).checked)} data-testid="mic-dsp-{r.key}" />{/snippet}
      {r.why}
    </HelpTip>
  {/each}
  {#if st && st.source !== 'off'}
    <dl>
      <div><dt>Goes to</dt><dd>{where}</dd></div>
      <div><dt>Device</dt><dd>{st.ready ? (p?.state ?? 'ready') : (st.reason ?? 'not available')}</dd></div>
      <div>
        <dt>Delay</dt>
        <dd>{typeof p?.latency_ms_p50 === 'number' ? `${p.latency_ms_p50.toFixed(0)} ms` : '-'}{p?.underruns ? `, ${p.underruns} gaps` : ''}</dd>
      </div>
    </dl>
  {/if}
</div>

<style>
  .mic { display: grid; gap: 10px; margin-top: 14px; }
  .mic :global(.helprow) { min-height: 44px; }
  input[type='checkbox'] { width: 28px; height: 28px; accent-color: var(--accent); }
  dl { display: grid; grid-template-columns: repeat(3, 1fr); gap: 6px; margin: 0; }
  dl div { padding: 6px; border: 1px solid var(--line); border-radius: 8px; min-width: 0; }
  dt { color: var(--muted); font-size: 0.75rem; }
  dd { margin: 0; font: 600 0.8rem/1.3 var(--mono); overflow-wrap: anywhere; }
  .hint { margin: 0; color: var(--warn, #e0a030); font-size: 0.85rem; }
  small { color: var(--muted); font-size: 0.75rem; }
  .why { margin: 0; color: var(--muted); font-size: 0.8rem; }
</style>
