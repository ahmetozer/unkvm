<!--
  SPDX-License-Identifier: GPL-3.0-only
  SPDX-FileCopyrightText: 2026 Ahmet OZER
-->
<script lang="ts">
  // Settings > Video processing: which JPEG decoder and which video encoder (H.264 or VP8) are really running
  // (and why not the hardware one), what they cost per frame, the capture size and rate, and the
  // JPEG decoder and video encoder choices. The figures come from the panel's stats poll
  // (`GET /api/video/stats`).
  import {
    CHOICES,
    CHOICE_HELP,
    ENCODER_CHOICES,
    ENCODER_HELP,
    encoderTitle,
    idleReason,
    retryText,
    type EncoderChoice,
    type JpegChoice,
    type ProcessingInfo,
  } from '../lib/processing';
  import HelpTip from './HelpTip.svelte';
  import { ageText } from '../lib/hidstatus';

  let {
    info,
    choice,
    busy = false,
    onPick,
    encoderChoice = null,
    encoderUnavailable = {},
    encoderBusy = false,
    onPickEncoder = () => {},
  }: {
    info: ProcessingInfo;
    /** The JPEG decoder setting (`jpeg_decoder` in the settings reply), null while unknown. */
    choice: JpegChoice | null;
    busy?: boolean;
    onPick: (c: JpegChoice) => void;
    /** The video encoder setting (`encoder` in the settings reply), null while unknown. */
    encoderChoice?: EncoderChoice | null;
    /** Choices this device cannot make, with the reason (`encoder_unavailable`). */
    encoderUnavailable?: Partial<Record<EncoderChoice, string>>;
    encoderBusy?: boolean;
    onPickEncoder?: (c: EncoderChoice) => void;
  } = $props();

  const ms = (v: number | null) => (v === null ? '-' : `${v.toFixed(1)} ms`);
  const d = $derived(info.decoder);
  const e = $derived(info.encoder);
  const c = $derived(info.capture);
  const encTitle = $derived(encoderTitle(e.codec));
  const offList = $derived(ENCODER_CHOICES.filter((o) => encoderUnavailable[o.value]));
  const capText = $derived(c.width && c.height ? `${c.width}×${c.height}${c.fps ? ` · ${Math.round(c.fps)} fps${c.measured ? ' (measured)' : ''}` : ''}` : null);
</script>

<div class="proc">
  {#if !info.present}
    <p class="why">There is no video pipeline on the device.</p>
  {:else}
    <dl class="rows" aria-label="Video processing">
      {#if capText}<dt>Capture</dt><dd data-testid="proc-capture">{capText}</dd>{/if}
      {#if info.decodesJpeg}
        {#if d.active}
          <dt>JPEG decoder</dt>
          <dd data-testid="proc-decoder" class:warn={d.failed}>{d.label ?? 'decoding'}</dd>
          {#if d.failed}<dt>Fell back</dt><dd class="warn" data-testid="proc-decoder-note">{d.note ?? 'the hardware decoder failed'}</dd>
          {:else if d.note && d.impl !== 'hardware'}<dt>Why not hardware</dt><dd data-testid="proc-decoder-note">{d.note}</dd>{/if}
          {#if d.decodeMs !== null}<dt>Decode time</dt><dd data-testid="proc-decode-ms">{ms(d.decodeMs)} per frame</dd>{/if}
        {:else}
          <dt>JPEG decoder</dt>
          <dd data-testid="proc-decoder" class="idle">{idleReason(info, 'decoder')}</dd>
          {#if d.label}
            <dt>Last used</dt>
            <dd class="old" data-testid="proc-decoder-last">{d.label}{#if d.decodeMs !== null}, {ms(d.decodeMs)} per frame{/if}{#if d.lastAgeMs !== null}, {ageText(d.lastAgeMs)}{/if} (old figures)</dd>
          {/if}
          {#if d.failed}<dt>Fell back</dt><dd class="warn" data-testid="proc-decoder-note">{d.note ?? 'the hardware decoder failed'}</dd>{/if}
        {/if}
      {/if}
      <dt data-testid="proc-encoder-title">{encTitle}</dt>
      {#if e.active || e.error}
        <dd data-testid="proc-encoder" class:bad={!!e.error}>{e.label ?? 'running'}</dd>
        {#if e.level && e.codec !== 'VP8'}<dt>H.264 level</dt><dd data-testid="proc-level">{e.level}</dd>{/if}
        {#if e.encodeMs !== null && e.active}<dt>Encode time</dt><dd data-testid="proc-encode-ms">{ms(e.encodeMs)} per frame</dd>{/if}
      {:else}
        <dd data-testid="proc-encoder" class="idle">{idleReason(info, 'encoder')}</dd>
        {#if e.label || e.level || e.encodeMs !== null}
          <dt>Last used</dt>
          <dd class="old" data-testid="proc-encoder-last">
            {[e.label, e.level ? `level ${e.level}` : null, e.size, e.encodeMs !== null ? `${ms(e.encodeMs)} per frame` : null].filter(Boolean).join(', ')}{#if e.lastAgeMs !== null}, {ageText(e.lastAgeMs)}{/if} (old figures)
          </dd>
        {/if}
      {/if}
      {#if e.error}
        <dt>Encoder error</dt>
        <dd class="bad" data-testid="proc-encoder-error">{e.error}{#if e.retryInMs !== null} ({retryText(e.retryInMs)}){/if}</dd>
      {/if}
      {#if e.failures > 0}<dt>Encoder failures</dt><dd data-testid="proc-failures">{e.failures} since start</dd>{/if}
      {#if e.note}<dt>Encoder note</dt><dd>{e.note}</dd>{/if}
    </dl>

    {#if info.decodesJpeg}
      <HelpTip label="JPEG decoder choice">
        {#snippet head()}<span>JPEG decoder choice</span>{/snippet}
        {CHOICE_HELP}
      </HelpTip>
      <div class="choice" role="radiogroup" aria-label="JPEG decoder">
        {#each CHOICES as o}
          <button class="chip" role="radio" aria-checked={choice === o.value} class:sel={choice === o.value} disabled={busy} onclick={() => onPick(o.value)}>{o.label}</button>
        {/each}
      </div>
      {#if busy}<p class="why" role="status">Switching the decoder...</p>{/if}
    {/if}

    <HelpTip label="Video encoder choice">
      {#snippet head()}<span>Video encoder choice</span>{/snippet}
      {ENCODER_HELP}
    </HelpTip>
    <div class="choice" role="radiogroup" aria-label="Video encoder">
      {#each ENCODER_CHOICES as o}
        <button class="chip" role="radio" aria-checked={encoderChoice === o.value} class:sel={encoderChoice === o.value} disabled={encoderBusy || !!encoderUnavailable[o.value]} onclick={() => onPickEncoder(o.value)} data-testid="enc-{o.value}">{o.label}</button>
      {/each}
    </div>
    {#each offList as o}<p class="why" data-testid="enc-off-{o.value}">{o.label}: {encoderUnavailable[o.value]}</p>{/each}
    {#if encoderBusy}<p class="why" role="status">Switching the encoder...</p>{/if}
  {/if}
</div>

<style>
  .proc { display: grid; gap: 10px; }
  dl.rows { display: grid; grid-template-columns: auto 1fr; gap: 4px 12px; margin: 0; }
  dt { color: var(--muted); font-size: 0.8rem; }
  dd { margin: 0; font: 0.85rem/1.4 var(--ui); overflow-wrap: anywhere; font-variant-numeric: tabular-nums; }
  dd.warn { color: var(--warn); }
  dd.bad { color: var(--danger); }
  dd.idle { color: var(--muted); }
  dd.old { color: var(--muted); font-style: italic; }
  .choice { display: grid; grid-template-columns: repeat(3, 1fr); gap: 8px; }
  .chip {
    min-height: 44px;
    padding: 8px 10px;
    background: var(--panel-2);
    border: 1px solid var(--line);
    border-radius: 10px;
    color: var(--text);
    font: inherit;
    cursor: pointer;
  }
  .chip.sel { border-color: var(--accent); color: var(--accent); }
  .chip:disabled { opacity: 0.6; }
  .why { margin: 0; color: var(--muted); font-size: 0.8rem; }
</style>
