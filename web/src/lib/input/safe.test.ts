// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Ahmet OZER

import { describe, expect, it, vi } from 'vitest';
import { safeAttachInput } from './safe';
import type { InputContext, InputController } from './index';

const ctx = { surface: {}, video: {}, control: {} } as unknown as InputContext;

describe('safeAttachInput', () => {
  it('returns the controller and hands the reporter to the input layer', () => {
    const report = vi.fn();
    const ctl = { destroy() {} } as unknown as InputController;
    let seen: InputContext | null = null;
    const r = safeAttachInput(ctx, report, (c) => ((seen = c), ctl));
    expect(r).toEqual({ input: ctl, error: null });
    expect(seen!.report).toBe(report);
    expect(report).not.toHaveBeenCalled();
  });

  it('a throwing attach becomes a visible error and a server report', () => {
    const report = vi.fn();
    const r = safeAttachInput(ctx, report, () => {
      throw new TypeError('surface.setPointerCapture is not a function');
    });
    expect(r.input).toBeNull();
    expect(r.error).toMatch(/^TypeError: surface\.setPointerCapture is not a function/);
    expect(report).toHaveBeenCalledWith('input-attach', r.error);
  });

  it('non-Error throws are reported as text', () => {
    const report = vi.fn();
    const r = safeAttachInput(ctx, report, () => {
      throw 'nope';
    });
    expect(r.error).toBe('nope');
    expect(report).toHaveBeenCalledWith('input-attach', 'nope');
  });
});
