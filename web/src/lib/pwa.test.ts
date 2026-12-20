// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Ahmet OZER

import { describe, expect, it, vi } from 'vitest';
import { registerShell } from './pwa';

describe('registerShell', () => {
  it('registers /sw.js with scope / in a secure context', async () => {
    const register = vi.fn().mockResolvedValue({});
    expect(await registerShell({ isSecureContext: true, serviceWorker: { register } })).toBe(true);
    expect(register).toHaveBeenCalledWith('/sw.js', { scope: '/' });
  });
  it('does nothing outside a secure context or without service workers', async () => {
    const register = vi.fn();
    expect(await registerShell({ isSecureContext: false, serviceWorker: { register } })).toBe(false);
    expect(await registerShell({ isSecureContext: true })).toBe(false);
    expect(register).not.toHaveBeenCalled();
  });
  it('logs one line and resolves when registration fails', async () => {
    const log = vi.fn();
    const register = vi.fn().mockRejectedValue(new DOMException('SSL certificate error', 'SecurityError'));
    expect(await registerShell({ isSecureContext: true, serviceWorker: { register } }, log)).toBe(false);
    expect(log).toHaveBeenCalledTimes(1);
    expect(log.mock.calls[0]![0]).toContain('SSL certificate error');
  });
  it('survives a register that throws synchronously', async () => {
    const log = vi.fn();
    const register = () => { throw new Error('boom'); };
    expect(await registerShell({ isSecureContext: true, serviceWorker: { register } }, log)).toBe(false);
    expect(log).toHaveBeenCalledTimes(1);
  });
});
