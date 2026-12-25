<!--
  SPDX-License-Identifier: GPL-3.0-only
  SPDX-FileCopyrightText: 2026 Ahmet OZER
-->
<script lang="ts">
  // Settings > Video processing: the JPEG decoder and video encoder choices; behind "Details"
  // which decoder and encoder (H.264 or VP8) are really running (and why not the hardware one),
  // what they cost per frame and the capture size and rate. A failure shows outside it. The figures come from the panel's stats poll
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
  import Fold from './Fold.svelte';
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
  // The closed line: what runs now, in two words each.
  const short = (l: string | null) => (l ? l.split(' (')[0] : null);
  const summary = $derived(
    [info.decodesJpeg && d.active ? `decode ${short(d.label) ?? 'on'}` : null, e.active ? `${e.codec ?? 'encode'} ${short(e.label) ?? 'on'}` : e.error ? 'encoder error' : 'encoder idle'].filter(Boolean).join(' · '),
  );
  const capText = $derived(c.width && c.height ? `${c.width}×${c.height}${c.fps ? ` · ${Math.round(c.fps)} fps${c.measured ? ' (measured)' : ''}` : ''}` : null);
</script>

<div class="proc">
  {#if !info.present}
    <p class="why">There is no video pipeline on the device.</p>
  {:else}

    {#if info.decodesJpeg}
      <HelpTip label="JPEG decoder choice">
        {#snippet head()}<span>JPEG decoder</span>{/snippet}
        {#snippet value()}
          <span class="choice" role="radiogroup" aria-label="JPEG decoder">
            {#each CHOICES as o}
              <button class="chip" role="radio" aria-checked={choice === o.value} class:sel={choice === o.value} disabled={busy} onclick={() => onPick(o.value)}>{o.label}</button>
            {/each}
          </span>
        {/snippet}
        {CHOICE_HELP}
      </HelpTip>
      {#if busy}<p class="why" role="status">Switching the decoder...</p>{/if}
    {/if}

    <HelpTip label="Video encoder choice">
      {#snippet head()}<span>Video encoder</span>{/snippet}
      {#snippet value()}
        <span class="choice" role="radiogroup" aria-label="Video encoder">
          {#each ENCODER_CHOICES as o}
            <button class="chip" role="radio" aria-checked={encoderChoice === o.value} class:sel={encoderChoice === o.value} disabled={encoderBusy || !!encoderUnavailable[o.value]} onclick={() => onPickEncoder(o.value)} data-testid="enc-{o.value}">{o.label}</button>
          {/each}
        </span>
      {/snippet}
      {ENCODER_HELP}
    </HelpTip>
    {#each offList as o}<p class="why" data-testid="enc-off-{o.value}">{o.label}: {encoderUnavailable[o.value]}</p>{/each}
    {#if encoderBusy}<p class="why" role="status">Switching the encoder...</p>{/if}
    <!-- A problem shows without opening anything; the rest is for a look now and then. -->
    {#if d.failed}<p class="why warn" role="status">JPEG decoder fell back to software: {d.note ?? 'the hardware decoder failed'}</p>{/if}
    {#if e.error}<p class="why bad" role="alert">Encoder error: {e.error}</p>{/if}
    <Fold label="Details" summary={summary} warn={d.failed || !!e.error} testid="proc-details">
      <dl class="figs" aria-label="Video processing">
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
    </Fold>
  {/if}
</div>

<style>
  .proc { display: grid; grid-template-columns: minmax(0, 1fr); gap: 8px; }
  .proc :global(.helprow) { flex-wrap: wrap; row-gap: 6px; }
  .choice { display: inline-flex; flex-wrap: wrap; justify-content: flex-end; gap: 6px; }
  .chip {
    min-height: var(--ctl, 44px);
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
  .why.warn { color: var(--warn); }
  .why.bad { color: var(--danger); }
</style>
