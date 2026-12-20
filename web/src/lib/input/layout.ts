// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Ahmet OZER

// What the on-screen key bar offers: plain data so it can be checked against the server's key table.

export interface BarKey { code: string; label: string; title?: string }

export const MOD_KEYS: BarKey[] = [
  { code: 'ControlLeft', label: 'Ctrl' },
  { code: 'AltLeft', label: 'Alt' },
  { code: 'MetaLeft', label: 'Win', title: 'Windows / Command / Super' },
  { code: 'ShiftLeft', label: 'Shift' },
];

export const MAIN_KEYS: BarKey[] = [
  { code: 'Escape', label: 'Esc' },
  { code: 'Tab', label: 'Tab' },
];

export const NAV_KEYS: BarKey[] = [
  { code: 'ArrowLeft', label: '←', title: 'Left' },
  { code: 'ArrowUp', label: '↑', title: 'Up' },
  { code: 'ArrowDown', label: '↓', title: 'Down' },
  { code: 'ArrowRight', label: '→', title: 'Right' },
  { code: 'Home', label: 'Home' },
  { code: 'End', label: 'End' },
  { code: 'PageUp', label: 'PgUp' },
  { code: 'PageDown', label: 'PgDn' },
  { code: 'Delete', label: 'Del' },
  { code: 'Insert', label: 'Ins' },
];

export const FUNCTION_KEYS: BarKey[] = Array.from({ length: 12 }, (_, i) => ({ code: `F${i + 1}`, label: `F${i + 1}` }));

export interface Shortcut { label: string; codes: string[] }

export const SHORTCUTS: Shortcut[] = [
  { label: 'Ctrl+Alt+Del', codes: ['ControlLeft', 'AltLeft', 'Delete'] },
  { label: 'Ctrl+Shift+Esc', codes: ['ControlLeft', 'ShiftLeft', 'Escape'] },
  { label: 'Alt+Tab', codes: ['AltLeft', 'Tab'] },
  { label: 'Alt+F4', codes: ['AltLeft', 'F4'] },
  { label: 'Win+D', codes: ['MetaLeft', 'KeyD'] },
  { label: 'Win+R', codes: ['MetaLeft', 'KeyR'] },
  { label: 'Win+L', codes: ['MetaLeft', 'KeyL'] },
  { label: 'Ctrl+C', codes: ['ControlLeft', 'KeyC'] },
  { label: 'Ctrl+V', codes: ['ControlLeft', 'KeyV'] },
  { label: 'Ctrl+A', codes: ['ControlLeft', 'KeyA'] },
  { label: 'Ctrl+Z', codes: ['ControlLeft', 'KeyZ'] },
  { label: 'Print Screen', codes: ['PrintScreen'] },
];

export const ALL_BAR_CODES: string[] = [
  ...MOD_KEYS, ...MAIN_KEYS, ...NAV_KEYS, ...FUNCTION_KEYS,
].map((k) => k.code).concat(SHORTCUTS.flatMap((s) => s.codes));
