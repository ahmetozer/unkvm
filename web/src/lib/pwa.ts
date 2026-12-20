// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Ahmet OZER

// Registers the service worker (public/../sw/sw.js) that keeps the app shell for when the device cannot be reached.

export interface PwaEnv {
  isSecureContext: boolean;
  serviceWorker?: { register(url: string, o?: { scope: string }): Promise<unknown> };
}

/**
 * Only in a secure context that has a service worker. A failure (a self-signed certificate the browser only clicked
 * through, a blocked worker) costs one console line and nothing else.
 */
export async function registerShell(env: PwaEnv, log: (m: string) => void = console.info): Promise<boolean> {
  if (!env.isSecureContext || !env.serviceWorker) return false;
  try {
    await env.serviceWorker.register('/sw.js', { scope: '/' });
    return true;
  } catch (e) {
    log(`unkvm: offline shell not installed (${e instanceof Error ? e.message : String(e)})`);
    return false;
  }
}
