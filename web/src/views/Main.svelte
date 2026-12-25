<!--
  SPDX-License-Identifier: GPL-3.0-only
  SPDX-FileCopyrightText: 2026 Ahmet OZER
-->
<script lang="ts">
  import { onMount } from 'svelte';
  import { createVideoSession, stillHint, type VideoSession } from '../lib/session';
  import type { InputController } from '../lib/input';
  import { safeAttachInput } from '../lib/input/safe';
  import { errorText, serverReporter } from '../lib/report';
  import Screen from './Screen.svelte';
  import Toolbar from './Toolbar.svelte';
  import KeyBar from './KeyBar.svelte';
  import InputButtons from './InputButtons.svelte';
  import PasteDialog from './PasteDialog.svelte';
  import SettingsPanel from './SettingsPanel.svelte';
  import HidLights from './HidLights.svelte';
  import KeepAwakeButton from './KeepAwakeButton.svelte';
  import SoundButton from './SoundButton.svelte';
  import MicButton from './MicButton.svelte';
  import type { MicState, MicView } from '../lib/mic';
  import CameraButton from './CameraButton.svelte';
  import { emptyCameraStats, type CameraState, type CameraStats, type CameraView } from '../lib/camera';
  import type { SoundState, SoundView } from '../lib/sound';
  import type { SectionId } from '../lib/settingspanel';
  import { hidIndicators } from '../lib/hidstatus';
  import StatsOverlay from './StatsOverlay.svelte';
  import type { ControlState } from '../lib/control';
  import type { VideoStats } from '../lib/stats';
  import { emptyStats } from '../lib/stats';
  import type { Screen as ScreenState } from '../lib/session';
  import { stageBox, type VisualViewportLike } from '../lib/stagebox';
  import type { ModeState } from '../lib/videomode';
  import { emptyMjpegStats, type MjpegStats } from '../lib/mjpeg';
  import { noLimits, type MjpegLimits } from '../lib/mjpegcap';
  import { loadMeasured, loadShape, resolveShape, saveMeasured, saveShape, shapedSize, shapeStatus, type ShapePref } from '../lib/shape';
  import { barsOn, contentAspect } from '../lib/bars';
  import { parseCapture, type CaptureInfo } from '../lib/capturemode';
  import { getSettings } from '../lib/bandwidth';
  import { request, type LinkKind } from '../lib/link';
  import McpNotice from './McpNotice.svelte';
  import { aiIndicator, fetchMcp, type McpState } from '../lib/mcp';
  import { clearance, DEFAULT_TOOLBAR, loadToolbar, saveToolbar, type ToolbarPrefs } from '../lib/toolbardock';

  let {
    signOut,
    sessionLost,
    linkKind = 'direct',
  }: { signOut: () => void; sessionLost: () => void; linkKind?: LinkKind } = $props();

  let surface = $state<HTMLElement>();
  let picture = $state<HTMLElement>();
  let video = $state<HTMLVideoElement>();
  let canvas = $state<HTMLCanvasElement>();
  let mode = $state<ModeState>({ pref: 'h264', active: 'h264', available: null, notice: null });
  let mjpegStats = $state<MjpegStats>({ ...emptyMjpegStats });
  let mjpegLimits = $state<MjpegLimits>({ ...noLimits });
  let session = $state<VideoSession>();
  let sound = $state<(SoundState & { view: SoundView }) | null>(null);
  let mic = $state<(MicState & { view: MicView; echoHint: boolean }) | null>(null);
  let camera = $state<(CameraState & { view: CameraView }) | null>(null);
  let cameraStats = $state<CameraStats>({ ...emptyCameraStats });
  let statsOn = $state(false);
  let screen = $state<ScreenState>({ kind: 'message', title: 'Connecting', detail: '', busy: true });
  let stats = $state<VideoStats>({ ...emptyStats });
  let control = $state<ControlState>({ open: false, rttMs: null, video: null, hid: null, hidStats: null, clients: null });
  // Picture shape: per browser; the capture modes (for the assumption of Auto) come from the settings,
  // the measured source shape from the black bars the device finds around the picture (`pointer.content`).
  const store = typeof localStorage === 'undefined' ? null : localStorage;
  let shape = $state<ShapePref>(loadShape(store));
  let measured = $state<number | null>(loadMeasured(store));
  let captureInfo = $state<CaptureInfo | null>(null);
  const frameNow = $derived(control.video && control.video.width > 0 ? { width: control.video.width, height: control.video.height } : null);
  const barsNow = $derived(barsOn(control.pointer?.content, frameNow));
  const resolved = $derived(
    resolveShape(shape, {
      modes: captureInfo?.modes ?? [],
      current: frameNow,
      measured,
      bars: shape.mode === 'auto' && barsNow !== null,
    }),
  );
  const aspect = $derived(resolved.aspect);
  const shapeText = $derived(shapeStatus(resolved));
  let aspectNow: number | null = null;
  $effect(() => {
    aspectNow = aspect;
  });
  function setShape(v: ShapePref) {
    shape = v;
    saveShape(store, v);
  }
  // Remember the source's shape whenever the device finds bars (Auto uses it in other capture modes).
  $effect(() => {
    if (shape.mode !== 'auto' || !barsNow) return;
    const a = contentAspect(barsNow);
    if (a !== measured) {
      measured = a;
      saveMeasured(store, a);
    }
  });
  // The modes are listed once the page is up and again when the capture size changes (the panel can change it).
  $effect(() => {
    void control.video?.width;
    void control.video?.height;
    getSettings()
      .then((j) => (captureInfo = parseCapture(j)))
      .catch(() => {});
  });

  let input = $state<InputController>();
  let inputError = $state('');
  let keysOpen = $state(false);
  let barH = $state(0);
  let kbInset = $state(0);
  const safeTop = (() => {
    const p = document.createElement('div');
    p.style.cssText = 'position:fixed;visibility:hidden;padding-top:env(safe-area-inset-top, 0px)';
    document.body.appendChild(p);
    const v = parseFloat(getComputedStyle(p).paddingTop) || 0;
    p.remove();
    return v;
  })();
  let vp = $state<VisualViewportLike>({ width: window.innerWidth, height: window.innerHeight, offsetLeft: 0, offsetTop: 0 });
  // Toolbar (8 + 44 + 8) and the top safe area, kept clear while the system keyboard leaves little room.
  const TOOLBAR_RESERVE = 60;
  let settingsOpen = $state(false);
  let settingsSection = $state<SectionId | null>(null);
  function openSettings(section: SectionId | null = null) {
    settingsSection = section;
    settingsOpen = true;
  }
  // Where the toolbar is (a dock or a free place) and whether it is collapsed (per browser).
  let toolbar = $state<ToolbarPrefs>(loadToolbar(store));
  function setToolbar(p: ToolbarPrefs) {
    toolbar = p;
    saveToolbar(store, p);
  }
  let toolbarDragging = $state(false);
  const docked = $derived(toolbar.mode === 'dock' ? (toolbar.dock[0] === 't' ? 'top' : 'bottom') : null);
  let toolbarBox = $state<{ top: number; bottom: number } | null>(null);
  // While the panel is open or the toolbar is dragged nothing typed, clicked or touched goes to the remote machine.
  $effect(() => input?.setPaused(settingsOpen || toolbarDragging));
  // AI access (MCP): asked every 3 s while it is on, so a pairing request shows at once.
  let mcp = $state<McpState | null>(null);
  async function refreshMcp() {
    try {
      mcp = await fetchMcp(request);
    } catch {
      /* keep the last state */
    }
  }
  onMount(() => {
    void refreshMcp();
    const t = setInterval(() => {
      if (mcp?.enabled !== false && !document.hidden) void refreshMcp();
    }, 3000);
    return () => clearInterval(t);
  });
  let pasteText = $state<string | null>(null);
  let pasteNote = $state('');

  async function startPaste() {
    pasteText = (await input?.readClipboard()) ?? '';
  }
  async function sendPaste(text: string) {
    pasteText = null;
    const r = await input?.pasteText(text);
    pasteNote = !r ? 'Paste failed' : r.skipped ? `Typed ${r.typed}, skipped ${r.skipped} not on a US keyboard` : r.aborted ? 'Paste aborted' : '';
    if (pasteNote) setTimeout(() => (pasteNote = ''), 4000);
  }

  onMount(() => {
    const s: VideoSession = createVideoSession(video!, canvas!, sessionLost);
    session = s;
    const off = [
      s.screen.subscribe((v) => (screen = v)),
      s.stats.subscribe((v) => (stats = v)),
      s.mjpegStats.subscribe((v) => (mjpegStats = v)),
      s.mode.subscribe((v) => (mode = v)),
      s.mjpegLimits.subscribe((v) => (mjpegLimits = v)),
      s.control.state.subscribe((v) => (control = v)),
      s.sound.subscribe((v) => (sound = v)),
      s.mic.subscribe((v) => (mic = v)),
      s.camera.subscribe((v) => (camera = v)),
      s.cameraStats.subscribe((v) => (cameraStats = v)),
    ];
    const report = serverReporter();
    // Uncaught page errors would otherwise only reach a console nobody sees on a tablet.
    const onError = (e: ErrorEvent) => report('window-error', `${errorText(e.error ?? e.message)} at ${e.filename}:${e.lineno}:${e.colno}`);
    const onRejection = (e: PromiseRejectionEvent) => report('window-error', `unhandled rejection: ${errorText(e.reason)}`);
    window.addEventListener('error', onError);
    window.addEventListener('unhandledrejection', onRejection);
    off.push(() => window.removeEventListener('error', onError));
    off.push(() => window.removeEventListener('unhandledrejection', onRejection));
    // The input layer reads the remote size from whichever element shows the picture, and zooms
    // the wrapper that holds both.
    const v = video!;
    const c = canvas!;
    const frame = () => (mode.active === 'mjpeg' ? { width: c.width, height: c.height } : { width: v.videoWidth, height: v.videoHeight });
    const pic = {
      // The size the picture is displayed with: the frame's height at the chosen shape.
      get videoWidth() {
        return shapedSize(frame(), aspectNow).width;
      },
      get videoHeight() {
        return shapedSize(frame(), aspectNow).height;
      },
      style: picture!.style,
    };
    const attached = safeAttachInput({ surface: surface!, video: pic, control: s.control }, report);
    const ctl = attached.input;
    if (ctl) {
      input = ctl;
      off.push(ctl.keyboardInset.subscribe((v) => (kbInset = v)));
    } else {
      inputError = attached.error ?? 'unknown error';
    }
    // The stage follows the visual viewport: iOS shrinks only that when the keyboard opens.
    const vv = window.visualViewport;
    const readVp = () => {
      vp = vv
        ? { width: vv.width, height: vv.height, offsetLeft: vv.offsetLeft, offsetTop: vv.offsetTop }
        : { width: window.innerWidth, height: window.innerHeight, offsetLeft: 0, offsetTop: 0 };
    };
    readVp();
    vv?.addEventListener('resize', readVp);
    vv?.addEventListener('scroll', readVp);
    window.addEventListener('resize', readVp);
    off.push(() => {
      vv?.removeEventListener('resize', readVp);
      vv?.removeEventListener('scroll', readVp);
      window.removeEventListener('resize', readVp);
    });
    return () => {
      ctl?.destroy();
      off.forEach((f) => f());
      s.destroy();
    };
  });

  const box = $derived(
    stageBox({
      viewport: vp,
      // A toolbar at the bottom sits above the key bar: keep the picture above it while the keyboard leaves little room.
      barHeight: keysOpen ? barH + (kbInset > 0 && docked === 'bottom' && !toolbar.collapsed ? TOOLBAR_RESERVE : 0) : 0,
      keyboardOpen: keysOpen && kbInset > 0,
      topReserve: docked === 'top' ? TOOLBAR_RESERVE + safeTop : safeTop,
    }),
  );
  // A bottom toolbar: above the on-screen keys, and the bottom notes above the toolbar.
  const lift = $derived(keysOpen ? kbInset + barH + 8 : null);
  // The notices keep clear of the toolbar, wherever it is.
  const notes = $derived.by(() => {
    void vp.height; // the window was resized
    const floor = window.innerHeight - (keysOpen ? kbInset + barH : 0);
    // Until the toolbar is measured: its place at the top.
    return clearance(toolbarBox ?? { top: safeTop + 8, bottom: safeTop + 58 }, safeTop, floor);
  });
  const chipLift = $derived(notes.above > 0 ? notes.above + (keysOpen ? kbInset + barH : 0) : 0);
  const status = $derived(
    screen.kind === 'playing'
      ? control.video && control.video.width
        ? `${control.video.width}x${control.video.height}`
        : 'Live'
      : screen.title,
  );
  const hidInd = $derived(hidIndicators(control.open, control.hid, control.helper ?? null));
  // Yellow lights, said in words where they stay visible while the toolbar is hidden.
  const hidWarn = $derived(
    control.open && control.hid?.online
      ? control.hid.busy
        ? 'Keyboard and mouse: HID busy'
        : [hidInd.keyboard, hidInd.mouse].filter((i) => i.led === 'yellow').map((i) => i.detail.split(':')[0]).join(' and ')
      : '',
  );
  const tone = $derived<'ok' | 'warn' | 'bad'>(
    screen.kind === 'playing' ? 'ok' : screen.busy ? 'warn' : 'bad',
  );
</script>

<div class="root" style:--dock-clear="{notes.above}px" style:--chip-lift="{chipLift}px" style:--notice-top={notes.below === null ? null : `${notes.below}px`}>
  <!-- With the key bar open the picture shrinks to the space above it (and above the system keyboard),
       so nothing of the remote screen is hidden behind them. -->
  <div class="stage" style:left="{box.left}px" style:top="{box.top}px" style:width="{box.width}px" style:height="{box.height}px">
    <Screen {screen} hint={stillHint(control.video?.still_s, screen.kind === 'playing')} wake={stillHint(control.video?.still_s, screen.kind === 'playing') !== null} onAction={(a) => session?.act(a)} mjpeg={mode.active === 'mjpeg'} {aspect} bind:surface bind:picture bind:video bind:canvas />
    {#if statsOn}<StatsOverlay {stats} {mjpegStats} mjpeg={mode.active === 'mjpeg'} {control} />{/if}
  </div>
  {#if control.open && control.hid && !control.hid.online}
    <div class="offline" role="alert">Target input offline (HID does not answer)</div>
  {:else if hidWarn}
    <div class="offline warn" role="status">{hidWarn.startsWith('Keyboard and mouse:') ? hidWarn : `${hidWarn}: not seen by the target`}</div>
  {/if}
  {#if inputError}
    <div class="offline input-error" role="alert">Input is not available: {inputError}</div>
  {/if}
  {#if pasteNote}<div class="offline note" role="status">{pasteNote}</div>{/if}
  {#if mode.notice}
    <button class="offline note notice" onclick={() => session?.dismissNotice()}>{mode.notice} <span aria-hidden="true">✕</span></button>
  {/if}
  <McpNotice st={mcp} onChange={() => void refreshMcp()} />
  <Toolbar
    {status}
    {tone}
    {linkKind}
    prefs={toolbar}
    onPrefs={setToolbar}
    onDragging={(d) => (toolbarDragging = d)}
    onBox={(b) => (toolbarBox = b)}
    {lift}
    ai={aiIndicator(mcp)}
    onAi={() => openSettings('ai')}
    onSettings={() => openSettings()}
  >
    {#snippet extra()}
      {#if sound}<SoundButton view={sound.view} onToggle={() => session?.toggleSound()} onExplain={() => openSettings('sound')} />{/if}
      {#if mic && mic.status && mic.status.source !== 'off'}<MicButton view={mic.view} onToggle={() => session?.toggleMic()} onExplain={() => openSettings('sound')} />{/if}
      {#if camera && camera.status && camera.status.source !== 'off'}<CameraButton view={camera.view} onToggle={() => session?.toggleCamera()} onExplain={() => openSettings('camera')} />{/if}
      <KeepAwakeButton {control} />
      <HidLights {control} onOpen={() => openSettings('input')} />
      {#if input}<InputButtons {input} bind:keysOpen />{/if}
    {/snippet}
  </Toolbar>
  {#if keysOpen && input}<KeyBar {input} bind:height={barH} onPaste={startPaste} />{/if}
  {#if settingsOpen}
    <SettingsPanel
      onClose={() => (settingsOpen = false)}
      section={settingsSection}
      {mode}
      setMode={(m) => session?.setMode(m)}
      {mjpegStats}
      limits={mjpegLimits}
      setLimits={(l) => session?.setMjpegLimits(l)}
      {shape}
      {setShape}
      shapeText={shapeText}
      {control}
      {stats}
      {input}
      bind:statsOn
      {signOut}
      {linkKind}
      remote={session?.remote ?? false}
      {sound}
      toggleSound={() => session?.toggleSound()}
      {mic}
      toggleMic={() => session?.toggleMic()}
      setMicDsp={(k, v) => session?.setMicDsp(k, v)}
      {camera}
      {cameraStats}
      toggleCamera={() => session?.toggleCamera()}
      setCameraPrefs={(p) => session?.setCameraPrefs(p)}
      refreshCamera={() => session?.refreshCamera()}
      setVolume={(v) => session?.setVolume(v)}
      {mcp}
      refreshMcp={() => void refreshMcp()}
      resetToolbar={() => setToolbar({ ...DEFAULT_TOOLBAR })}
    />
  {/if}
  {#if pasteText !== null}<PasteDialog initial={pasteText} onSend={sendPaste} onClose={() => (pasteText = null)} />{/if}
</div>

<style>
  .root { position: fixed; inset: 0; background: #000; }
  .stage { position: absolute; }
  .offline {
    position: absolute;
    left: 50%;
    bottom: calc(12px + var(--sab) + var(--chip-lift, 0px));
    translate: -50% 0;
    padding: 6px 12px;
    border-radius: 999px;
    background: var(--danger);
    color: #fff;
    font-size: 0.85rem;
    z-index: 4;
    pointer-events: none;
  }
  .offline.input-error { top: var(--notice-top, calc(8px + var(--sat))); bottom: auto; max-width: min(90vw, 40rem); border-radius: 12px; text-align: center; }
  .offline.warn { background: var(--panel); color: var(--text); border: 1px solid var(--warn); }
  .offline.note { background: var(--panel); color: var(--text); border: 1px solid var(--line); }
  .offline.notice { bottom: calc(52px + var(--sab) + var(--chip-lift, 0px)); pointer-events: auto; cursor: pointer; font: inherit; font-size: 0.85rem; max-width: min(90vw, 36rem); }
</style>
