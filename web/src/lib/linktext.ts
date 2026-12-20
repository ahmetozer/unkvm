// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Ahmet OZER

// Words for the link state (lib/link.ts): the "Cannot reach the device" screen and the toolbar badge. Pure.

import type { LinkKind, LinkState } from './link';

export interface OfflineScreen {
  title: string;
  lines: string[];
  /** Show the Retry button. */
  retry: boolean;
  /** A try runs now (the button says so and waits). */
  busy: boolean;
}

const IOS_NOTE =
  'On an iPhone or iPad, an app added to the Home Screen keeps its own storage, separate from Safari: open the app itself at home once.';

export function offlineScreen(s: LinkState, now: number): OfflineScreen {
  if (s.kind === 'checking' || s.kind === 'connecting' || s.kind === 'direct' || s.kind === 'remote') {
    return {
      title: 'Connecting to the device',
      lines: [s.detail ? `${s.detail}…` : 'Looking for the device…'],
      retry: false,
      busy: true,
    };
  }
  const next = s.retryAt ? Math.max(0, Math.ceil((s.retryAt - now) / 1000)) : null;
  const again = next !== null ? (next > 0 ? `Trying again in ${next} s.` : 'Trying again…') : '';
  switch (s.reason) {
    case 'no-record':
      return {
        title: 'Cannot reach the device',
        lines: [
          'The device does not answer at this address, and this browser has no saved address for reaching it from outside.',
          'Open this page once at home or over the VPN and log in: the address is then saved and used from anywhere.',
          IOS_NOTE,
        ],
        retry: true,
        busy: false,
      };
    case 'disabled':
      return {
        title: 'Cannot reach the device',
        lines: [
          s.detail || 'Remote access is off on the device.',
          'Turn it on in Settings › Remote access while at home or on the VPN; then it can be reached from outside.',
          "Or set [remote] enabled = true in the device's config file.",
          again,
        ].filter(Boolean),
        retry: true,
        busy: false,
      };
    case 'no-webrtc':
      return { title: 'Cannot reach the device', lines: [s.detail, 'Remote access needs WebRTC, which this browser does not offer.'], retry: true, busy: false };
    default:
      return {
        title: 'Cannot reach the device',
        lines: [
          `Not at home, and dialling the device at its saved address failed: ${s.detail}`,
          'If the home internet address changed, open this page once over the VPN or at home to refresh the saved address.',
          again,
        ].filter(Boolean),
        retry: true,
        busy: false,
      };
  }
}

/** The badge beside the toolbar status. */
export function linkLabel(k: LinkKind): { text: string; title: string } {
  switch (k) {
    case 'direct':
      return { text: 'Direct', title: 'Reached directly (home network or VPN)' };
    case 'remote':
      return { text: 'Remote', title: 'Reached from outside through remote access (dial-in tunnel)' };
    case 'unreachable':
      return { text: 'Cannot reach', title: 'The device does not answer' };
    default:
      return { text: 'Connecting…', title: 'Looking for the device' };
  }
}
