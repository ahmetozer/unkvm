// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Ahmet OZER

import { describe, expect, it, vi } from 'vitest';
import { dateText, deleteImage, insertImage, nameProblem, sizeText, storedName, upload, type PutResult, type UploadDeps, type UploadView } from './media';

describe('names', () => {
  it('accepts what the device accepts', () => {
    for (const ok of ['debian-12.iso', 'WIN11.ISO', 'a.img', 'x_y-1.2.iso']) expect(nameProblem(ok)).toBeNull();
    for (const bad of ['', '.x.iso', '../a.iso', 'a/b.iso', 'a b.iso', 'a.exe', 'ä.iso', 'a.iso.part']) expect(nameProblem(bad)).not.toBeNull();
    expect(nameProblem(`${'a'.repeat(247)}.iso`)).not.toBeNull();
  });
  it('stores a picked file under a safe name', () => {
    expect(storedName('Win 11 (x64).iso')).toBe('Win_11__x64_.iso');
    expect(storedName('..hidden.img')).toBe('hidden.img');
    expect(storedName('ubuntu.ISO')).toBe('ubuntu.ISO');
    expect(storedName('notes.txt')).toBeNull();
    expect(storedName(`${'b'.repeat(300)}.iso`)).toBe(`${'b'.repeat(246)}.iso`);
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

/** A device that holds `have` bytes of the upload and takes what a PUT sends, per the script. */
function fakeDevice(script: (PutResult | 'all' | number)[], have = 0) {
  const calls: { offset: number; len: number }[] = [];
  let at = have;
  let complete = false;
  const deps: UploadDeps = {
    async offset() {
      return { offset: at, complete };
    },
    async put(_name, blob, offset, total, progress) {
      calls.push({ offset, len: blob.size });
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
    sleep: async () => {},
  };
  return { deps, calls };
}

describe('upload', () => {
  const file = new Blob([new Uint8Array(100)]);
  it('sends everything in one go when nothing drops', async () => {
    const d = fakeDevice([]);
    const views: UploadView[] = [];
    const v = await upload(d.deps, file, 'a.iso', (x) => views.push(x), new AbortController().signal);
    expect(v.phase).toBe('done');
    expect(v.sent).toBe(100);
    expect(d.calls).toEqual([{ offset: 0, len: 100 }]);
  });
  it('continues from the device offset after every drop', async () => {
    const d = fakeDevice([30, 25, 'all']);
    const views: UploadView[] = [];
    const v = await upload(d.deps, file, 'a.iso', (x) => views.push(x), new AbortController().signal);
    expect(v.phase).toBe('done');
    expect(d.calls).toEqual([
      { offset: 0, len: 100 },
      { offset: 30, len: 70 },
      { offset: 55, len: 45 },
    ]);
    expect(views.some((x) => x.phase === 'retrying')).toBe(true);
  });
  it('resumes an upload an earlier page left', async () => {
    const d = fakeDevice([], 60);
    const v = await upload(d.deps, file, 'a.iso', () => {}, new AbortController().signal);
    expect(v.phase).toBe('done');
    expect(d.calls).toEqual([{ offset: 60, len: 40 }]);
  });
  it('stops on a refusal with the device message', async () => {
    const d = fakeDevice([{ kind: 'refused', status: 507, error: 'not enough free space: 1 MiB needed, 0 MiB free' }]);
    const v = await upload(d.deps, file, 'a.iso', () => {}, new AbortController().signal);
    expect(v.phase).toBe('failed');
    expect(v.message).toContain('free space');
  });
  it('gives up after many drops without progress, and can be cancelled', async () => {
    const d = fakeDevice(Array.from({ length: 100 }, () => ({ kind: 'network' }) as PutResult));
    const v = await upload(d.deps, file, 'a.iso', () => {}, new AbortController().signal);
    expect(v.phase).toBe('failed');
    const ac = new AbortController();
    ac.abort();
    const c = await upload(fakeDevice([]).deps, file, 'a.iso', () => {}, ac.signal);
    expect(c.phase).toBe('cancelled');
  });
  it('refuses to overwrite a finished image of the same name', async () => {
    const deps: UploadDeps = { offset: async () => ({ offset: 5, complete: true }), put: vi.fn(), sleep: async () => {} };
    const v = await upload(deps, file, 'a.iso', () => {}, new AbortController().signal);
    expect(v.phase).toBe('failed');
    expect(v.message).toContain('delete it first');
    expect(deps.put).not.toHaveBeenCalled();
  });
});
