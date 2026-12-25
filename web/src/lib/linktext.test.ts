// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Ahmet OZER

import { describe, expect, it } from 'vitest';
import { render } from 'svelte/server';
import { linkLabel, offlineScreen } from './linktext';
import type { LinkState } from './link';
import RemoteSection from '../views/RemoteSection.svelte';
import type { RemoteInfo } from './remote/keeper';

const base: LinkState = { kind: 'unreachable', reason: 'failed', detail: 'The device did not answer.', retryAt: null, tunnelEpoch: 0 };

describe('the Cannot reach screen', () => {
  it('while dialling it says what it does, no Retry', () => {
    const s = offlineScreen({ ...base, kind: 'connecting', reason: null, detail: 'Not at home: dialling the device at its saved address' }, 0);
    expect(s.title).toBe('Connecting to the device');
    expect(s.lines[0]).toContain('dialling');
    expect(s.retry).toBe(false);
  });
  it('without a record: open the page once at home or over the VPN; the iOS note', () => {
    const s = offlineScreen({ ...base, reason: 'no-record' }, 0);
    expect(s.lines.join(' ')).toContain('once at home or over the VPN');
    expect(s.lines.join(' ')).toContain('Home Screen');
    expect(s.retry).toBe(true);
  });
  it('remote access off: turn it on in Settings at home or on the VPN; the config file as a second way', () => {
    const s = offlineScreen({ ...base, reason: 'disabled', detail: 'Remote access is off on the device (turned off in Settings).' }, 0);
    expect(s.lines[0]).toContain('Remote access is off on the device');
    expect(s.lines[1]).toContain('Settings › Remote access while at home or on the VPN');
    expect(s.lines[2]).toContain('[remote] enabled = true');
    expect(s.retry).toBe(true);
  });
  it('a failed dial: the reason, the refresh hint and the countdown', () => {
    const s = offlineScreen({ ...base, retryAt: 10_000 }, 7_100);
    expect(s.lines.join(' ')).toContain('The device did not answer.');
    expect(s.lines.join(' ')).toContain('home internet address changed');
    expect(s.lines).toContain('Trying again in 3 s.');
  });
  it('badge words', () => {
    expect(linkLabel('direct').text).toBe('Direct');
    expect(linkLabel('remote').text).toBe('Remote');
    expect(linkLabel('connecting').text).toBe('Connecting…');
    expect(linkLabel('unreachable').text).toBe('Cannot reach');
  });
});

describe('Settings > Remote access', () => {
  const empty: RemoteInfo = { status: null, record: null, lastDial: null, remembered: null, note: '' };
  const withCa = (ca: { present: boolean; fingerprint: string | null }, linkKind: 'direct' | 'remote', apple = false) =>
    render(RemoteSection, { props: { info: empty, linkKind, ca, apple, onForget: () => {} } }).body;
  it('certificate row: links with a CA, greyed without one or over the tunnel', () => {
    const h = withCa({ present: true, fingerprint: 'AB:CD:EF:01:23:45:67:89:AA' }, 'direct');
    expect(h).toContain('href="/ca.crt"');
    expect(h).toContain('href="/ca.mobileconfig"');
    expect(h).toContain('needed once per device for the app to work offline');
    const a = withCa({ present: true, fingerprint: null }, 'direct', true);
    expect(a.indexOf('/ca.mobileconfig')).toBeLessThan(a.indexOf('/ca.crt'));
    const none = withCa({ present: false, fingerprint: null }, 'direct');
    expect(none).toContain('no local CA');
    expect(none).not.toContain('href="/ca.crt"');
    expect(withCa({ present: true, fingerprint: null }, 'remote')).not.toContain('href="/ca.crt"');
  });
  it('sign out everywhere is offered', () => {
    const h = render(RemoteSection, { props: { info: empty, onForget: () => {}, onSignOutAll: async () => '' } }).body;
    expect(h).toContain('Sign out everywhere');
  });
  const html = (info: RemoteInfo, linkKind: 'direct' | 'remote' = 'direct') =>
    render(RemoteSection, { props: { info, linkKind, now: 1_000_000, onForget: () => {} } }).body;
  it('nothing saved yet', () => {
    const h = html({ status: null, record: null, lastDial: null, remembered: null, note: '' });
    expect(h).toContain('not checked yet');
    expect(h).toContain('not saved in this browser');
    expect(h).not.toContain('Forget this');
    expect(h).toContain('not remembered');
    expect(h).not.toContain('cert-row'); // CA state unknown: no row
  });
  it('a saved record: age, public address, last dial, forget button', () => {
    const h = html(
      {
        status: { enabled: true, reason: null, checkedAt: 0 },
        record: {
          savedAt: 1_000_000 - 120_000,
          fingerprint: 'AB',
          candidates: [],
          publicAddresses: [{ addr: '203.0.113.7:61234', protocol: 'udp', source: 'stun' }],
          clockOffset: 0,
          clockSynchronized: true,
        },
        lastDial: { at: 1_000_000 - 5_000, ok: false, detail: 'The device did not answer.' },
        remembered: { expiresAt: Date.UTC(2027, 0, 2) },
        note: '',
      },
      'remote',
    );
    expect(h).toContain('data-testid="remote-enabled"');
    expect(h).toContain('saved in this browser 2 min ago');
    expect(h).toContain('203.0.113.7:61234 (udp, stun)');
    expect(h).toContain('failed: The device did not answer., 5 s ago');
    expect(h).toContain('reached from outside');
    expect(h).toContain('Forget saved address');
    // The rows are behind one closed line.
    expect(h).toMatch(/aria-expanded="false"[^>]*data-testid="remote-details"/);
    expect(h).toContain('remembered until');
  });
  it('off on the device, with the reason', () => {
    expect(html({ status: { enabled: false, reason: 'remote.enabled is false', checkedAt: 0 }, record: null, lastDial: null, remembered: null, note: '' })).toContain(
      'off: remote.enabled is false',
    );
  });
});
