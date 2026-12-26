<!--
  SPDX-License-Identifier: GPL-3.0-only
  SPDX-FileCopyrightText: 2026 Ahmet OZER
-->
<script lang="ts">
  // The remote screen: a <video> (H.264) or a <canvas> ("Lowest latency", MJPEG) letterboxed in
  // the window, with the state overlay on top. `surface` is the element the input code listens
  // on; `picture` holds both and is what the input layer zooms and pans.
  import type { Screen, ScreenAction } from '../lib/session';
  import WakeButton from './WakeButton.svelte';
  import { shapedBox } from '../lib/shape';

  let {
    screen,
    hint = null,
    wake = false,
    aspect = null,
    onAction,
    mjpeg = false,
    surface = $bindable(),
    picture = $bindable(),
    video = $bindable(),
    canvas = $bindable(),
  }: {
    screen: Screen;
    /** Small corner note over a playing picture (e.g. "has not changed for 25 s"). */
    hint?: string | null;
    /** Offer "Wake target" next to the hint (the picture is still, the target may be asleep). */
    wake?: boolean;
    /** Display aspect (w/h) forced by the picture shape setting; null: the frame's own shape. */
    aspect?: number | null;
    onAction?: (a: ScreenAction) => void;
    mjpeg?: boolean;
    surface?: HTMLElement;
    picture?: HTMLElement;
    video?: HTMLVideoElement;
    canvas?: HTMLCanvasElement;
  } = $props();

  // With a forced shape the picture elements are laid out in the fitted box with object-fit: fill
  // (non-square pixels); the input layer maps pointer positions over the same box (Main's adapter).
  let area = $state({ width: 0, height: 0 });
  $effect(() => {
    if (!surface || typeof ResizeObserver === 'undefined') return;
    const ro = new ResizeObserver(() => (area = { width: surface!.clientWidth, height: surface!.clientHeight }));
    ro.observe(surface);
    area = { width: surface.clientWidth, height: surface.clientHeight };
    return () => ro.disconnect();
  });
  const box = $derived(shapedBox(area, aspect));
  const boxStyle = $derived(box ? `left:${box.left}px;top:${box.top}px;width:${box.width}px;height:${box.height}px;inset:auto;object-fit:fill` : '');

  const label: Record<ScreenAction, string> = {
    start: 'Start video',
    retry: 'Retry',
    mjpeg: 'Use Lowest latency',
  };
  // The input layer listens on the surface (and cancels touchstart there): keep the buttons' own
  // presses from reaching it, or a tap would also click on the target and never become a click here.
  function ownPresses(node: HTMLElement) {
    const keep = (e: Event) => e.stopPropagation();
    const types = ['pointerdown', 'pointerup', 'pointermove', 'touchstart', 'mousedown', 'contextmenu', 'wheel'];
    types.forEach((t) => node.addEventListener(t, keep));
    return { destroy: () => types.forEach((t) => node.removeEventListener(t, keep)) };
  }
</script>

<div class="surface" bind:this={surface}>
  <div class="picture" bind:this={picture} class:hidden={screen.kind !== 'playing'}>
    <video bind:this={video} muted playsinline autoplay disablepictureinpicture disableremoteplayback class:off={mjpeg} style={boxStyle} data-shaped={box ? 'true' : undefined}></video>
    <canvas bind:this={canvas} width="0" height="0" class:off={!mjpeg} style={boxStyle} data-shaped={box ? 'true' : undefined}></canvas>
  </div>
  {#if screen.kind === 'message'}
    <div class="state" role="status" aria-live="polite">
      {#if screen.busy}<span class="spin" aria-hidden="true"></span>{/if}
      <h2>{screen.title}</h2>
      {#if screen.detail}<p>{screen.detail}</p>{/if}
      {#if screen.actions?.length}
        <div class="actions" role="group" use:ownPresses>
          {#each screen.actions as a (a)}
            <button class:primary={a !== 'mjpeg'} onclick={() => onAction?.(a)}>{label[a]}</button>
          {/each}
        </div>
      {/if}
    </div>
  {:else if hint}
    <div class="hint" role="status">{hint}{#if wake}<WakeButton compact />{/if}</div>
  {/if}
</div>

<style>
  .surface {
    position: absolute;
    inset: 0;
    background: #000;
    overflow: hidden;
    touch-action: none; /* the input layer owns gestures here */
    user-select: none;
    -webkit-user-select: none;
  }
  .picture { position: absolute; inset: 0; }
  video, canvas {
    position: absolute;
    inset: 0;
    width: 100%;
    height: 100%;
    object-fit: contain;
    background: #000;
    -webkit-touch-callout: none;
  }
  .hidden { visibility: hidden; }
  .off { display: none; }
  .state {
    position: absolute;
    inset: 0;
    display: grid;
    place-content: center;
    justify-items: center;
    gap: 8px;
    padding: calc(24px + var(--sat)) calc(24px + var(--sar)) calc(24px + var(--sab)) calc(24px + var(--sal));
    text-align: center;
    color: #e8eaed;
    pointer-events: none;
  }
  h2 { margin: 0; font-size: 1.25rem; font-weight: 600; }
  p { margin: 0; max-width: 34rem; color: #98a0ab; font-size: 0.95rem; }
  .actions { display: flex; flex-wrap: wrap; gap: 8px; justify-content: center; margin-top: 6px; pointer-events: auto; }
  .actions button {
    font: inherit;
    font-size: 0.95rem;
    padding: 10px 16px;
    min-height: 44px;
    border-radius: 10px;
    border: 1px solid #3a414b;
    background: #1c2027;
    color: #e8eaed;
    cursor: pointer;
  }
  .actions button.primary { background: #2f6fde; border-color: #2f6fde; color: #fff; }
  .hint {
    position: absolute;
    right: calc(8px + var(--sar));
    bottom: calc(8px + var(--sab) + var(--dock-clear, 0px));
    max-width: min(60%, 28rem);
    padding: 4px 10px;
    border-radius: 8px;
    background: rgba(20, 22, 26, 0.72);
    color: #c9ced6;
    font-size: 0.78rem;
    pointer-events: none;
  }
  .spin {
    width: 22px;
    height: 22px;
    border-radius: 50%;
    border: 2px solid #3a414b;
    border-top-color: #5b9dff;
    animation: spin 0.9s linear infinite;
  }
  @keyframes spin { to { transform: rotate(360deg); } }
</style>
