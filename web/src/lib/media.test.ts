// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Ahmet OZER

import { describe, expect, it, vi } from 'vitest';
import { dateText, deleteImage, fingerprintOf, FINGERPRINT_BYTES, HttpError, insertImage, loadMedia, mediaSectionShown, nameProblem, sizeText, storedName, upload, type PutResult, type UploadDeps, type UploadView } from './media';

describe('names', () => {
  it('accepts what the device accepts', () => {
    for (const ok of ['debian-12.iso', 'WIN11.ISO', 'a.img', 'x_y-1.2.iso']) expect(nameProblem(ok)).toBeNull();
    for (const bad of ['', '.x.iso', '../a.iso', 'a/b.iso', 'a b.iso', 'a.exe', 'ä.iso', 'a.iso.part']) expect(nameProblem(bad)).not.toBeNull();
    expect(nameProblem(`${'a'.repeat(245)}.iso`)).toBeNull();
    expect(nameProblem(`${'a'.repeat(246)}.iso`)).not.toBeNull();
  });
  it('stores a picked file under a safe name', () => {
    expect(storedName('Win 11 (x64).iso')).toBe('Win_11__x64_.iso');
    expect(storedName('..hidden.img')).toBe('hidden.img');
    expect(storedName('ubuntu.ISO')).toBe('ubuntu.ISO');
    expect(storedName('notes.txt')).toBeNull();
    expect(storedName(`${'b'.repeat(300)}.iso`)).toBe(`${'b'.repeat(245)}.iso`);
  });
});

describe('words', () => {
  it('sizes in decimal units', () => {
    expect(sizeText(512)).toBe('512 B');
    expect(sizeText(700_000_000)).toBe('700 MB');
    expect(sizeText(4_700_000_000)).toBe('4.70 GB');
    expect(sizeText(null)).toBe('-');
  });
  it('dates as local YYYY-MM-DD HH:MM', () => {
    expect(dateText(0)).toMatch(/^\d{4}-\d{2}-\d{2} \d{2}:\d{2}$/);
  });
});

describe('calls', () => {
  it('insert posts the name and mode; errors carry the device message', async () => {
    const f = vi.fn(async () => new Response(JSON.stringify({ available: true, inserted: { name: 'a.iso', mode: 'flash' } }), { status: 200 }));
    const s = await insertImage(f, 'a.iso', 'flash');
    const [url, init] = f.mock.calls[0] as unknown as [string, RequestInit];
    expect(url).toBe('/api/media/insert');
    expect(init.method).toBe('POST');
    expect(JSON.parse(String(init.body))).toEqual({ name: 'a.iso', mode: 'flash' });
    expect(s.inserted?.mode).toBe('flash');
    const busy = async () => new Response(JSON.stringify({ error: 'a.iso is in the drive: eject it first' }), { status: 409 });
    await expect(deleteImage(busy, 'a.iso')).rejects.toThrow('eject it first');
  });
});

/** A device that holds `have` bytes of an upload of `rec` and takes what a PUT sends, per the script. */
function fakeDevice(script: (PutResult | 'all' | number)[], have = 0, rec: { total: number; fingerprint: string } | null = null) {
  const calls: { offset: number; len: number; fp: string }[] = [];
  const sleeps: number[] = [];
  let at = have;
  let complete = false;
  let meta = rec;
  const deps: UploadDeps = {
    async offset() {
      return { offset: at, complete, total: meta?.total ?? null, fingerprint: meta?.fingerprint ?? null };
    },
    async put(_name, blob, offset, total, fp, progress) {
      calls.push({ offset, len: blob.size, fp });
      if (offset === 0) meta = { total, fingerprint: fp };
      const step = script.shift() ?? 'all';
      if (step === 'all') {
        progress(blob.size);
        at = total;
        complete = true;
        return { kind: 'done' };
      }
      if (typeof step === 'number') {
        // `step` bytes arrive, then the connection drops.
        progress(step);
        at = offset + step;
        return { kind: 'network' };
      }
      return step;
    },
    sleep: async (ms) => {
      sleeps.push(ms);
    },
  };
  return { deps, calls, sleeps };
}

const FP = '100-1-abc';
const go = (d: { deps: UploadDeps }, opts: { restart?: boolean } = {}, views: UploadView[] = []) =>
  upload(d.deps, file, 'a.iso', FP, (x) => views.push(x), new AbortController().signal, opts);
const file = new Blob([new Uint8Array(100)]);

describe('upload', () => {
  it('sends everything in one go when nothing drops', async () => {
    const d = fakeDevice([]);
    const v = await go(d);
    expect(v.phase).toBe('done');
    expect(v.sent).toBe(100);
    expect(d.calls).toEqual([{ offset: 0, len: 100, fp: FP }]);
  });
  it('continues from the device offset after every drop', async () => {
    const d = fakeDevice([30, 25, 'all']);
    const views: UploadView[] = [];
    const v = await go(d, {}, views);
    expect(v.phase).toBe('done');
    expect(d.calls.map((c) => [c.offset, c.len])).toEqual([
      [0, 100],
      [30, 70],
      [55, 45],
    ]);
    expect(views.some((x) => x.phase === 'retrying')).toBe(true);
  });
  it('waits while the device still closes the upload that broke off, then continues', async () => {
    const d = fakeDevice([40, { kind: 'refused', status: 409, code: 'busy', error: 'an upload of a.iso is already running' }, 'all']);
    const v = await go(d);
    expect(v.phase).toBe('done');
    expect(d.calls.map((c) => [c.offset, c.len])).toEqual([
      [0, 100],
      [40, 60],
      [40, 60],
    ]);
    expect(d.sleeps.length).toBe(2);
  });
  it('resumes an upload of the same file an earlier page left', async () => {
    const d = fakeDevice([], 60, { total: 100, fingerprint: FP });
    expect((await go(d)).phase).toBe('done');
    expect(d.calls.map((c) => [c.offset, c.len])).toEqual([[60, 40]]);
  });
  it('never joins another file: a conflict, then start over on request', async () => {
    for (const rec of [{ total: 100, fingerprint: 'other' }, { total: 90, fingerprint: FP }, null]) {
      const d = fakeDevice([], 60, rec);
      const v = await go(d);
      expect(v.phase).toBe('conflict');
      expect(v.message).toContain('another file');
      expect(d.calls).toEqual([]);
      const again = await go(d, { restart: true });
      expect(again.phase).toBe('done');
      expect(d.calls.map((c) => [c.offset, c.len])).toEqual([[0, 100]]);
    }
    // The device says so itself (another page changed it meanwhile).
    const d = fakeDevice([{ kind: 'refused', status: 409, code: 'mismatch', error: 'another file' }]);
    expect((await go(d)).phase).toBe('conflict');
  });
  it('a finished image counts only when it is this file', async () => {
    const same = fakeDevice([], 100, { total: 100, fingerprint: FP });
    const deps = { ...same.deps, offset: async () => ({ offset: 100, complete: true, total: 100, fingerprint: FP }) };
    expect((await upload(deps, file, 'a.iso', FP, () => {}, new AbortController().signal)).phase).toBe('done');
    for (const fp of ['other', null]) {
      const put = vi.fn();
      const d: UploadDeps = { offset: async () => ({ offset: 100, complete: true, total: fp ? 100 : null, fingerprint: fp }), put, sleep: async () => {} };
      const v = await upload(d, file, 'a.iso', FP, () => {}, new AbortController().signal);
      expect(v.phase).toBe('failed');
      expect(v.message).toContain('delete it first');
      expect(put).not.toHaveBeenCalled();
    }
  });
  it('a logged-out HEAD or PUT fails at once', async () => {
    const sleep = vi.fn(async () => {});
    const d: UploadDeps = { offset: async () => Promise.reject(new HttpError(401)), put: vi.fn(), sleep };
    const v = await upload(d, file, 'a.iso', FP, () => {}, new AbortController().signal);
    expect(v.phase).toBe('failed');
    expect(v.message).toContain('log in again');
    expect(sleep).not.toHaveBeenCalled();
    const p = fakeDevice([{ kind: 'refused', status: 403, error: 'cross-origin' }]);
    expect((await go(p)).message).toContain('log in again');
  });
  it('backs off on partial replies', async () => {
    const d = fakeDevice([{ kind: 'partial', offset: 0 }, { kind: 'partial', offset: 0 }, 'all']);
    expect((await go(d)).phase).toBe('done');
    expect(d.sleeps).toEqual([1000, 2000]);
  });
  it('stops on a refusal with the device message', async () => {
    const d = fakeDevice([{ kind: 'refused', status: 507, error: 'not enough free space: 1 MiB needed, 0 MiB free' }]);
    const v = await go(d);
    expect(v.phase).toBe('failed');
    expect(v.message).toContain('free space');
  });
  it('gives up after many drops without progress, and can be cancelled', async () => {
    const d = fakeDevice(Array.from({ length: 100 }, () => ({ kind: 'network' }) as PutResult));
    expect((await go(d)).phase).toBe('failed');
    const ac = new AbortController();
    ac.abort();
    const c = await upload(fakeDevice([]).deps, file, 'a.iso', FP, () => {}, ac.signal);
    expect(c.phase).toBe('cancelled');
  });
});

describe('fingerprintOf', () => {
  it('is size, last change and the SHA-256 of the first MiB', async () => {
    const f = new File([new Uint8Array([1, 2, 3])], 'a.iso', { lastModified: 1234 });
    const fp = await fingerprintOf(f);
    expect(fp).toBe('3-1234-039058c6f2c0cb492c533b0a4d14ef77cc0f78abccced5287d84a1a2011cfb81');
    expect(fp).toMatch(/^[A-Za-z0-9._:-]{1,128}$/);
    expect(await fingerprintOf(f, null)).toBe('3-1234');
    // Only the first MiB counts: a change after it keeps the fingerprint, before it does not.
    const big = (at: number) => {
      const b = new Uint8Array(FINGERPRINT_BYTES + 10);
      b[at] = 7;
      return new File([b], 'b.iso', { lastModified: 1 });
    };
    expect(await fingerprintOf(big(FINGERPRINT_BYTES + 5))).toBe(await fingerprintOf(big(FINGERPRINT_BYTES + 1)));
    expect(await fingerprintOf(big(5))).not.toBe(await fingerprintOf(big(6)));
  });
});

describe('the Settings panel status', () => {
  const answer = (status: number, body: unknown) => async () => new Response(JSON.stringify(body), { status, headers: { 'content-type': 'application/json' } });
  const st = (code: string | null, available = false) => ({ available, code, reason: code, read_only: false, max_size: null, free: null, total: null, images: [], partial: [], inserted: null, uploading: [] });
  it('shows the section for the USB helper\'s drive though nothing is configured here', async () => {
    // A primary without [media] forwards to its helper: the helper's answers decide.
    expect(mediaSectionShown(await loadMedia(answer(200, st(null, true))))).toBe(true);
    for (const code of ['helper_offline', 'helper_unsupported', 'remote', 'no_gadget']) expect(mediaSectionShown(await loadMedia(answer(200, st(code))))).toBe(true);
    // Configured nowhere (here nor on the helper): no section.
    expect(mediaSectionShown(await loadMedia(answer(200, st('not_configured'))))).toBe(false);
  });
  it('a status that cannot be read shows the section with why, not nothing', async () => {
    const bad = await loadMedia(answer(503, { error: 'the USB helper disconnected during the request', code: 'helper_offline' }));
    expect(mediaSectionShown(bad)).toBe(true);
    expect(bad.available).toBe(false);
    expect(bad.reason).toContain('the USB helper disconnected');
    const gone = await loadMedia(async () => Promise.reject(new TypeError('Failed to fetch')));
    expect(mediaSectionShown(gone)).toBe(true);
    expect(gone.reason).toContain('Failed to fetch');
    expect(mediaSectionShown(null)).toBe(false);
    // A request that never ends: given up, and the section says so.
    const hung = await loadMedia((_i, init) => new Promise((_r, reject) => init?.signal?.addEventListener('abort', () => reject(new Error('aborted')))), 20);
    expect(mediaSectionShown(hung)).toBe(true);
    expect(hung.reason).toContain('no answer within');
  });
});
