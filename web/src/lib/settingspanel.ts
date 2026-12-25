// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Ahmet OZER

import { saveNote, type Settings } from './bandwidth';

// Small pure helpers of the Settings panel (the DOM part is in views/SettingsPanel.svelte).

export const SECTIONS = [
  { id: 'video', title: 'Video' },
  { id: 'sound', title: 'Sound' },
  { id: 'camera', title: 'Camera' },
  { id: 'input', title: 'Input' },
  { id: 'media', title: 'Virtual media' },
  { id: 'ai', title: 'AI access' },
  { id: 'remote', title: 'Remote access' },
  { id: 'processing', title: 'Video processing' },
  { id: 'helper', title: 'USB helper' },
  { id: 'about', title: 'About and status' },
] as const;
export type SectionId = (typeof SECTIONS)[number]['id'];

export function sectionTitle(id: SectionId): string {
  return SECTIONS.find((s) => s.id === id)?.title ?? id;
}

/**
 * Tab inside a modal dialog: the index to focus next among `count` focusable elements, wrapping at
 * both ends. `current` is -1 when the focus is outside the dialog, which a Tab brings in at the
 * first (or, with Shift, the last) element.
 */
export function tabTarget(current: number, count: number, shift: boolean): number {
  if (count <= 0) return -1;
  if (current < 0 || current >= count) return shift ? count - 1 : 0;
  return shift ? (current + count - 1) % count : (current + 1) % count;
}

/** What a key does while the panel is open: close it, move the focus, or nothing special. */
export type PanelKey = { kind: 'close' } | { kind: 'tab'; shift: boolean } | null;

export function panelKey(e: { key: string; shiftKey?: boolean; defaultPrevented?: boolean }): PanelKey {
  if (e.key === 'Escape') return { kind: 'close' };
  if (e.key === 'Tab') return { kind: 'tab', shift: !!e.shiftKey };
  return null;
}

/** CSS selector of what can take the focus inside the dialog. */
export const FOCUSABLE =
  'button:not([disabled]), input:not([disabled]), select:not([disabled]), textarea:not([disabled]), [href], [tabindex]:not([tabindex="-1"])';

/**
 * One change through `PUT /api/video/settings`: the new settings and the one note for the panel
 * ("Not saved: read-only system." when the config disk is read-only, '' when saved). Throws the
 * server's error message.
 */
export async function applyChange<P>(put: (patch: P) => Promise<Settings>, patch: P): Promise<{ settings: Settings; note: string }> {
  const settings = await put(patch);
  return { settings, note: saveNote(settings) };
}
