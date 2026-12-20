// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Ahmet OZER

// US-layout text to key presses (the same layout the server's paste uses), and key-name fallbacks
// for soft keyboards that report `code` as an empty string.

export interface Stroke { code: string; shift: boolean }

const UNSHIFTED = "`1234567890-=[]\x5c;',./";
const SHIFTED = '~!@#$%^&*()_+{}|:"<>?';
const SYMBOL_CODES = [
  'Backquote', 'Digit1', 'Digit2', 'Digit3', 'Digit4', 'Digit5', 'Digit6', 'Digit7', 'Digit8', 'Digit9', 'Digit0',
  'Minus', 'Equal', 'BracketLeft', 'BracketRight', 'Backslash', 'Semicolon', 'Quote', 'Comma', 'Period', 'Slash',
];

const table = new Map<string, Stroke>();
for (let i = 0; i < 26; i++) {
  const lower = String.fromCharCode(97 + i);
  const code = `Key${lower.toUpperCase()}`;
  table.set(lower, { code, shift: false });
  table.set(lower.toUpperCase(), { code, shift: true });
}
SYMBOL_CODES.forEach((code, i) => {
  table.set(UNSHIFTED[i], { code, shift: false });
  table.set(SHIFTED[i], { code, shift: true });
});
table.set(' ', { code: 'Space', shift: false });
table.set('\n', { code: 'Enter', shift: false });
table.set('\t', { code: 'Tab', shift: false });

/** The key (and shift) that types `ch` on a US keyboard, or null. */
export function strokeFor(ch: string): Stroke | null {
  return table.get(ch) ?? null;
}

/** `KeyboardEvent.key` values to codes, for events whose `code` is empty (iOS soft keyboard). */
const NAMED: Record<string, string> = {
  Backspace: 'Backspace', Enter: 'Enter', Tab: 'Tab', Escape: 'Escape', Delete: 'Delete',
  ArrowUp: 'ArrowUp', ArrowDown: 'ArrowDown', ArrowLeft: 'ArrowLeft', ArrowRight: 'ArrowRight',
  Home: 'Home', End: 'End', PageUp: 'PageUp', PageDown: 'PageDown',
};
export function codeFromKey(key: string): string | null {
  return NAMED[key] ?? null;
}

/** Strokes for a string; characters not on a US keyboard are skipped and counted. */
export function strokesFor(text: string): { strokes: Stroke[]; skipped: number } {
  const strokes: Stroke[] = [];
  let skipped = 0;
  for (const ch of text.replace(/\r\n?/g, '\n')) {
    const s = strokeFor(ch);
    if (s) strokes.push(s);
    else skipped++;
  }
  return { strokes, skipped };
}
