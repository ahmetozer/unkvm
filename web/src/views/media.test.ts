// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Ahmet OZER

// Settings > Virtual media, rendered on the server side: the list, what is in the drive, the
// actions offered in each state.
import { describe, expect, it } from 'vitest';
import { render } from 'svelte/server';
import MediaSection from './MediaSection.svelte';
import type { MediaStatus } from '../lib/media';

const base: MediaStatus = {
  available: true,
  code: null,
  reason: null,
  read_only: false,
  max_size: null,
  free: 20_000_000_000,
  total: 32_000_000_000,
  images: [
    { name: 'debian-12.iso', size: 650_000_000, mtime: 1_766_000_000 },
    { name: 'win11.iso', size: 5_400_000_000, mtime: 1_766_100_000 },
  ],
  partial: [],
  inserted: null,
  uploading: [],
};

// eslint-disable-next-line @typescript-eslint/no-explicit-any
const html = (props: any) => render(MediaSection as never, { props: { remote: false, ...props } }).body;
const count = (h: string, id: string) => (h.match(new RegExp(`data-testid="${id}"`, 'g')) ?? []).length;

describe('MediaSection', () => {
  it('lists the images with size and date, an empty drive, insert and delete for each', () => {
    const h = html({ initial: base });
    expect(h).toContain('debian-12.iso');
    expect(h).toContain('650 MB');
    expect(h).toContain('5.40 GB');
    expect(h).toMatch(/\d{4}-\d{2}-\d{2} \d{2}:\d{2}/);
    expect(h).toMatch(/data-testid="media-inserted"[^>]*>empty</);
    expect(count(h, 'media-insert')).toBe(2);
    expect(count(h, 'media-delete')).toBe(2);
    expect(count(h, 'media-eject')).toBe(0);
    expect(h).toContain('data-testid="media-upload-button"');
    expect(h).toContain('20.0 GB free of 32.0 GB');
    // CD is the default mode.
    expect(h).toMatch(/aria-checked="true"[^>]*data-testid="media-mode-cd"/);
  });
  it('marks the inserted image, offers eject, and no insert or delete for it', () => {
    const h = html({ initial: { ...base, inserted: { name: 'win11.iso', mode: 'cd', external: false } } });
    expect(h).toMatch(/data-testid="media-inserted"[^>]*>win11.iso \(CD\)</);
    expect(h).toContain('in the drive (CD)');
    expect(count(h, 'media-eject')).toBe(1);
    expect(count(h, 'media-insert')).toBe(1);
    expect(count(h, 'media-delete')).toBe(1);
  });
  it('a read-only disk lists and inserts but offers no upload or delete', () => {
    const h = html({ initial: { ...base, read_only: true } });
    expect(count(h, 'media-insert')).toBe(2);
    expect(count(h, 'media-delete')).toBe(0);
    expect(count(h, 'media-upload-button')).toBe(0);
    expect(h).toContain('Read-only disk');
  });
  it('shows an unfinished upload with how to continue it', () => {
    const h = html({ initial: { ...base, partial: [{ name: 'big.img', size: 1_000_000_000, mtime: 1_766_000_000 }] } });
    expect(h).toContain('big.img');
    expect(h).toContain('unfinished upload, 1.00 GB: choose the same file to continue');
  });
  it('over remote access there is no upload button', () => {
    const h = html({ initial: base, remote: true });
    expect(count(h, 'media-upload-button')).toBe(0);
    expect(h).toContain('Upload needs a direct connection');
  });
  it('unavailable: only the reason', () => {
    const h = html({
      initial: { ...base, available: false, code: 'remote', reason: "the USB gadget is the helper's", images: [] },
    });
    expect(h).toContain("Not available: the USB gadget is the helper's");
    expect(count(h, 'media-list')).toBe(0);
    expect(count(h, 'media-upload-button')).toBe(0);
  });
});

// ---- in the Settings panel ----------------------------------------------------------------
import SettingsPanel from './SettingsPanel.svelte';
import { emptyMjpegStats } from '../lib/mjpeg';
import { emptyStats } from '../lib/stats';
import { noLimits } from '../lib/mjpegcap';

const panel = (initialMedia: MediaStatus | null) =>
  render(SettingsPanel as never, {
    // eslint-disable-next-line @typescript-eslint/no-explicit-any
    props: <any>{
      onClose: () => {},
      mode: { pref: 'h264', active: 'h264', available: true, notice: null },
      setMode: () => {},
      mjpegStats: { ...emptyMjpegStats },
      limits: { ...noLimits },
      setLimits: () => {},
      control: { open: true, rttMs: 4, video: null, hid: null, hidStats: null, clients: 1 },
      stats: { ...emptyStats },
      signOut: () => {},
      initialMedia,
    },
  }).body;

describe('SettingsPanel media section', () => {
  it('is shown when configured, greyed when unusable, hidden when not configured', () => {
    expect(panel(base)).toContain('id="sec-media"');
    expect(panel(base)).toContain('Virtual media');
    const off = panel({ ...base, available: false, code: 'no_function', reason: 'the kernel has no mass storage gadget function' });
    expect(off).toContain('id="sec-media"');
    expect(off).toContain('Not available: the kernel has no mass storage');
    expect(panel({ ...base, available: false, code: 'not_configured', reason: 'off' })).not.toContain('id="sec-media"');
    expect(panel(null)).not.toContain('id="sec-media"');
  });
});
