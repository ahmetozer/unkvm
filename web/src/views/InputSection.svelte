<!--
  SPDX-License-Identifier: GPL-3.0-only
  SPDX-FileCopyrightText: 2026 Ahmet OZER
-->
<script lang="ts">
  // Settings > Input: the keyboard and mouse state (same lights as the toolbar's K and M), link
  // counters, the target actions (Wake target and Reset HID, with its confirmation) and the touch
  // mode.
  import { onDestroy, onMount } from 'svelte';
  import type { ControlState } from '../lib/control';
  import type { InputController } from '../lib/input';
  import { ageText, errorKinds, hidIndicators, inputCounters, lastKeyText, touchKeyHint, type Led } from '../lib/hidstatus';
  import HelpTip from './HelpTip.svelte';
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
  const forced = $derived(!!touch && !!effective && $touch === 'direct' && $effective === 'touchpad');

  const ledName: Record<Led, string> = { green: 'green', yellow: 'yellow', red: 'red', gray: 'gray' };
  const out = (v: string | null | undefined) => (v ? v.replace('_', ' ').toUpperCase() : 'not reported');
</script>

<div class="input">
  <HelpTip label="Keyboard and mouse lights">
    {#snippet head()}<span>Keyboard and mouse</span>{/snippet}
    Green means the target's USB is awake and reading that device (the keyboard and mouse are plugged in and polled, not suspended). It does not show that the target accepts the keys. If a light is yellow the target has suspended USB or is not reading: it is asleep, powered off, or has no USB host. Use Wake target below.
  </HelpTip>
  <div class="lights">
    <div class="light">
      <i class="led {ledName[ind.keyboard.led]}" aria-hidden="true"></i><span>Keyboard</span><strong>{ind.keyboard.label}</strong>
    </div>
    <div class="light">
      <i class="led {ledName[ind.mouse.led]}" aria-hidden="true"></i><span>Mouse</span><strong>{ind.mouse.label}</strong>
    </div>
  </div>
  <p class="why" data-testid="light-keyboard">{ind.keyboard.detail}.</p>
  <p class="why" data-testid="light-mouse">{ind.mouse.detail}.</p>

  <section class="sent" aria-label="Input received by the server" data-testid="input-counters">
    <h3>Received from this browser</h3>
    {#if counters}
      <dl class="rows">
        <dt>Keys</dt><dd data-testid="count-keys">{counters.keyPresses} presses ({counters.keys} key events), {lastKeyText(counters.lastKeyMs)}</dd>
        <dt>Mouse moves</dt><dd data-testid="count-moves">{counters.moves}</dd>
        <dt>Buttons</dt><dd data-testid="count-buttons">{counters.buttons} events</dd>
        <dt>Wheel</dt><dd data-testid="count-wheel">{counters.wheel} steps</dd>
        {#if st}<dt>HID replies</dt><dd data-testid="count-replies">{st.ok_replies} ok, {st.error_replies} errors</dd>{/if}
      </dl>
      {#if keyHint}<p class="why" data-testid="touch-key-hint" role="status">{keyHint}</p>{/if}
    {:else}
      <p class="why">Nothing received yet (not connected).</p>
    {/if}
  </section>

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
  <dl>
    <div><dt>Last reply</dt><dd>{st ? ageText(st.last_ok_age_ms) : '-'}</dd></div>
    <div><dt>Events sent</dt><dd>{st ? st.events_sent : '-'}</dd></div>
    <div><dt>Errors</dt><dd>{st ? st.error_replies : '-'}</dd></div>
  </dl>
  <dl class="rows">
    <dt>Outputs</dt><dd>keyboard {out(hid?.keyboard_output)}, mouse {out(hid?.mouse_output)}</dd>
    {#if hid}<dt>Lock keys</dt><dd>Caps {hid.leds.caps ? 'on' : 'off'}, Num {hid.leds.num ? 'on' : 'off'}, Scroll {hid.leds.scroll ? 'on' : 'off'}</dd>{/if}
    {#if st}
      <dt>Replies</dt><dd>{st.ok_replies} ok ({st.pings_sent} status polls)</dd>
      <dt>Error kinds</dt><dd>{errorKinds(st.errors)}</dd>
      {#if st.last_error}<dt>Last error</dt><dd class="mono">{st.last_error} ({ageText(st.last_error_age_ms)})</dd>{/if}
      <dt>Resets</dt><dd>{st.resets}</dd>
    {/if}
  </dl>

  <PointerSection {control} {input} />

  <KeepAwakeSection {control} />

  {#if input && touch}
    <div class="touch" role="radiogroup" aria-label="Touch mode">
      <button class="chip" role="radio" aria-checked={$touch === 'touchpad'} class:sel={$touch === 'touchpad'} onclick={() => input.setTouchMode('touchpad')}>
        Touchpad<small>drag moves the pointer</small>
      </button>
      <button class="chip" role="radio" aria-checked={$touch === 'direct'} class:sel={$touch === 'direct'} onclick={() => input.setTouchMode('direct')}>
        Direct<small>tap where you want to click</small>
      </button>
    </div>
    {#if forced}<p class="why">The pointer is relative, so touch always acts as Touchpad.</p>{/if}
  {/if}

</div>

<style>
  .input { display: grid; grid-template-columns: minmax(0, 1fr); gap: 10px; }
  .lights { display: grid; grid-template-columns: 1fr 1fr; gap: 8px; }
  .light { display: flex; align-items: center; gap: 8px; padding: 10px; min-height: 44px; border: 1px solid var(--line); border-radius: 8px; }
  .light span { color: var(--muted); }
  .light strong { margin-left: auto; font-weight: 600; }
  /* Shape as well as colour: green circle, yellow diamond, red square, gray ring. */
  .led { flex: none; width: 9px; height: 9px; border-radius: 50%; display: inline-block; }
  .led.green { background: var(--ok); }
  .led.yellow { background: var(--warn); border-radius: 1px; transform: rotate(45deg) scale(0.9); }
  .led.red { background: var(--danger); border-radius: 1px; }
  .led.gray { border: 1.5px solid var(--muted); }
  dl { display: grid; grid-template-columns: repeat(3, 1fr); gap: 6px; margin: 0; }
  dl div { padding: 6px; border: 1px solid var(--line); border-radius: 8px; }
  dt { color: var(--muted); font-size: 0.75rem; }
  dd { margin: 0; font: 600 0.85rem/1.3 var(--mono); font-variant-numeric: tabular-nums; }
  dl.rows { grid-template-columns: auto 1fr; gap: 2px 12px; }
  dl.rows dt { font-size: 0.8rem; }
  dl.rows dd { font: 0.8rem/1.4 var(--ui); overflow-wrap: anywhere; }
  dl.rows dd.mono { font-family: var(--mono); font-size: 0.75rem; }
  .why { margin: 0; color: var(--muted); font-size: 0.8rem; }
  .sent h3 { margin: 0 0 4px; font-size: 0.85rem; }
  .target { display: grid; gap: 8px; border-top: 1px solid var(--line); padding-top: 10px; }
  .target p { margin: 0; }
  /* Wake target and Reset HID side by side, the "?" after them; the help text below the row. */
  .actionrow { display: grid; grid-template-columns: 1fr 1fr auto; align-items: start; column-gap: 8px; }
  .actionrow > button.text { min-width: 0; }
  .actionrow :global(.helpq) { margin: 0 -4px; align-self: center; }
  .touch { display: grid; grid-template-columns: repeat(2, 1fr); gap: 8px; }
  .chip {
    min-height: 44px;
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
  .chip small { color: var(--muted); font-size: 0.75rem; }
  .chip.sel { border-color: var(--accent); color: var(--accent); }
  .actions { display: grid; grid-template-columns: 1fr 1fr; gap: 8px; }
  .actions.three { grid-template-columns: 1fr 1fr 1fr; }
  button.text {
    min-height: 44px;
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
  .progress { display: flex; align-items: center; gap: 8px; min-height: 44px; }
  .spin { width: 16px; height: 16px; border: 2px solid var(--line); border-top-color: var(--accent); border-radius: 50%; animation: spin 0.8s linear infinite; }
  @keyframes spin { to { transform: rotate(360deg); } }
</style>
