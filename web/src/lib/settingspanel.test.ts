// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Ahmet OZER

import { describe, expect, it } from 'vitest';
import { panelKey, tabTarget } from './settingspanel';

describe('panel keys', () => {
  it('Escape closes, Tab is handled, others are left alone', () => {
    expect(panelKey({ key: 'Escape' })).toEqual({ kind: 'close' });
    expect(panelKey({ key: 'Tab', shiftKey: true })).toEqual({ kind: 'tab', shift: true });
    expect(panelKey({ key: 'a' })).toBeNull();
  });
  it('Tab wraps inside the dialog and comes in from outside', () => {
    expect(tabTarget(2, 3, false)).toBe(0);
    expect(tabTarget(0, 3, true)).toBe(2);
    expect(tabTarget(1, 3, false)).toBe(2);
    expect(tabTarget(-1, 3, false)).toBe(0);
    expect(tabTarget(-1, 3, true)).toBe(2);
    expect(tabTarget(0, 0, false)).toBe(-1);
  });
});
