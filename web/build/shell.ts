// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Ahmet OZER

import { createHash } from 'node:crypto';
import { readdirSync, readFileSync, renameSync, rmSync, writeFileSync } from 'node:fs';
import { join, relative, resolve } from 'node:path';
import type { Plugin } from 'vite';

/** What the service worker precaches. `version` changes whenever any listed file does. */
export interface Shell { version: string; index: string; files: string[] }

const sha256 = (b: Uint8Array): string => createHash('sha256').update(b).digest('hex');

/** `files`: paths relative to the build directory, '/' separators. The worker itself and source maps are not listed. */
export function shellOf(files: { path: string; bytes: Uint8Array }[]): Shell {
  const kept = files
    .filter((f) => f.path !== 'sw.js' && !f.path.endsWith('.map'))
    .sort((a, b) => (a.path < b.path ? -1 : a.path > b.path ? 1 : 0));
  const index = kept.find((f) => f.path === 'index.html');
  if (!index) throw new Error('shell: index.html is missing from the build');
  const all = createHash('sha256');
  for (const f of kept) all.update(f.path + '\n' + sha256(f.bytes) + '\n');
  return { version: all.digest('hex').slice(0, 12), index: sha256(index.bytes), files: kept.map((f) => '/' + f.path) };
}

const SHELL_LINE = /^const SHELL = \{ version: 'dev'.*$/gm;

/** Joins the pure part (policy.js, `export` removed) and the worker, with the shell written in. Fails rather than ship a worker that caches nothing. */
export function buildWorker(policy: string, sw: string, shell: Shell): string {
  if ((sw.match(SHELL_LINE) ?? []).length !== 1) {
    throw new Error("shell: sw.js must hold exactly one `const SHELL = { version: 'dev'` line");
  }
  const body = sw.replace(SHELL_LINE, () => `const SHELL = ${JSON.stringify(shell)}; // written by the build (web/build/shell.ts)`);
  return policy.replace(/^export /gm, '') + '\n' + body;
}

function walk(dir: string): string[] {
  return readdirSync(dir, { withFileTypes: true }).flatMap((e) => (e.isDirectory() ? walk(join(dir, e.name)) : [join(dir, e.name)]));
}

/** Writes dist/sw.js after the bundle is complete, so its list covers every file of the build. */
export function shellPlugin(): Plugin {
  let root = '';
  let outDir = '';
  return {
    name: 'unkvm-shell',
    apply: 'build',
    configResolved(c) { root = c.root; outDir = resolve(c.root, c.build.outDir); },
    closeBundle() {
      const files = walk(outDir).map((p) => ({ path: relative(outDir, p).split('\\').join('/'), bytes: readFileSync(p) }));
      const text = buildWorker(
        readFileSync(resolve(root, 'sw/policy.js'), 'utf8'),
        readFileSync(resolve(root, 'sw/sw.js'), 'utf8'),
        shellOf(files),
      );
      const tmp = join(outDir, 'sw.js.tmp');
      writeFileSync(tmp, text);
      renameSync(tmp, join(outDir, 'sw.js'));
      rmSync(tmp, { force: true });
    },
  };
}
