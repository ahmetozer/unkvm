<!--
  SPDX-License-Identifier: GPL-3.0-only
  SPDX-FileCopyrightText: 2026 Ahmet OZER
-->
<script lang="ts">
  // Settings > Virtual media: the images in the device's image directory, the one in the USB
  // drive, insert (as a CD or a flash drive), eject, upload (resumes after a dropped connection)
  // and delete (after a confirmation). docs/virtual-media.md.
  import { onDestroy, onMount } from 'svelte';
  import HelpTip from './HelpTip.svelte';
  import {
    browserUploadDeps,
    dateText,
    deleteImage,
    fingerprintOf,
    ejectImage,
    fetchMedia,
    insertImage,
    modeText,
    sizeText,
    storedName,
    upload,
    type MediaMode,
    type MediaStatus,
    type UploadDeps,
    type UploadView,
  } from '../lib/media';
  import { request, tunnelled } from '../lib/link';

  let {
    initial = null,
    req = request,
    deps = null,
    remote = tunnelled(),
  }: {
    /** A status to start from (tests); the poll replaces it. */
    initial?: MediaStatus | null;
    req?: (input: string, init?: RequestInit) => Promise<Response>;
    deps?: UploadDeps | null;
    /** Through the remote tunnel: no upload there. */
    remote?: boolean;
  } = $props();

  // svelte-ignore state_referenced_locally
  let st = $state<MediaStatus | null>(initial);
  // svelte-ignore state_referenced_locally
  let mode = $state<MediaMode>(initial?.inserted?.mode ?? 'cd');
  let busy = $state(false);
  let error = $state('');
  let confirmDelete = $state<string | null>(null);
  let up = $state<UploadView | null>(null);
  let picker = $state<HTMLInputElement>();
  let abort: AbortController | null = null;
  /** The file being uploaded (kept while a conflict waits for an answer). */
  let pending: { file: File; name: string; fingerprint: string } | null = null;

  const inserted = $derived(st?.inserted ?? null);
  const uploading = $derived(up !== null && (up.phase === 'sending' || up.phase === 'retrying'));
  const canChange = $derived(!!st?.available && !st.read_only);
  const pct = $derived(up && up.total > 0 ? Math.min(100, Math.floor((up.sent / up.total) * 100)) : 0);

  async function refresh() {
    try {
      st = await fetchMedia(req);
    } catch {
      /* keep the last state */
    }
  }

  async function act(f: () => Promise<MediaStatus | void>) {
    busy = true;
    error = '';
    try {
      const s = await f();
      if (s) st = s;
      else await refresh();
    } catch (e) {
      error = (e as Error).message;
    }
    busy = false;
  }

  const insert = (name: string) => act(() => insertImage(req, name, mode));
  const eject = () => act(() => ejectImage(req));
  function remove(name: string) {
    confirmDelete = null;
    void act(() => deleteImage(req, name));
  }

  async function picked(e: Event) {
    const input = e.currentTarget as HTMLInputElement;
    const file = input.files?.[0];
    input.value = '';
    if (!file) return;
    error = '';
    const name = storedName(file.name);
    if (!name) {
      error = 'Only .iso and .img files can be uploaded.';
      return;
    }
    if (file.size === 0) {
      error = `${file.name} is empty.`;
      return;
    }
    if (st?.max_size && file.size > st.max_size) {
      error = `${file.name} is larger than the limit of ${sizeText(st.max_size)}.`;
      return;
    }
    pending = { file, name, fingerprint: await fingerprintOf(file) };
    await send(false);
  }

  /** Upload the picked file; `restart` starts over an unfinished upload of another file. */
  async function send(restart: boolean) {
    if (!pending) return;
    const { file, name, fingerprint } = pending;
    abort = new AbortController();
    up = { phase: 'sending', name, sent: 0, total: file.size, message: '' };
    const v = await upload(deps ?? browserUploadDeps(), file, name, fingerprint, (x) => (up = x), abort.signal, { restart });
    abort = null;
    up = v;
    if (v.phase !== 'conflict') pending = null;
    await refresh();
  }

  function dropConflict() {
    pending = null;
    up = null;
  }

  onMount(() => {
    void refresh();
    const t = setInterval(() => void refresh(), 5000);
    return () => clearInterval(t);
  });
  onDestroy(() => abort?.abort());
</script>

<div class="media" data-testid="media-section">
  {#if st && !st.available}
    <p class="off" role="status" data-testid="media-off">Not available: {st.reason ?? 'unknown reason'}</p>
  {:else if st}
    <HelpTip label="Virtual media">
      {#snippet head()}<span>In the drive</span>{/snippet}
      {#snippet value()}<b data-testid="media-inserted">{inserted ? `${inserted.name} (${modeText(inserted.mode)})` : 'empty'}</b>{/snippet}
      <p>The target sees a USB drive with the image inserted, read-only, and can boot from it.</p>
      <p>CD: a CD-ROM drive, for ISO images; Windows installers need it. Flash: a USB stick, for .img disk images and hybrid ISOs (most Linux installers); try it when a CD does not boot.</p>
      <p>Changing the mode of the inserted image ejects and inserts it again.</p>
    </HelpTip>
    <!-- One line: how the next Insert goes in, and what to do with the image that is in. -->
    <div class="insertas">
      <span id="media-as">Insert as</span>
      <span class="modes" role="radiogroup" aria-labelledby="media-as">
        {#each ['cd', 'flash'] as const as m (m)}
          <button type="button" class="chip" role="radio" aria-checked={mode === m} class:sel={mode === m} onclick={() => (mode = m)} data-testid={`media-mode-${m}`}>{modeText(m)}</button>
        {/each}
      </span>
      {#if inserted}
        <span class="actions">
          {#if !inserted.external && inserted.mode !== mode}
            <button type="button" class="text" disabled={busy} onclick={() => insert(inserted.name)} data-testid="media-switch">As {modeText(mode)}</button>
          {/if}
          <button type="button" class="text" disabled={busy} onclick={eject} data-testid="media-eject">Eject</button>
        </span>
      {/if}
    </div>

    {#if st.images.length === 0 && st.partial.length === 0}
      <p class="why">No images yet{canChange ? ': upload an .iso or .img file' : ''}.</p>
    {/if}
    <ul class="list" data-testid="media-list">
      {#each st.images as im (im.name)}
        {@const isIn = !!inserted && !inserted.external && inserted.name === im.name}
        <li class:in={isIn}>
          <div class="file">
            <span class="name">{im.name}</span>
            <small>{sizeText(im.size)} · {dateText(im.mtime)}{isIn ? ` · in the drive (${modeText(inserted!.mode)})` : ''}</small>
          </div>
          {#if confirmDelete === im.name}
            <div class="confirm">
              <span>Delete {im.name}?</span>
              <button type="button" class="text" onclick={() => (confirmDelete = null)}>Cancel</button>
              <button type="button" class="text danger" onclick={() => remove(im.name)} data-testid="media-delete-confirm">Delete</button>
            </div>
          {:else}
            <div class="row-actions">
              {#if !isIn}<button type="button" class="text" disabled={busy || st.uploading.includes(im.name)} onclick={() => insert(im.name)} data-testid="media-insert">Insert</button>{/if}
              {#if canChange && !isIn}<button type="button" class="text danger" disabled={busy} onclick={() => (confirmDelete = im.name)} data-testid="media-delete">Delete…</button>{/if}
            </div>
          {/if}
        </li>
      {/each}
      {#each st.partial as p (p.name)}
        {#if !(uploading && up?.name === p.name)}
          <li class="partial">
            <div class="file">
              <span class="name">{p.name}</span>
              <small>unfinished upload, {sizeText(p.size)}: choose the same file to continue</small>
            </div>
            {#if confirmDelete === p.name}
              <div class="confirm">
                <span>Delete the unfinished upload?</span>
                <button type="button" class="text" onclick={() => (confirmDelete = null)}>Cancel</button>
                <button type="button" class="text danger" onclick={() => remove(p.name)} data-testid="media-delete-confirm">Delete</button>
              </div>
            {:else if canChange && !st.uploading.includes(p.name)}
              <div class="row-actions"><button type="button" class="text danger" disabled={busy} onclick={() => (confirmDelete = p.name)} data-testid="media-delete">Delete…</button></div>
            {/if}
          </li>
        {/if}
      {/each}
    </ul>

    {#if up}
      <div class="upload" data-testid="media-upload">
        <div class="upline">
          <span class="name">{up.name}</span>
          <small>{sizeText(up.sent)} of {sizeText(up.total)} ({pct}%)</small>
        </div>
        {#if uploading}
          <progress max="100" value={pct} aria-label={`Uploading ${up.name}`}></progress>
        {/if}
        {#if up.message}<p class:err={up.phase === 'failed' || up.phase === 'conflict'} class:ok={up.phase === 'done'} class="why" role="status">{up.message}</p>{/if}
        {#if up.phase === 'conflict'}
          <div class="actions">
            <button type="button" class="text" onclick={dropConflict} data-testid="media-conflict-cancel">Cancel</button>
            <button type="button" class="text danger" onclick={() => void send(true)} data-testid="media-restart">Start over</button>
          </div>
        {/if}
      </div>
    {/if}

    <div class="foot">
      <small data-testid="media-free">{st.free !== null ? `${sizeText(st.free)} free` : ''}{st.free !== null && st.total ? ` of ${sizeText(st.total)}` : ''}</small>
      {#if uploading}
        <button type="button" class="text" onclick={() => abort?.abort()} data-testid="media-cancel">Cancel upload</button>
      {:else if st.read_only}
        <small class="why" data-testid="media-ro">Read-only disk: no upload or delete.</small>
      {:else if remote}
        <small class="why" data-testid="media-remote">Upload needs a direct connection (not over remote access).</small>
      {:else}
        <button type="button" class="text" onclick={() => picker?.click()} data-testid="media-upload-button">Upload…</button>
      {/if}
      <input bind:this={picker} type="file" accept=".iso,.img" hidden onchange={picked} />
    </div>
    {#if error}<p class="err" role="alert" data-testid="media-error">{error}</p>{/if}
  {/if}
</div>

<style>
  .media { display: grid; grid-template-columns: minmax(0, 1fr); gap: 10px; }
  p { margin: 0; }
  .off, .why { color: var(--muted); font-size: 0.85rem; }
  .insertas { display: flex; flex-wrap: wrap; align-items: center; gap: 6px 10px; }
  .insertas > span:first-child { color: var(--muted); }
  .insertas .actions { margin-left: auto; }
  .modes { display: inline-flex; gap: 6px; }
  .modes .chip { justify-items: center; padding: 6px 12px; font-size: 0.85rem; }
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
  .list { list-style: none; margin: 0; padding: 0; display: grid; gap: 6px; }
  /* Name and size on the left, its buttons on the right: one line per image. */
  li { display: grid; grid-template-columns: minmax(0, 1fr) auto; align-items: center; gap: 6px 8px; padding: 6px 8px; border: 1px solid var(--line); border-radius: 8px; min-width: 0; }
  li > .confirm { grid-column: 1 / -1; }
  li.in { border-color: var(--accent); }
  li.partial { border-style: dashed; }
  .file { display: grid; min-width: 0; }
  .name { overflow-wrap: anywhere; font-weight: 600; }
  small { color: var(--muted); font-size: 0.75rem; }
  .row-actions, .actions { display: flex; gap: 8px; flex-wrap: wrap; }
  .confirm { display: flex; gap: 8px; align-items: center; flex-wrap: wrap; }
  .confirm span { flex: 1 1 100%; font-size: 0.85rem; }
  .upload { display: grid; gap: 4px; }
  .upline { display: flex; justify-content: space-between; gap: 8px; min-width: 0; }
  progress { width: 100%; height: 10px; accent-color: var(--accent); }
  .foot { display: flex; align-items: center; justify-content: space-between; gap: 8px; flex-wrap: wrap; }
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
  .err { color: var(--danger); }
  .ok { color: var(--ok); }
</style>
