// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Ahmet OZER

import { describe, expect, it } from 'vitest';
import { ALL_BAR_CODES, SHORTCUTS } from './layout';
import { strokeFor } from './text';
import csv from '../../../../src/hid/keymap.csv?raw';

// The server's key table (the source of /api/keymap) is the repo's keymap.csv.
const serverKeys = new Set(csv.split('\n').slice(1).map((l: string) => l.split(',')[0]).filter(Boolean));

describe('key bar layout', () => {
  it('every key it can send exists in the server key table', () => {
    for (const c of ALL_BAR_CODES) expect(serverKeys.has(c), c).toBe(true);
  });
  it('typed-text codes exist in the server key table', () => {
    for (let c = 0x20; c < 0x7f; c++) {
      const s = strokeFor(String.fromCharCode(c))!;
      expect(serverKeys.has(s.code), s.code).toBe(true);
    }
    for (const code of ['Enter', 'Tab', 'Backspace', 'ShiftLeft']) expect(serverKeys.has(code)).toBe(true);
  });
  it('shortcuts list modifiers first', () => {
    for (const s of SHORTCUTS) expect(s.codes.at(-1)).not.toMatch(/^(Control|Alt|Meta|Shift)/);
  });
});
