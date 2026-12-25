<!--
  SPDX-License-Identifier: GPL-3.0-only
  SPDX-FileCopyrightText: 2026 Ahmet OZER
-->
<script lang="ts">
  // Settings > Input: the keyboard and mouse state in one line (same lights as the toolbar's K
  // and M), the target actions (Wake target and Reset HID, with its confirmation), the pointer,
  // the touch mode and keep awake. What was received, the HID link counters, outputs and lock
  // keys are behind "Details".
  import { onDestroy, onMount } from 'svelte';
  import type { ControlState } from '../lib/control';
  import type { InputController } from '../lib/input';
  import { ageText, errorKinds, hidIndicators, inputCounters, lastKeyText, touchKeyHint, type Led } from '../lib/hidstatus';
  import HelpTip from './HelpTip.svelte';
  import Fold from './Fold.svelte';
  import PointerSection from './PointerSection.svelte';
  import KeepAwakeSection from './KeepAwakeSection.svelte';
  import WakeButton from './WakeButton.svelte';
  import { ResetFlow, resetOffer, whoText, type ResetView } from '../lib/hidreset';

  let { control, input = null }: { control: ControlState; input?: InputController | null } = $props();

  const ind = $derived(hidIndicators(control.open, control.hid, control.helper ?? null));
  const st = $derived(control.hidStats);
  const hid = $derived(control.hid);

  // The counters' ages move on between messages: a clock tick re-reads them.
  let now = $state(Date.now());
  onMount(() => {
    const t = setInterval(() => (now = Date.now()), 1000);
    return () => clearInterval(t);
  });
  const counters = $derived(inputCounters(control.inputStats, control.inputStatsAt, now));
  const touchDevice = typeof window !== 'undefined' && (navigator.maxTouchPoints > 0 || !!window.matchMedia?.('(pointer: coarse)').matches);
  const keyHint = $derived(touchKeyHint(counters, touchDevice));

  const offer = $derived(resetOffer(st));
  const onHelper = $derived(offer?.by === 'helper');
  const canReplug = $derived(!!offer?.levels.includes('replug'));
  // Nothing can be reset now: the button says why at once instead of asking.
  const unavailable = $derived(offer && offer.levels.length === 0 ? (offer.note ?? 'Reset HID is not available.') : null);

  const flow = new ResetFlow();
  let view = $state<ResetView>({ phase: 'idle', message: '' });
  const off = flow.view.subscribe((v) => (view = v));
  onDestroy(() => {
    off();
    flow.destroy();
  });

  // svelte-ignore state_referenced_locally
  const touch = input?.touchMode;
  // svelte-ignore state_referenced_locally
  const effective = input?.effectiveMode;
  // svelte-ignore state_referenced_locally
  const penAsPen = input?.penAsPen;
  const forced = $derived(!!touch && !!effective && $touch === 'direct' && $effective === 'touchpad');
  const digitizer = $derived(control.hid?.digitizer ?? null);
  // The chip that is on: the choice, or what stands in for Touchscreen on a device without it.
  const chosen = $derived(touch && effective && $touch === 'touchscreen' && !digitizer?.touch ? $effective : touch ? $touch : null);

  const ledName: Record<Led, string> = { green: 'green', yellow: 'yellow', red: 'red', gray: 'gray' };
  const out = (v: string | null | undefined) => (v ? v.replace('_', ' ').toUpperCase() : 'not reported');
</script>

<div class="input">
  <HelpTip label="Keyboard and mouse lights">
    {#snippet head()}
      <span class="light"><i class="led {ledName[ind.keyboard.led]}" aria-hidden="true"></i>Keyboard <strong>{ind.keyboard.label}</strong></span>
      <span class="light"><i class="led {ledName[ind.mouse.led]}" aria-hidden="true"></i>Mouse <strong>{ind.mouse.label}</strong></span>
    {/snippet}
    Green means the target's USB is awake and reading that device (the keyboard and mouse are plugged in and polled, not suspended). It does not show that the target accepts the keys. If a light is yellow the target has suspended USB or is not reading: it is asleep, powered off, or has no USB host. Use Wake target below.
  </HelpTip>
  <!-- In words only when a light is not green; else the sentence is under Details. -->
  {#if ind.keyboard.led !== 'green'}<p class="why" data-testid="light-keyboard">{ind.keyboard.detail}.</p>{/if}
  {#if ind.mouse.led !== 'green'}<p class="why" data-testid="light-mouse">{ind.mouse.detail}.</p>{/if}
  {#if keyHint}<p class="why" data-testid="touch-key-hint" role="status">{keyHint}</p>{/if}

  <div class="target" aria-live="polite" data-testid="target-actions">
    <div class="actionrow">
      <WakeButton />
      <button type="button" class="text" disabled={view.phase === 'running'} onclick={() => flow.ask(unavailable)} data-testid="reset-button">Reset HID…</button>
      <HelpTip label="Wake target and Reset HID">
        <p>Wake target taps Left Shift and nudges the mouse by one unit and back, nothing else, to wake a sleeping target. Works while this panel is open.</p>
        <p>Reset HID is the next step when the target still ignores the keyboard or mouse. It is done by {whoText(offer?.by)}. With a HID microcontroller its reset line is pulsed: the target sees the keyboard and mouse unplugged and plugged in again. With a USB gadget, queued input is dropped and every key and button is released; the USB connection stays.{#if canReplug} Re-plug USB, offered in the confirmation, disconnects the whole USB gadget and connects it again, so the microphone also drops for a moment.{/if}</p>
        {#if offer?.note}<p data-testid="reset-note">{offer.note}</p>{/if}
      </HelpTip>
    </div>
    {#if view.phase === 'confirm'}
      <p class="why">Reset the keyboard and mouse{onHelper ? ' on the USB helper' : ''}? Held keys and buttons are released.</p>
      <div class="actions" class:three={canReplug}>
        <button class="text" onclick={() => flow.cancel()}>Cancel</button>
        <button class="text danger" onclick={() => flow.confirm('reset')} data-testid="reset-confirm">Reset</button>
        {#if canReplug}<button class="text danger" onclick={() => flow.confirm('replug')} data-testid="replug-confirm">Re-plug USB</button>{/if}
      </div>
    {:else if view.phase === 'running'}
      <p class="progress"><span class="spin" aria-hidden="true"></span>{view.message}</p>
    {:else if view.phase === 'done'}
      <p class="ok" role="status" data-testid="reset-result">{view.message}</p>
    {:else if view.phase === 'failed'}
      <p class="err" role="alert" data-testid="reset-result">{view.message}</p>
    {/if}
  </div>

  <PointerSection {control} {input} />
  {#if input && touch}
    <HelpTip label="Touch mode">
      {#snippet head()}<span>Touch</span>{/snippet}
      {#snippet value()}
        <span class="touch" role="radiogroup" aria-label="Touch mode">
          <button class="chip" role="radio" aria-checked={chosen === 'touchpad'} class:sel={chosen === 'touchpad'} onclick={() => input.setTouchMode('touchpad')}>Touchpad</button>
          <button class="chip" role="radio" aria-checked={chosen === 'direct'} class:sel={chosen === 'direct'} onclick={() => input.setTouchMode('direct')}>Direct</button>
          {#if digitizer?.touch}
            <button class="chip" role="radio" aria-checked={chosen === 'touchscreen'} class:sel={chosen === 'touchscreen'} onclick={() => input.setTouchMode('touchscreen')} data-testid="touch-screen">Touchscreen</button>
          {/if}
        </span>
      {/snippet}
      On a touch screen. Touchpad: a drag moves the target's pointer, a tap clicks where it is. Direct: tap where you want to click.{#if digitizer?.touch} Touchscreen: your fingers touch the target's screen, gestures included (up to {digitizer.contacts} at once); pinching no longer zooms this view.{/if} This browser remembers it.
    </HelpTip>
    {#if forced}<p class="why">The pointer is relative, so touch always acts as Touchpad.</p>{/if}
  {/if}
  {#if input && penAsPen && digitizer?.pen}
    <HelpTip label="Pen">
      {#snippet head()}<span>Pen</span>{/snippet}
      {#snippet value()}
        <span class="touch" role="radiogroup" aria-label="Pen">
          <button class="chip" role="radio" aria-checked={$penAsPen} class:sel={$penAsPen} onclick={() => input.setPenAsPen(true)}>As pen</button>
          <button class="chip" role="radio" aria-checked={!$penAsPen} class:sel={!$penAsPen} onclick={() => input.setPenAsPen(false)}>As mouse</button>
        </span>
      {/snippet}
      A stylus such as Apple Pencil. As pen: the target gets a real pen, with pressure, tilt, hover, the side button and the eraser where your pen reports them. As mouse: it clicks and drags like a mouse. This browser remembers it.
    </HelpTip>
  {/if}

  <KeepAwakeSection {control} />

  <Fold label="Details" summary={counters ? `${counters.keyPresses} key presses received` : ''} testid="input-details">
    {#if ind.keyboard.led === 'green'}<p class="why" data-testid="light-keyboard">{ind.keyboard.detail}.</p>{/if}
    {#if ind.mouse.led === 'green'}<p class="why" data-testid="light-mouse">{ind.mouse.detail}.</p>{/if}
    <section class="sent" aria-label="Input received by the server" data-testid="input-counters">
      <h4>Received from this browser</h4>
      {#if counters}
        <dl class="figs">
          <dt>Keys</dt><dd data-testid="count-keys">{counters.keyPresses} presses ({counters.keys} key events), {lastKeyText(counters.lastKeyMs)}</dd>
          <dt>Mouse moves</dt><dd data-testid="count-moves">{counters.moves}</dd>
          <dt>Buttons</dt><dd data-testid="count-buttons">{counters.buttons} events</dd>
          <dt>Wheel</dt><dd data-testid="count-wheel">{counters.wheel} steps</dd>
        </dl>
      {:else}
        <p class="why">Nothing received yet (not connected).</p>
      {/if}
    </section>
    <section class="sent" aria-label="HID link">
      <h4>HID</h4>
      <dl class="figs">
        <dt>Outputs</dt><dd>keyboard {out(hid?.keyboard_output)}, mouse {out(hid?.mouse_output)}</dd>
        {#if hid}<dt>Lock keys</dt><dd>Caps {hid.leds.caps ? 'on' : 'off'}, Num {hid.leds.num ? 'on' : 'off'}, Scroll {hid.leds.scroll ? 'on' : 'off'}</dd>{/if}
        <dt>Last reply</dt><dd>{st ? ageText(st.last_ok_age_ms) : '-'}</dd>
        <dt>Events sent</dt><dd>{st ? st.events_sent : '-'}</dd>
        {#if st}
          <dt>Replies</dt><dd data-testid="count-replies">{st.ok_replies} ok ({st.pings_sent} status polls), {st.error_replies} errors</dd>
          <dt>Error kinds</dt><dd>{errorKinds(st.errors)}</dd>
          {#if st.last_error}<dt>Last error</dt><dd class="mono">{st.last_error} ({ageText(st.last_error_age_ms)})</dd>{/if}
          <dt>Resets</dt><dd>{st.resets}</dd>
        {/if}
      </dl>
    </section>
  </Fold>
</div>

<style>
  .input { display: grid; grid-template-columns: minmax(0, 1fr); gap: 10px; }
  .input > :global(.helprow) { flex-wrap: wrap; column-gap: 14px; }
  .light { display: inline-flex; align-items: center; gap: 6px; color: var(--muted); }
  .light strong { color: var(--text); font-weight: 600; }
  /* Shape as well as colour: green circle, yellow diamond, red square, gray ring. */
  .led { flex: none; width: 9px; height: 9px; border-radius: 50%; display: inline-block; }
  .led.green { background: var(--ok); }
  .led.yellow { background: var(--warn); border-radius: 1px; transform: rotate(45deg) scale(0.9); }
  .led.red { background: var(--danger); border-radius: 1px; }
  .led.gray { border: 1.5px solid var(--muted); }
  .why { margin: 0; color: var(--muted); font-size: 0.8rem; }
  .sent h4 { margin: 0 0 3px; font-size: 0.8rem; font-weight: 600; }
  .target { display: grid; gap: 8px; }
  .target p { margin: 0; }
  /* Wake target and Reset HID side by side, the "?" after them; the help text below the row. */
  .actionrow { display: grid; grid-template-columns: 1fr 1fr auto; align-items: start; column-gap: 8px; }
  .actionrow > button.text { min-width: 0; }
  .actionrow :global(.helpq) { margin: 0 -4px; align-self: center; }
  .touch { display: inline-flex; flex-wrap: wrap; gap: 6px; }
  .touch .chip { justify-items: center; text-align: center; padding: 6px 12px; font-size: 0.85rem; }
  .chip {
    min-height: var(--ctl, 44px);
    padding: 8px 10px;
    display: grid;
    justify-items: start;
    text-align: left;
    background: var(--panel-2);
    border: 1px solid var(--line);
    border-radius: 10px;
    color: var(--text);
    font: inherit;
    cursor: pointer;
  }
  .chip.sel { border-color: var(--accent); color: var(--accent); }
  .actions { display: grid; grid-template-columns: 1fr 1fr; gap: 8px; }
  .actions.three { grid-template-columns: 1fr 1fr 1fr; }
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
  button:disabled { opacity: 0.6; }
  button.danger { border-color: var(--danger); color: var(--danger); }
  .ok { color: var(--ok); }
  .err { color: var(--danger); }
  .progress { display: flex; align-items: center; gap: 8px; min-height: var(--ctl, 44px); }
  .spin { width: 16px; height: 16px; border: 2px solid var(--line); border-top-color: var(--accent); border-radius: 50%; animation: spin 0.8s linear infinite; }
  @keyframes spin { to { transform: rotate(360deg); } }
</style>
