// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Ahmet OZER

// Start the input layer without letting a failure pass silently: the error is returned for
// the UI to show and reported to the device log.

import { attachInput, type InputContext, type InputController } from './index';
import { errorText, type Reporter } from '../report';

export interface SafeAttach {
  input: InputController | null;
  /** Shown to the user when the input layer could not start. */
  error: string | null;
}

export function safeAttachInput(
  ctx: InputContext,
  report: Reporter,
  attach: (c: InputContext) => InputController = attachInput,
): SafeAttach {
  try {
    return { input: attach({ ...ctx, report }), error: null };
  } catch (e) {
    const text = errorText(e);
    report('input-attach', text);
    return { input: null, error: text };
  }
}
