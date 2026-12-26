<!--
  SPDX-License-Identifier: GPL-3.0-only
  SPDX-FileCopyrightText: 2026 Ahmet OZER
-->
<script lang="ts">
  // The Settings panel: one place for everything that is not on the video screen. A modal dialog:
  // a full-screen sheet on a phone (fixed header, scrolling body), a side drawer on a tablet or
  // desktop that leaves the video visible. While it is open no input goes to the remote machine
  // (Main pauses the input layer). Closes with the close button, Escape or a tap on the backdrop.
  //
  // What is in the open and what is not: a control someone changes stays in the open, one line
  // high where it fits (label, "?", control). Live figures, device details and set-once network
  // or timing numbers are behind one closed line per section (views/Fold.svelte) that shows the
  // one figure worth a glance. A sentence that only repeats a control's state is not shown; a
  // problem always is. Sections are in the order of use: what is tuned daily first, diagnostics
  // (video processing, USB helper, about) last.
  import { onMount } from 'svelte';
  import { emptyView, getFullStats, getSettings, putSettings, viewFromStats, type Settings } from '../lib/bandwidth';
  import { clientId } from '../lib/player';
  import {
    codecInUse,
    encoderUnavailable,
    linkFromStats,
    parseChoice,
    parseEncoderChoice,
    processingFromStats,
    serverFromStats,
    type EncoderChoice,
    type JpegChoice,
  } from '../lib/processing';
  import { closeOpenHelp } from '../lib/helptip';
  import { loadUnsaved, saveSettings, unsavedText, type Unsaved } from '../lib/save';
  import { applyChange, FOCUSABLE, panelKey, sectionTitle, tabTarget, type SectionId } from '../lib/settingspanel';
  import type { InputController } from '../lib/input';
  import type { ControlState } from '../lib/control';
  import type { VideoStats } from '../lib/stats';
  import type { ModeState, VideoMode } from '../lib/videomode';
  import type { MjpegStats } from '../lib/mjpeg';
  import type { MjpegLimits } from '../lib/mjpegcap';
  import { defaultShape, type ShapePref } from '../lib/shape';
  import VideoSection from './VideoSection.svelte';
  import ProcessingSection from './ProcessingSection.svelte';
  import InputSection from './InputSection.svelte';
  import HelperSection from './HelperSection.svelte';
  import AboutSection from './AboutSection.svelte';
  import SoundSection from './SoundSection.svelte';
  import type { SoundState, SoundView } from '../lib/sound';
  import type { MicDsp, MicState, MicView } from '../lib/mic';
  import MicSection from './MicSection.svelte';
  import type { CameraPrefs, CameraState, CameraStats, CameraView } from '../lib/camera';
  import { emptyCameraStats } from '../lib/camera';
  import CameraSection from './CameraSection.svelte';
  import RemoteSection from './RemoteSection.svelte';
  import MediaSection from './MediaSection.svelte';
  import { loadMedia, mediaSectionShown, type MediaStatus } from '../lib/media';
  import McpSection from './McpSection.svelte';
  import type { McpState } from '../lib/mcp';
  import { remoteInfo, forget, readInfo } from '../lib/remote/keeper';
  import { revokeAll } from '../lib/remote/resume';
  import { remoteKv, request, tunnelled, type LinkKind } from '../lib/link';
  import { fetchNat, RemoteSwitch } from '../lib/remote/settings';

  let {
    onClose,
    section = null,
    mode,
    setMode,
    mjpegStats,
    limits,
    setLimits,
    shape = defaultShape,
    setShape = () => {},
    shapeText = 'as captured',
    control,
    stats,
    input = null,
    statsOn = $bindable(false),
    signOut,
    linkKind = 'direct',
    remote = false,
    initialStats = null,
    initialSettings = null,
    sound = null,
    toggleSound = () => {},
    mic = null,
    toggleMic = () => {},
    setMicDsp = () => {},
    camera = null,
    cameraStats = emptyCameraStats,
    toggleCamera = () => {},
    setCameraPrefs = () => {},
    refreshCamera = () => {},
    setVolume = () => {},
    initialMedia = null,
    mcp = null,
    refreshMcp = () => {},
    resetToolbar,
  }: {
    onClose: () => void;
    /** Scroll to this section when the panel opens. */
    section?: SectionId | null;
    mode: ModeState;
    setMode: (m: VideoMode) => void;
    mjpegStats: MjpegStats;
    limits: MjpegLimits;
    setLimits: (l: MjpegLimits) => void;
    shape: ShapePref;
    setShape: (s: ShapePref) => void;
    /** What is in force and where it comes from, in words. */
    shapeText: string;
    control: ControlState;
    /** The browser's own WebRTC figures. */
    stats: VideoStats;
    input?: InputController | null;
    statsOn?: boolean;
    signOut: () => void;
    /** How the device is reached now. */
    linkKind?: LinkKind;
    /** Through the remote tunnel ("Lowest latency" uses its data channel). */
    remote?: boolean;
    /** A stats document to start from (tests); the poll replaces it. */
    // eslint-disable-next-line @typescript-eslint/no-explicit-any
    initialStats?: any;
    initialSettings?: Settings | null;
    /** The target's sound (none in tests that do not need it). */
    sound?: (SoundState & { view: SoundView }) | null;
    toggleSound?: () => void;
    /** The page's microphone towards the target (none in tests that do not need it). */
    mic?: (MicState & { view: MicView; echoHint?: boolean }) | null;
    toggleMic?: () => void;
    setMicDsp?: (k: keyof MicDsp, v: boolean) => void;
    /** The page's camera towards the target (none in tests that do not need it). */
    camera?: (CameraState & { view: CameraView }) | null;
    cameraStats?: CameraStats;
    toggleCamera?: () => void;
    setCameraPrefs?: (p: Partial<CameraPrefs>) => void;
    refreshCamera?: () => void;
    setVolume?: (v: number) => void;
    /** Virtual media's status to start from (tests); fetched when the panel opens. */
    initialMedia?: MediaStatus | null;
    /** AI access (MCP), polled by the main screen; null until known. */
    mcp?: McpState | null;
    refreshMcp?: () => void;
    /** Put the toolbar back at the top centre (the row is left out without it). */
    resetToolbar?: () => void;
  } = $props();

  // svelte-ignore state_referenced_locally
  let raw = $state<any>(initialStats);
  // svelte-ignore state_referenced_locally
  let settings = $state<Settings | null>(initialSettings);
  let note = $state('');
  // svelte-ignore state_referenced_locally
  let media = $state<MediaStatus | null>(initialMedia);
  // Shown when configured here or on the USB helper; greyed with the reason when unusable (or
  // when the status could not be read). Asked again every 5 s until there is something to show
  // (the section then keeps itself up to date).
  const mediaShown = $derived(mediaSectionShown(media));
  let caState = $state<{ present: boolean; fingerprint: string | null } | null>(null);
  const apple = typeof navigator !== 'undefined' && (/iPhone|iPad|iPod/.test(navigator.userAgent) || (/Macintosh/.test(navigator.userAgent) && navigator.maxTouchPoints > 1));
  async function signOutAll(): Promise<string> {
    const ok = await revokeAll(remoteKv(), request);
    void readInfo(remoteKv());
    return ok ? 'Every remembered login is signed out (until the device restarts).' : 'The device did not accept it (is remote access on?).';
  }
  const remoteSwitch = new RemoteSwitch(request, remoteKv(), () => linkKind === 'remote' || tunnelled());
  const swState = remoteSwitch.state;
  // eslint-disable-next-line @typescript-eslint/no-explicit-any
  let natStatus = $state<Record<string, any> | null>(null);
  async function pollRemote() {
    await remoteSwitch.load();
    if (remoteSwitch.current.settings?.enabled) natStatus = await fetchNat(request);
  }
  let error = $state('');
  let unsaved = $state<Unsaved | null>(null);
  let saving = $state(false);
  async function pollUnsaved() {
    unsaved = (await loadUnsaved()) ?? unsaved;
  }
  async function save() {
    saving = true;
    error = '';
    try {
      unsaved = (await saveSettings()) ?? unsaved;
    } catch (e) {
      error = (e as Error).message;
    }
    saving = false;
  }
  let decoderBusy = $state(false);
  let encoderBusy = $state(false);
  let dialog = $state<HTMLElement>();
  let body = $state<HTMLElement>();
  let closeBtn = $state<HTMLButtonElement>();

  const view = $derived(raw ? viewFromStats(raw) : emptyView);
  const choice = $derived<JpegChoice | null>(parseChoice(settings?.jpeg_decoder) ?? parseChoice(raw?.video?.jpeg_decoder_choice));
  const encChoice = $derived<EncoderChoice | null>(parseEncoderChoice(settings?.encoder) ?? parseEncoderChoice(raw?.video?.encoder_choice));
  const encOff = $derived(encoderUnavailable(settings?.encoder_unavailable));
  const proc = $derived(processingFromStats(raw, choice, encChoice));
  // WebRTC mode: what this browser decodes, else what the device last encoded.
  const codec = $derived(codecInUse(mode.active === 'mjpeg' ? null : stats?.codec, raw?.video?.codec));
  const server = $derived(serverFromStats(raw));
  const link = $derived(linkFromStats(raw, clientId));

  async function poll() {
    try {
      raw = await getFullStats();
    } catch {
      /* keep the last figures */
    }
  }

  async function change(patch: Parameters<typeof putSettings>[0]) {
    error = '';
    try {
      const r = await applyChange(putSettings, patch);
      settings = r.settings;
      note = r.note;
      poll();
      void pollUnsaved();
    } catch (e) {
      error = (e as Error).message;
    }
  }

  async function pickDecoder(c: JpegChoice) {
    decoderBusy = true;
    await change({ jpeg_decoder: c });
    decoderBusy = false;
  }

  async function pickEncoder(c: EncoderChoice) {
    encoderBusy = true;
    await change({ encoder: c });
    encoderBusy = false;
  }

  function onKey(e: KeyboardEvent) {
    const k = panelKey(e);
    if (!k) return;
    if (k.kind === 'close') {
      e.preventDefault();
      e.stopPropagation();
      // An open help text closes first; the next Escape closes the panel.
      if (!closeOpenHelp()) onClose();
      return;
    }
    if (!dialog) return;
    const items = [...dialog.querySelectorAll<HTMLElement>(FOCUSABLE)].filter((x) => x.offsetParent !== null || x === document.activeElement);
    const at = items.indexOf(document.activeElement as HTMLElement);
    const to = tabTarget(at, items.length, k.shift);
    if (to >= 0 && (at < 0 || (k.shift && at === 0) || (!k.shift && at === items.length - 1))) {
      e.preventDefault();
      items[to].focus();
    }
  }

  /**
   * Scroll to the section and stay there while the sections above it still fill in (they load after
   * the panel opens), until the user touches the panel or 1.5 s have passed.
   */
  function follow(box: HTMLElement, id: SectionId): () => void {
    const go = () => {
      const el = box.querySelector<HTMLElement>(`#sec-${id}`);
      if (el) box.scrollTop = el.getBoundingClientRect().top - box.getBoundingClientRect().top + box.scrollTop - 8;
    };
    go();
    const types = ['pointerdown', 'wheel', 'touchstart', 'keydown'];
    const grown = new MutationObserver(go);
    grown.observe(box, { childList: true, subtree: true, characterData: true });
    const stop = () => {
      grown.disconnect();
      clearTimeout(t);
      types.forEach((n) => box.removeEventListener(n, stop));
    };
    const t = setTimeout(stop, 1500);
    types.forEach((n) => box.addEventListener(n, stop, { passive: true }));
    return stop;
  }

  onMount(() => {
    void readInfo(remoteKv());
    const askMedia = () => {
      if (!mediaShown) void loadMedia(request).then((m) => (media = m));
    };
    askMedia();
    const mediaTimer = setInterval(askMedia, 5000);
    request('/api/tls', { credentials: 'same-origin', cache: 'no-store' })
      .then((r) => (r.ok ? r.json() : null))
      .then((j) => (caState = j ? { present: j.ca_present === true, fingerprint: j.ca_fingerprint ?? null } : null))
      .catch(() => {});
    const opener = document.activeElement as HTMLElement | null;
    const html = document.documentElement;
    const was = html.style.overflow;
    html.style.overflow = 'hidden';
    window.addEventListener('keydown', onKey, true);
    closeBtn?.focus({ preventScroll: true });
    const unfollow = section && body ? follow(body, section) : () => {};
    getSettings().then((s) => (settings = s)).catch((e) => (error = (e as Error).message));
    poll();
    const t = setInterval(poll, 1000);
    void pollUnsaved();
    const tu = setInterval(() => void pollUnsaved(), 2000);
    void pollRemote();
    const tr = setInterval(() => void pollRemote(), 5000);
    return () => {
      clearInterval(t);
      clearInterval(tr);
      clearInterval(tu);
      clearInterval(mediaTimer);
      unfollow();
      window.removeEventListener('keydown', onKey, true);
      html.style.overflow = was;
      // Back to where the user was (the gear), unless that element is gone.
      if (opener && opener.isConnected) opener.focus({ preventScroll: true });
    };
  });
</script>

<!-- A tap or click outside the sheet closes it; the key for that is Escape (below). -->
<!-- svelte-ignore a11y_click_events_have_key_events, a11y_no_static_element_interactions -->
<div class="backdrop" data-testid="settings-backdrop" onclick={onClose}></div>
<div class="sheet" role="dialog" aria-modal="true" aria-labelledby="settings-title" bind:this={dialog} data-testid="settings-panel">
  <header>
    <h2 id="settings-title">Settings</h2>
    <button class="close" bind:this={closeBtn} onclick={onClose} aria-label="Close settings">
      <svg viewBox="0 0 24 24" aria-hidden="true"><path d="M6 6l12 12M18 6L6 18" /></svg>
    </button>
  </header>
  {#if note}<p class="note" role="status">{note}</p>{/if}
  {#if error}<p class="err" role="alert">{error}</p>{/if}
  <div class="body" bind:this={body} data-testid="settings-scroll">
    <section id="sec-video" aria-labelledby="h-video">
      <h3 id="h-video">{sectionTitle('video')}</h3>
      <VideoSection {remote} {mode} {setMode} {mjpegStats} {limits} {setLimits} {shape} {setShape} {shapeText} {settings} {view} {change} {codec} onNote={(n) => (note = n)} />
    </section>
    {#if sound}
      <section id="sec-sound" aria-labelledby="h-sound">
        <h3 id="h-sound">{sectionTitle('sound')}</h3>
        <SoundSection {sound} onToggle={toggleSound} {setVolume} mjpeg={mode.active === 'mjpeg'} />
        {#if mic && mic.status && mic.status.source !== 'off'}<MicSection {mic} onToggle={toggleMic} setDsp={setMicDsp} />{/if}
      </section>
    {/if}
    {#if camera && camera.status}
      <section id="sec-camera" aria-labelledby="h-camera">
        <h3 id="h-camera">{sectionTitle('camera')}</h3>
        <CameraSection {camera} stats={cameraStats} onToggle={toggleCamera} setPrefs={setCameraPrefs} refresh={refreshCamera} />
      </section>
    {/if}
    <section id="sec-input" aria-labelledby="h-input">
      <h3 id="h-input">{sectionTitle('input')}</h3>
      <InputSection {control} {input} onChanged={() => void pollUnsaved()} />
    </section>
    {#if mediaShown}
      <section id="sec-media" aria-labelledby="h-media">
        <h3 id="h-media">{sectionTitle('media')}</h3>
        <MediaSection initial={media} remote={linkKind === 'remote' || tunnelled()} />
      </section>
    {/if}
    {#if mcp}
      <section id="sec-ai" aria-labelledby="h-ai">
        <h3 id="h-ai">{sectionTitle('ai')}</h3>
        <McpSection st={mcp} remote={linkKind === 'remote' || tunnelled()} onChange={refreshMcp} />
      </section>
    {/if}
    <section id="sec-remote" aria-labelledby="h-remote">
      <h3 id="h-remote">{sectionTitle('remote')}</h3>
      <RemoteSection info={$remoteInfo} {linkKind} onForget={() => void forget(remoteKv())} onSignOutAll={signOutAll} ca={caState} {apple}
        sw={$swState}
        nat={natStatus}
        onToggle={() => remoteSwitch.toggle()}
        onConfirm={() => void remoteSwitch.confirmed().then(pollRemote)}
        onCancel={() => remoteSwitch.cancel()}
        onChange={(p) => void remoteSwitch.change(p).then(pollRemote)} />
    </section>
    <section id="sec-processing" aria-labelledby="h-processing">
      <h3 id="h-processing">{sectionTitle('processing')}</h3>
      <ProcessingSection info={proc} {choice} busy={decoderBusy} onPick={pickDecoder} encoderChoice={encChoice} encoderUnavailable={encOff} {encoderBusy} onPickEncoder={pickEncoder} />
    </section>
    {#if control.helper}
      <section id="sec-helper" aria-labelledby="h-helper">
        <h3 id="h-helper">{sectionTitle('helper')}</h3>
        <HelperSection {control} />
      </section>
    {/if}
    <section id="sec-about" aria-labelledby="h-about">
      <h3 id="h-about">{sectionTitle('about')}</h3>
      <AboutSection {server} {link} {stats} {control} mjpeg={mode.active === 'mjpeg'} mjpegTransport={mjpegStats.transport} bind:statsOn {signOut} {resetToolbar} />
    </section>
  </div>
  {#if unsaved}
    <footer>
      <p role="status" data-testid="settings-unsaved">{unsavedText(unsaved)}</p>
      <button class="save" disabled={saving || unsaved.readOnly || !unsaved.keys.length} onclick={save} data-testid="settings-save">Save</button>
    </footer>
  {/if}
</div>

<style>
  .backdrop {
    position: fixed;
    inset: 0;
    z-index: 20;
    background: rgb(0 0 0 / 0.4);
    touch-action: none;
  }
  /* Phone (and any small window): the whole screen. */
  .sheet {
    position: fixed;
    inset: 0;
    z-index: 21;
    display: flex;
    flex-direction: column;
    min-height: 0;
    background: var(--panel);
    color: var(--text);
    font-size: 0.9rem;
    overscroll-behavior: contain;
    /* Height of a button, select or chip in the sections: 36 px for a mouse, a finger's 44 px
       wherever there is a touch screen. */
    --ctl: 36px;
  }
  @media (any-pointer: coarse) { .sheet { --ctl: 44px; } }
  header {
    flex: none;
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: 8px;
    padding: calc(6px + var(--sat)) calc(8px + var(--sar)) 6px calc(16px + var(--sal));
    border-bottom: 1px solid var(--line);
    background: var(--panel);
  }
  footer {
    flex: none;
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: 8px;
    padding: 8px calc(16px + var(--sar)) calc(8px + var(--sab)) calc(16px + var(--sal));
    border-top: 1px solid var(--line);
  }
  footer p { margin: 0; min-width: 0; color: var(--muted); font-size: 0.8rem; }
  .save {
    flex: none;
    min-height: var(--ctl);
    padding: 0 20px;
    background: var(--panel-2);
    border: 1px solid var(--accent);
    border-radius: 10px;
    color: var(--accent);
    cursor: pointer;
  }
  .save:disabled { opacity: 0.5; cursor: default; border-color: var(--line); color: var(--muted); }
  h2 { margin: 0; font-size: 1.15rem; font-weight: 600; }
  .close {
    flex: none;
    width: 44px;
    height: 44px;
    display: grid;
    place-items: center;
    background: none;
    border: 0;
    border-radius: 10px;
    color: var(--text);
    cursor: pointer;
  }
  .close:hover { background: var(--panel-2); }
  svg { width: 22px; height: 22px; fill: none; stroke: currentColor; stroke-width: 1.8; stroke-linecap: round; stroke-linejoin: round; }
  .note, .err { flex: none; margin: 0; padding: 6px calc(16px + var(--sar)) 6px calc(16px + var(--sal)); font-size: 0.85rem; }
  .note { color: var(--muted); border-bottom: 1px solid var(--line); }
  .err { color: var(--danger); }
  .body {
    flex: 1 1 auto;
    min-height: 0;
    overflow-y: auto;
    overflow-x: hidden;
    -webkit-overflow-scrolling: touch;
    overscroll-behavior: contain;
    padding: 4px calc(16px + var(--sar)) calc(24px + var(--sab)) calc(16px + var(--sal));
  }
  section { display: grid; grid-template-columns: minmax(0, 1fr); gap: 8px; padding: 12px 0 14px; border-bottom: 1px solid var(--line); min-width: 0; }
  section:last-child { border-bottom: 0; }
  h3 { margin: 0; font-size: 0.8rem; font-weight: 600; letter-spacing: 0.06em; text-transform: uppercase; color: var(--muted); }
  /* A wide landscape phone: keep the lines short. */
  @media (min-width: 560px) { .body > section { max-width: 40rem; margin-inline: auto; } }

  /* Tablet and desktop: a drawer on the right, the video stays visible. */
  @media (min-width: 700px) and (min-height: 500px) {
    .backdrop { background: rgb(0 0 0 / 0.18); }
    .sheet {
      inset: 0 0 0 auto;
      width: min(420px, 100vw);
      border-left: 1px solid var(--line);
      box-shadow: var(--shadow);
    }
    .body > section { max-width: none; margin-inline: 0; }
  }
</style>
