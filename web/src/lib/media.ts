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

export const MAX_NAME = 250;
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

/** What one PUT ended with. */
export type PutResult =
  | { kind: 'done' }
  | { kind: 'partial'; offset: number }
  /** The connection dropped (or timed out): try again from the device's offset. */
  | { kind: 'network' }
  /** The device refused; `offset` when it says where the upload is. */
  | { kind: 'refused'; status: number; error: string; offset?: number };

export interface UploadDeps {
  /** The bytes the device has of `name` (its `.part`), and whether the image is finished. */
  offset(name: string): Promise<{ offset: number; complete: boolean }>;
  /** Send `blob` (the file from `offset` on) as `bytes offset-(total-1)/total`. `progress` gets the bytes of this request sent. */
  put(name: string, blob: Blob, offset: number, total: number, progress: (sent: number) => void, signal: AbortSignal): Promise<PutResult>;
  sleep(ms: number, signal: AbortSignal): Promise<void>;
}

export interface UploadView {
  phase: 'idle' | 'sending' | 'retrying' | 'done' | 'failed' | 'cancelled';
  name: string;
  sent: number;
  total: number;
  message: string;
}

/** Waits between tries after a dropped connection (the last one repeats). */
export const RETRY_MS = [1000, 2000, 5000, 10_000, 30_000];
/** Tries after a dropped connection before giving up. */
export const MAX_RETRIES = 30;

/**
 * Upload `file` as `name`, continuing what the device already has (a `.part` from an earlier try
 * or another page) and again after every dropped connection, until done, refused, cancelled or
 * {@link MAX_RETRIES} drops in a row without progress.
 */
export async function upload(
  deps: UploadDeps,
  file: Blob,
  name: string,
  onView: (v: UploadView) => void,
  signal: AbortSignal,
): Promise<UploadView> {
  const total = file.size;
  let view: UploadView = { phase: 'sending', name, sent: 0, total, message: '' };
  const show = (p: Partial<UploadView>) => {
    view = { ...view, ...p };
    onView(view);
    return view;
  };
  let drops = 0;
  for (;;) {
    if (signal.aborted) return show({ phase: 'cancelled', message: 'Upload cancelled; choose the same file again to continue it.' });
    let at: { offset: number; complete: boolean };
    try {
      at = await deps.offset(name);
    } catch {
      at = { offset: -1, complete: false };
    }
    if (at.offset < 0) {
      // The device did not answer: a dropped network, the same as a dropped PUT.
      if (++drops > MAX_RETRIES) return show({ phase: 'failed', message: 'The device stopped answering; choose the same file again to continue.' });
      show({ phase: 'retrying', message: 'Connection lost, trying again…' });
      await deps.sleep(RETRY_MS[Math.min(drops - 1, RETRY_MS.length - 1)], signal).catch(() => {});
      continue;
    }
    if (at.complete) {
      if (at.offset === total) return show({ phase: 'done', sent: total, message: `${name} is uploaded.` });
      return show({ phase: 'failed', message: `${name} exists on the device: delete it first.` });
    }
    if (at.offset > total) return show({ phase: 'failed', message: `The device has more of ${name} than this file holds: delete the unfinished upload first.` });
    const from = at.offset;
    show({ phase: 'sending', sent: from, message: from > 0 ? `Continuing at ${sizeText(from)}` : '' });
    const r = await deps.put(name, file.slice(from), from, total, (n) => show({ sent: from + n }), signal);
    if (r.kind === 'done') return show({ phase: 'done', sent: total, message: `${name} is uploaded.` });
    if (r.kind === 'partial') {
      drops = 0;
      continue;
    }
    if (r.kind === 'refused') {
      // Somebody else moved the upload on: continue from where it is.
      if (r.status === 409 && r.offset !== undefined) continue;
      return show({ phase: 'failed', message: r.error });
    }
    if (signal.aborted) continue;
    if (view.sent > from) drops = 0;
    if (++drops > MAX_RETRIES) return show({ phase: 'failed', message: 'The connection keeps dropping; choose the same file again to continue.' });
    show({ phase: 'retrying', message: 'Connection lost, continuing…' });
    await deps.sleep(RETRY_MS[Math.min(drops - 1, RETRY_MS.length - 1)], signal).catch(() => {});
  }
}

/** The real transport: HEAD for the offset, XMLHttpRequest for the PUT (fetch has no upload progress). Direct connections only. */
export function browserUploadDeps(): UploadDeps {
  const url = (name: string) => `/api/media/images/${encodeURIComponent(name)}`;
  return {
    async offset(name) {
      const r = await fetch(url(name), { method: 'HEAD', credentials: 'same-origin', cache: 'no-store' });
      if (r.status === 404) return { offset: 0, complete: false };
      if (!r.ok) throw new Error(`HTTP ${r.status}`);
      return { offset: Number(r.headers.get('upload-offset') ?? 0), complete: r.headers.get('upload-complete') === '1' };
    },
    put(name, blob, offset, total, progress, signal) {
      return new Promise<PutResult>((resolve) => {
        const x = new XMLHttpRequest();
        x.open('PUT', url(name));
        x.withCredentials = true;
        x.setRequestHeader('Content-Type', 'application/octet-stream');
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
          let j: { error?: string; offset?: number; complete?: boolean } = {};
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
          else resolve({ kind: 'refused', status: x.status, error: j.error ?? `HTTP ${x.status}`, offset: j.offset });
        };
        x.send(blob);
      });
    },
    sleep(ms, signal) {
      return new Promise((resolve, reject) => {
        const t = setTimeout(resolve, ms);
        signal.addEventListener('abort', () => {
          clearTimeout(t);
          reject(new Error('aborted'));
        });
      });
    },
  };
}
