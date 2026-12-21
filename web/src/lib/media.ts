// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Ahmet OZER

// Virtual media (docs/virtual-media.md): the images in the device's `[media] isodir`, the one in
// the USB drive, and a resumable upload. The DOM part is views/MediaSection.svelte.

export type MediaMode = 'cd' | 'flash';

export interface MediaImage {
  name: string;
  size: number;
  /** Unix seconds. */
  mtime: number;
}

export interface MediaStatus {
  available: boolean;
  code: string | null;
  reason: string | null;
  read_only: boolean;
  max_size: number | null;
  free: number | null;
  total: number | null;
  images: MediaImage[];
  /** Uploads not finished, by image name. */
  partial: MediaImage[];
  inserted: { name: string; mode: MediaMode; external: boolean } | null;
  uploading: string[];
}

type Req = (input: string, init?: RequestInit) => Promise<Response>;

export const MAX_NAME = 249;
const EXT = /\.(iso|img)$/i;

/** Why `name` cannot be an image's name, or null (the device checks the same). */
export function nameProblem(name: string): string | null {
  if (!name || name.length > MAX_NAME) return `The name must be 1 to ${MAX_NAME} characters.`;
  if (name.startsWith('.')) return 'The name must not start with a dot.';
  if (!/^[A-Za-z0-9._-]+$/.test(name)) return "The name may only hold letters, digits, '.', '_' and '-'.";
  if (!EXT.test(name)) return 'Only .iso and .img files.';
  return null;
}

/** The name a picked file is stored under: other characters become '_', no leading dot. Null when it is not an .iso or .img. */
export function storedName(fileName: string): string | null {
  if (!EXT.test(fileName)) return null;
  let n = fileName.replace(/[^A-Za-z0-9._-]/g, '_').replace(/^\.+/, '');
  if (n.length > MAX_NAME) {
    const ext = n.slice(-4);
    n = n.slice(0, MAX_NAME - 4) + ext;
  }
  return nameProblem(n) ? null : n;
}

/** Bytes in words: "700 MB", "4.7 GB". Decimal units, as disks are sold. */
export function sizeText(n: number | null | undefined): string {
  if (n === null || n === undefined) return '-';
  if (n < 1000) return `${n} B`;
  const units = ['kB', 'MB', 'GB', 'TB'];
  let v = n;
  let u = -1;
  while (v >= 1000 && u < units.length - 1) {
    v /= 1000;
    u++;
  }
  return `${v >= 100 ? v.toFixed(0) : v >= 10 ? v.toFixed(1) : v.toFixed(2)} ${units[u]}`;
}

/** Unix seconds as a short local date and time: "2026-12-21 14:05". */
export function dateText(mtime: number): string {
  const d = new Date(mtime * 1000);
  const p = (x: number) => String(x).padStart(2, '0');
  return `${d.getFullYear()}-${p(d.getMonth() + 1)}-${p(d.getDate())} ${p(d.getHours())}:${p(d.getMinutes())}`;
}

export function modeText(m: MediaMode): string {
  return m === 'cd' ? 'CD' : 'Flash';
}

async function errorOf(r: Response): Promise<string> {
  try {
    const j = await r.json();
    if (j && typeof j.error === 'string') return j.error;
  } catch {
    /* not JSON */
  }
  return `HTTP ${r.status}`;
}

const json = { 'Content-Type': 'application/json' };

export async function fetchMedia(req: Req): Promise<MediaStatus> {
  const r = await req('/api/media', { credentials: 'same-origin', cache: 'no-store' });
  if (!r.ok) throw new Error(await errorOf(r));
  return (await r.json()) as MediaStatus;
}

/** What the Settings panel shows when the device did not answer the status (an error, a lost connection): unavailable, with why. */
export function unreachableStatus(message: string): MediaStatus {
  return {
    available: false,
    code: 'unreachable',
    reason: `the device did not say (${message}); trying again`,
    read_only: false,
    max_size: null,
    free: null,
    total: null,
    images: [],
    partial: [],
    inserted: null,
    uploading: [],
  };
}

/** The status for the Settings panel; never throws: a failure becomes {@link unreachableStatus}, so the section says why instead of staying away. */
export async function loadMedia(req: Req, timeoutMs = 15000): Promise<MediaStatus> {
  const stop = new AbortController();
  const t = setTimeout(() => stop.abort(new Error(`no answer within ${timeoutMs / 1000} s`)), timeoutMs);
  try {
    return await fetchMedia((input, init) => req(input, { ...init, signal: stop.signal }));
  } catch (e) {
    const why = stop.signal.aborted ? `no answer within ${timeoutMs / 1000} s` : e instanceof Error ? e.message : String(e);
    return unreachableStatus(why);
  } finally {
    clearTimeout(t);
  }
}

/** Whether the Settings panel has a Virtual media section: whenever the status says anything but "configured nowhere" (here or on the USB helper). */
export function mediaSectionShown(st: MediaStatus | null): boolean {
  return !!st && st.code !== 'not_configured';
}

export async function insertImage(req: Req, name: string, mode: MediaMode): Promise<MediaStatus> {
  const r = await req('/api/media/insert', { method: 'POST', credentials: 'same-origin', headers: json, body: JSON.stringify({ name, mode }) });
  if (!r.ok) throw new Error(await errorOf(r));
  return (await r.json()) as MediaStatus;
}

export async function ejectImage(req: Req): Promise<MediaStatus> {
  const r = await req('/api/media/eject', { method: 'POST', credentials: 'same-origin', headers: json, body: '{}' });
  if (!r.ok) throw new Error(await errorOf(r));
  return (await r.json()) as MediaStatus;
}

export async function deleteImage(req: Req, name: string): Promise<void> {
  const r = await req(`/api/media/images/${encodeURIComponent(name)}`, { method: 'DELETE', credentials: 'same-origin' });
  if (!r.ok) throw new Error(await errorOf(r));
}

// ---- upload -----------------------------------------------------------------------------------

/** What the device has of an upload: from `HEAD /api/media/images/{name}`. */
export interface Remote {
  /** Bytes of the `.part`, or of the finished image when `complete`. */
  offset: number;
  complete: boolean;
  /** What the upload declared when it began, when the device has a record. */
  total: number | null;
  fingerprint: string | null;
}

/** An HTTP refusal of the HEAD. */
export class HttpError extends Error {
  constructor(readonly status: number) {
    super(`HTTP ${status}`);
  }
}

/** What one PUT ended with. */
export type PutResult =
  | { kind: 'done' }
  | { kind: 'partial'; offset: number }
  /** The connection dropped (or timed out): try again from the device's offset. */
  | { kind: 'network' }
  /** The device refused; `code` and `offset` when it says (409: exists, mismatch, no_upload, offset). */
  | { kind: 'refused'; status: number; error: string; code?: string; offset?: number };

export interface UploadDeps {
  /** What the device has of `name`. Throws {@link HttpError} on a refusal, anything else when it cannot be reached. */
  offset(name: string): Promise<Remote>;
  /** Send `blob` (the file from `offset` on) as `bytes offset-(total-1)/total` with the file's fingerprint. `progress` gets the bytes of this request sent. */
  put(name: string, blob: Blob, offset: number, total: number, fingerprint: string, progress: (sent: number) => void, signal: AbortSignal): Promise<PutResult>;
  sleep(ms: number, signal: AbortSignal): Promise<void>;
}

export interface UploadView {
  /** `conflict`: the device holds an unfinished upload of another file under this name; start over or cancel. */
  phase: 'idle' | 'sending' | 'retrying' | 'done' | 'failed' | 'cancelled' | 'conflict';
  name: string;
  sent: number;
  total: number;
  message: string;
}

/** Waits between tries after a dropped connection (the last one repeats). */
export const RETRY_MS = [1000, 2000, 5000, 10_000, 30_000];
/** Tries after a dropped connection before giving up. */
export const MAX_RETRIES = 30;
/** Bytes of the file's start that go into its fingerprint. */
export const FINGERPRINT_BYTES = 1024 * 1024;

const LOGGED_OUT = 'Not logged in any more: log in again, then choose the same file to continue.';

/**
 * The file's fingerprint, so a resume continues only the same file: size, last change and the
 * SHA-256 of its first MiB (without WebCrypto, size and last change only).
 */
export async function fingerprintOf(file: Blob & { lastModified?: number }, subtle: SubtleCrypto | null = globalThis.crypto?.subtle ?? null): Promise<string> {
  const base = `${file.size}-${file.lastModified ?? 0}`;
  if (!subtle) return base;
  try {
    const head = await file.slice(0, FINGERPRINT_BYTES).arrayBuffer();
    const d = new Uint8Array(await subtle.digest('SHA-256', head));
    return `${base}-${Array.from(d, (b) => b.toString(16).padStart(2, '0')).join('')}`;
  } catch {
    return base;
  }
}

/**
 * Upload `file` as `name`, continuing what the device already has of the same file (same size
 * and fingerprint; a `.part` from an earlier try or another page) and again after every dropped
 * connection, until done, refused, cancelled or {@link MAX_RETRIES} drops in a row without
 * progress. An unfinished upload of another file ends in `conflict`; `restart` starts over.
 */
export async function upload(
  deps: UploadDeps,
  file: Blob,
  name: string,
  fingerprint: string,
  onView: (v: UploadView) => void,
  signal: AbortSignal,
  opts: { restart?: boolean } = {},
): Promise<UploadView> {
  const total = file.size;
  let view: UploadView = { phase: 'sending', name, sent: 0, total, message: '' };
  const show = (p: Partial<UploadView>) => {
    view = { ...view, ...p };
    onView(view);
    return view;
  };
  const wait = (n: number) => deps.sleep(RETRY_MS[Math.min(n - 1, RETRY_MS.length - 1)], signal).catch(() => {});
  const mismatch = `The device holds an unfinished upload of another file named ${name}: start it over, or cancel.`;
  const exists = `${name} exists on the device: delete it first.`;
  let restart = !!opts.restart;
  let drops = 0;
  let partials = 0;
  for (;;) {
    if (signal.aborted) return show({ phase: 'cancelled', message: 'Upload cancelled; choose the same file again to continue it.' });
    let at: Remote | null = null;
    try {
      at = await deps.offset(name);
    } catch (e) {
      if (e instanceof HttpError && (e.status === 401 || e.status === 403)) return show({ phase: 'failed', message: LOGGED_OUT });
      if (e instanceof HttpError && e.status < 500) return show({ phase: 'failed', message: `The device refused: ${e.message}.` });
    }
    if (!at) {
      // The device did not answer: a dropped network, the same as a dropped PUT.
      if (++drops > MAX_RETRIES) return show({ phase: 'failed', message: 'The device stopped answering; choose the same file again to continue.' });
      show({ phase: 'retrying', message: 'Connection lost, trying again…' });
      await wait(drops);
      continue;
    }
    if (at.complete) {
      // Only this very file counts as uploaded; anything else of that name is in the way.
      if (at.offset === total && at.total === total && at.fingerprint === fingerprint) return show({ phase: 'done', sent: total, message: `${name} is uploaded.` });
      return show({ phase: 'failed', message: exists });
    }
    let from = at.offset;
    if (restart) from = 0;
    else if (from > 0 && (at.total !== total || at.fingerprint !== fingerprint)) return show({ phase: 'conflict', message: mismatch });
    show({ phase: 'sending', sent: from, message: from > 0 ? `Continuing at ${sizeText(from)}` : '' });
    const r = await deps.put(name, file.slice(from), from, total, fingerprint, (n) => show({ sent: from + n }), signal);
    if (r.kind === 'done') return show({ phase: 'done', sent: total, message: `${name} is uploaded.` });
    restart = false;
    if (r.kind === 'partial') {
      // The body ended early without an error: go on, but not in a tight loop.
      drops = 0;
      if (++partials > MAX_RETRIES) return show({ phase: 'failed', message: 'The device keeps taking only part of the file; choose it again to continue.' });
      await wait(partials);
      continue;
    }
    if (r.kind === 'refused') {
      if (r.status === 401 || r.status === 403) return show({ phase: 'failed', message: LOGGED_OUT });
      if (r.status === 409 && r.code === 'mismatch') return show({ phase: 'conflict', message: mismatch });
      if (r.status === 409 && r.code === 'exists') return show({ phase: 'failed', message: exists });
      if (r.status === 409 && r.code === 'no_upload') {
        restart = true;
        continue;
      }
      // Somebody else moved the upload on, or the device still closes the one that broke off
      // (a dropped connection or USB helper link): continue from where it is.
      if (r.status === 409 && (r.code === 'offset' || r.code === 'busy')) {
        if (++drops > MAX_RETRIES) return show({ phase: 'failed', message: r.error });
        await wait(drops);
        continue;
      }
      return show({ phase: 'failed', message: r.error });
    }
    if (signal.aborted) continue;
    if (view.sent > from) drops = 0;
    if (++drops > MAX_RETRIES) return show({ phase: 'failed', message: 'The connection keeps dropping; choose the same file again to continue.' });
    show({ phase: 'retrying', message: 'Connection lost, continuing…' });
    await wait(drops);
  }
}

/** The real transport: HEAD for the offset, XMLHttpRequest for the PUT (fetch has no upload progress). Direct connections only. */
export function browserUploadDeps(): UploadDeps {
  const url = (name: string) => `/api/media/images/${encodeURIComponent(name)}`;
  return {
    async offset(name) {
      const r = await fetch(url(name), { method: 'HEAD', credentials: 'same-origin', cache: 'no-store' });
      if (r.status === 404) return { offset: 0, complete: false, total: null, fingerprint: null };
      if (!r.ok) throw new HttpError(r.status);
      const t = r.headers.get('upload-total');
      return {
        offset: Number(r.headers.get('upload-offset') ?? 0),
        complete: r.headers.get('upload-complete') === '1',
        total: t === null ? null : Number(t),
        fingerprint: r.headers.get('upload-fingerprint'),
      };
    },
    put(name, blob, offset, total, fingerprint, progress, signal) {
      return new Promise<PutResult>((resolve) => {
        const x = new XMLHttpRequest();
        x.open('PUT', url(name));
        x.withCredentials = true;
        x.setRequestHeader('Content-Type', 'application/octet-stream');
        x.setRequestHeader('Upload-Fingerprint', fingerprint);
        if (total > 0) x.setRequestHeader('Content-Range', `bytes ${offset}-${total - 1}/${total}`);
        x.upload.onprogress = (e) => progress(e.loaded);
        const done = () => signal.removeEventListener('abort', abort);
        const abort = () => x.abort();
        signal.addEventListener('abort', abort);
        x.onerror = x.ontimeout = x.onabort = () => {
          done();
          resolve({ kind: 'network' });
        };
        x.onload = () => {
          done();
          let j: { error?: string; code?: string; offset?: number | null; complete?: boolean } = {};
          try {
            j = JSON.parse(x.responseText || '{}');
          } catch {
            /* not JSON */
          }
          if (x.status === 201 || (x.status === 200 && j.complete)) resolve({ kind: 'done' });
          else if (x.status === 200) resolve({ kind: 'partial', offset: j.offset ?? 0 });
          // The body broke on the device's side: what arrived is kept, try again.
          else if (x.status === 400 && /interrupted/.test(j.error ?? '')) resolve({ kind: 'network' });
          else if (x.status >= 500 && x.status !== 507) resolve({ kind: 'network' });
          else resolve({ kind: 'refused', status: x.status, error: j.error ?? `HTTP ${x.status}`, code: j.code, offset: j.offset ?? undefined });
        };
        x.send(blob);
      });
    },
    sleep(ms, signal) {
      return new Promise((resolve, reject) => {
        const onAbort = () => {
          clearTimeout(t);
          reject(new Error('aborted'));
        };
        const t = setTimeout(() => {
          signal.removeEventListener('abort', onAbort);
          resolve();
        }, ms);
        signal.addEventListener('abort', onAbort, { once: true });
      });
    },
  };
}
