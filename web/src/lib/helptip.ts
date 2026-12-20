// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Ahmet OZER

// Help tips ("?" buttons that reveal an explanation inline). Only one is open at a time, and
// Escape closes the open one before it closes anything around it (the Settings panel).

type Closer = () => void;
const opened = new Set<Closer>();

/** Called by a tip that just opened: closes every other open tip and remembers this one. */
export function noteOpened(close: Closer): void {
  for (const c of [...opened]) if (c !== close) c();
  opened.clear();
  opened.add(close);
}

/** Called by a tip that closed (or is destroyed). */
export function noteClosed(close: Closer): void {
  opened.delete(close);
}

/** Closes the open tip, if any. True when one was open (the key press is used up). */
export function closeOpenHelp(): boolean {
  if (opened.size === 0) return false;
  for (const c of [...opened]) c();
  opened.clear();
  return true;
}
