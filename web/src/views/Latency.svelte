<!--
  SPDX-License-Identifier: GPL-3.0-only
  SPDX-FileCopyrightText: 2026 Ahmet OZER
-->
<script lang="ts">
  // ?test=latency: the stream beside a local millisecond clock. Photograph or screen-record
  // both; the test-pattern source burns its own clock into the video, so
  // (local clock - clock in the picture) is the glass-to-glass delay.
  import { onMount } from 'svelte';
  import { createVideoSession } from '../lib/session';
  import Screen from './Screen.svelte';
  import type { Screen as ScreenState } from '../lib/session';

  let { sessionLost }: { sessionLost: () => void } = $props();

  let video = $state<HTMLVideoElement>();
  let canvas = $state<HTMLCanvasElement>();
  let mjpeg = $state(false);
  let screen = $state<ScreenState>({ kind: 'message', title: 'Connecting', detail: '', busy: true });
  let clock = $state('');
  let frames = $state<string[]>([]);

  const pad = (n: number, w: number) => String(n).padStart(w, '0');
  function tick() {
    const d = new Date();
    clock = `${pad(d.getHours(), 2)}:${pad(d.getMinutes(), 2)}:${pad(d.getSeconds(), 2)}.${pad(d.getMilliseconds(), 3)}`;
  }

  onMount(() => {
    // Follows the video mode remembered on this device (H.264 or Lowest latency).
    const s = createVideoSession(video!, canvas!, sessionLost);
    const off = s.screen.subscribe((v) => (screen = v));
    const offMode = s.mode.subscribe((m) => (mjpeg = m.active === 'mjpeg'));
    let raf = requestAnimationFrame(function loop() {
      tick();
      raf = requestAnimationFrame(loop);
    });
    // Per-frame timing from the browser, where it exists (Chrome, Safari, Firefox 132+).
    const v = video as HTMLVideoElement & {
      requestVideoFrameCallback?: (cb: (now: number, m: Record<string, number | undefined>) => void) => number;
    };
    let stopped = false;
    if (v.requestVideoFrameCallback) {
      let last = 0;
      const onFrame = (now: number, m: Record<string, number | undefined>) => {
        if (stopped) return;
        const f = (x?: number) => (x === undefined ? '-' : x.toFixed(1));
        const line =
          `#${m.presentedFrames} rtp=${m.rtpTimestamp ?? '-'} recv=${f(m.receiveTime)} ` +
          `present-recv=${m.receiveTime === undefined ? '-' : (now - m.receiveTime).toFixed(1)}ms ` +
          `decode=${f(m.processingDuration === undefined ? undefined : m.processingDuration * 1000)}ms`;
        console.debug('[frame]', line, m);
        if (now - last > 250) {
          last = now;
          frames = [line, ...frames].slice(0, 6);
        }
        v.requestVideoFrameCallback!(onFrame);
      };
      v.requestVideoFrameCallback(onFrame);
    }
    return () => {
      stopped = true;
      cancelAnimationFrame(raf);
      off();
      offMode();
      s.destroy();
    };
  });
</script>

<div class="page">
  <div class="video"><Screen {screen} {mjpeg} bind:video bind:canvas /></div>
  <section>
    <div class="label">Local clock</div>
    <div class="clock" aria-live="off">{clock}</div>
    <p>
      Photograph this page, or record the screen, with the test pattern running. Glass-to-glass delay is the clock
      here minus the clock burned into the picture.
    </p>
    {#if frames.length}
      <div class="label">Frame timing (sampled)</div>
      <pre>{frames.join('\n')}</pre>
    {:else}
      <p class="muted">Per-frame timing needs <code>requestVideoFrameCallback</code>; this browser has none or no frame yet.</p>
    {/if}
  </section>
</div>

<style>
  .page { position: fixed; inset: 0; display: grid; grid-template-columns: minmax(0, 1fr) minmax(280px, 34%); background: var(--bg); }
  .video { position: relative; min-height: 0; }
  section { padding: calc(20px + var(--sat)) calc(20px + var(--sar)) calc(20px + var(--sab)) 20px; overflow: auto; }
  .label { color: var(--muted); font-size: 0.8rem; text-transform: uppercase; letter-spacing: 0.06em; margin-top: 12px; }
  .clock { font: 600 clamp(1.6rem, 4.5vw, 3rem) var(--mono); font-variant-numeric: tabular-nums; }
  p { color: var(--muted); font-size: 0.9rem; }
  pre { margin: 6px 0 0; font: 11px/1.5 var(--mono); white-space: pre-wrap; word-break: break-all; }
  @media (max-aspect-ratio: 1/1) {
    .page { grid-template-columns: 1fr; grid-template-rows: minmax(0, 1fr) auto; }
    section { padding-left: 20px; }
  }
</style>
