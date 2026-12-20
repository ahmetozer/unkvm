// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Ahmet OZER

import { defineConfig } from 'vitest/config';
import { svelte } from '@sveltejs/vite-plugin-svelte';
import { shellPlugin } from './build/shell.ts';

// Dev: `npm run dev` proxies the API to a running unkvm (default https://localhost:8443).
const target = process.env.UNKVM_URL ?? 'https://localhost:8443';

export default defineConfig({
  plugins: [svelte(), shellPlugin()],
  build: {
    outDir: 'dist',
    emptyOutDir: true,
    target: 'es2022',
    modulePreload: { polyfill: false }, // no inline script: the CSP forbids it
    cssCodeSplit: false,
    reportCompressedSize: true,
  },
  server: {
    proxy: { '/api': { target, secure: false, ws: true, changeOrigin: false } },
  },
  test: { include: ['src/**/*.test.ts', 'build/**/*.test.ts'], environment: 'node' },
});
