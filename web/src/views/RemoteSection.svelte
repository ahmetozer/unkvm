<!--
  SPDX-License-Identifier: GPL-3.0-only
  SPDX-FileCopyrightText: 2026 Ahmet OZER
-->
<script lang="ts">
  // Settings > Remote access: whether the device allows dial-ins, what this browser keeps to dial it
  // from outside (docs/remote.md), the last dial, and a way to forget it. Plus the certificate link.
  import HelpTip from './HelpTip.svelte';
  import type { RemoteInfo } from '../lib/remote/keeper';
  import type { LinkKind } from '../lib/link';
  import { ageText } from '../lib/remote/record';
  import { CGNAT_WARNING, enableExplanation, natView, TUNNEL_OFF_WARNING, type SettingsPatch, type SwitchState } from '../lib/remote/settings';

  let {
    info,
    linkKind = 'direct',
    now = Date.now(),
    onForget,
    onSignOutAll = null,
    ca = null,
    apple = false,
    sw = null,
    nat = null,
    onToggle = () => {},
    onConfirm = () => {},
    onCancel = () => {},
    onChange = () => {},
  }: {
    /** The run-time switch (`/api/remote/settings`); null: not loaded (no switch shown). */
    sw?: SwitchState | null;
    /** `GET /api/nat/status`, for the status block while on. */
    // eslint-disable-next-line @typescript-eslint/no-explicit-any
    nat?: Record<string, any> | null;
    onToggle?: () => void;
    onConfirm?: () => void;
    onCancel?: () => void;
    onChange?: (p: Omit<SettingsPatch, 'enabled'>) => void;
    info: RemoteInfo;
    linkKind?: LinkKind;
    now?: number;
    onForget: () => void;
    /** "Sign out everywhere"; resolves with the result in words. */
    onSignOutAll?: (() => Promise<string>) | null;
    /** `GET /api/tls`: whether the device has a local CA (null: unknown, the row is hidden). */
    ca?: { present: boolean; fingerprint: string | null } | null;
    /** iPhone or iPad: the configuration profile comes first. */
    apple?: boolean;
  } = $props();

  let confirmAll = $state(false);
  let allNote = $state('');
  async function signOutAll() {
    confirmAll = false;
    allNote = onSignOutAll ? await onSignOutAll() : '';
  }

  let confirm = $state(false);
  const rec = $derived(info.record);
  const st = $derived(sw?.settings ?? null);
  const nv = $derived(st ? natView(nat, st.portMapping) : null);
  const publicAddrs = $derived(rec ? rec.publicAddresses.map((p) => `${p.addr} (${p.protocol}, ${p.source})`) : []);
</script>

<div class="remote">
  {#if st}
    <div class="switch-row">
      <span id="remote-switch-label">Remote access</span>
      <button
        class="switch"
        role="switch"
        aria-checked={st.enabled}
        aria-labelledby="remote-switch-label"
        data-testid="remote-switch"
        disabled={sw?.busy || (!st.enabled && !st.available)}
        onclick={onToggle}
      ><span class="knob"></span></button>
      <span class="state" data-testid="remote-switch-state">{sw?.busy ? 'changing…' : st.enabled ? 'on' : 'off'}</span>
    </div>
    {#if !st.enabled && !st.available}
      <p class="hint" data-testid="remote-unavailable">Cannot be turned on: {st.unavailableReason ?? 'not available on this device'}.</p>
    {/if}
    {#if sw?.confirm === 'on'}
      <div class="confirm" data-testid="remote-confirm-on">
        <span>{enableExplanation(st)}</span>
        <button class="text" onclick={onConfirm}>Turn on</button>
        <button class="text" onclick={onCancel}>Cancel</button>
      </div>
    {:else if sw?.confirm === 'off'}
      <div class="confirm" data-testid="remote-confirm-off">
        <span>{TUNNEL_OFF_WARNING}</span>
        <button class="text" onclick={onConfirm}>Turn off</button>
        <button class="text" onclick={onCancel}>Cancel</button>
      </div>
    {/if}
    {#if sw?.error}<p class="err" role="alert" data-testid="remote-error">{sw.error}</p>{/if}
    {#if sw?.note}<p class="hint" role="status" data-testid="remote-persist">{sw.note}</p>{/if}
    {#if st.enabled && nv}
      <dl class="rows status" aria-label="Remote access status" data-testid="remote-status">
        <dt>Port mapping</dt><dd data-testid="remote-mapping">{nv.mapping}</dd>
        <dt>Public address</dt><dd data-testid="remote-stun">{st.stun === 'off' ? 'STUN off' : nv.publicAddress}</dd>
        <dt>Connected from outside</dt><dd data-testid="remote-tunnels">{st.tunnels === 1 ? '1 connection' : `${st.tunnels} connections`}</dd>
        <dt>This device</dt>
        <dd data-testid="remote-this-device">
          {rec ? 'address saved' : 'address not saved'}{info.remembered ? `, remembered${info.remembered.expiresAt ? ` until ${new Date(info.remembered.expiresAt).toLocaleDateString()}` : ''}` : ', login not remembered'}
        </dd>
      </dl>
      {#if nv.cgnat}<p class="warn" role="alert" data-testid="remote-cgnat">{CGNAT_WARNING}</p>{/if}
      <div class="opts">
        <label>Remember logins
          <select value={String(st.resumeDays)} disabled={sw?.busy} onchange={(e) => onChange({ resume_days: Number((e.currentTarget as HTMLSelectElement).value) })}>
            {#each [...new Set([0, 1, 7, 30, 90, 365, st.resumeDays])].sort((a, b) => a - b) as d (d)}
              <option value={String(d)}>{d === 0 ? 'never' : d === 1 ? '1 day' : `${d} days`}</option>
            {/each}
          </select>
        </label>
        <label>Port mapping
          <select value={st.portMapping} disabled={sw?.busy} onchange={(e) => onChange({ port_mapping: (e.currentTarget as HTMLSelectElement).value as 'auto' | 'off' })}>
            <option value="auto">automatic</option><option value="off">off</option>
          </select>
        </label>
        <label>STUN
          <select value={st.stun} disabled={sw?.busy} onchange={(e) => onChange({ stun: (e.currentTarget as HTMLSelectElement).value as 'auto' | 'off' })}>
            <option value="auto">automatic</option><option value="off">off</option>
          </select>
        </label>
      </div>
      {#if st.natAlwaysOn}<p class="hint">Port mapping and STUN also run while this is off, because [nat] enabled = true in the config file.</p>{/if}
    {/if}
  {/if}
  <HelpTip label="Reaching the device from outside">
    {#snippet head()}<span>Reaching the device from outside</span>{/snippet}
    Opening this page at home or over the VPN saves what it needs to reach the device from outside; after a
    change of the home internet address, do that once more. The password is asked for as usual; after a login
    the device remembers this browser, so a new remote connection logs in by itself until that expires or you log out.
  </HelpTip>
  <dl class="rows" aria-label="Remote access">
    <dt>This page</dt>
    <dd data-testid="remote-link">{linkKind === 'remote' ? 'reached from outside (remote access)' : 'reached directly (home network or VPN)'}</dd>
    <dt>On the device</dt>
    <dd data-testid="remote-enabled">
      {#if info.status === null}not checked yet
      {:else if info.status.enabled}remote access is on
      {:else}off{info.status.reason ? `: ${info.status.reason}` : ''}{/if}
    </dd>
    <dt>Saved address</dt>
    <dd data-testid="remote-saved">
      {#if rec}saved in this browser {ageText(now - rec.savedAt)} ago{:else}not saved in this browser{/if}
    </dd>
    {#if rec}
      <dt>Public address</dt>
      <dd data-testid="remote-public">{publicAddrs.length ? publicAddrs.join(', ') : 'none known yet: works on the home network and VPN only'}</dd>
      {#if rec.clockSynchronized === false}
        <dt>Device clock</dt><dd>not synchronised (the dial time is not checked)</dd>
      {/if}
    {/if}
    <dt>Login from outside</dt>
    <dd data-testid="remote-remembered">
      {#if info.remembered}remembered{info.remembered.expiresAt ? ` until ${new Date(info.remembered.expiresAt).toLocaleString()}` : ''}{:else}not remembered: the password is asked for on each new remote connection{/if}
    </dd>
    <dt>Last dial</dt>
    <dd data-testid="remote-last-dial">
      {#if info.lastDial}{info.lastDial.ok ? 'connected' : `failed: ${info.lastDial.detail}`}, {ageText(now - info.lastDial.at)} ago{:else}none{/if}
    </dd>
  </dl>
  {#if info.note}<p class="hint" role="status">{info.note}</p>{/if}
  {#if rec}
    {#if confirm}
      <div class="confirm">
        <span>Forget the saved address? Reaching the device from outside then needs a visit at home or over the VPN first.</span>
        <button class="text" onclick={() => { confirm = false; onForget(); }}>Forget</button>
        <button class="text" onclick={() => (confirm = false)}>Keep</button>
      </div>
    {:else}
      <button class="text" onclick={() => (confirm = true)}>Forget this device's saved address</button>
    {/if}
  {/if}
  {#if onSignOutAll}
    {#if confirmAll}
      <div class="confirm">
        <span>Every remembered login, in every browser, stops working until the device restarts; open sessions stay logged in. Changing the password is the permanent way.</span>
        <button class="text" onclick={signOutAll}>Sign out everywhere</button>
        <button class="text" onclick={() => (confirmAll = false)}>Cancel</button>
      </div>
    {:else}
      <button class="text" onclick={() => (confirmAll = true)}>Sign out everywhere…</button>
    {/if}
    {#if allNote}<p class="hint" role="status">{allNote}</p>{/if}
  {/if}
  {#if ca}
    {#if !ca.present}
      <p class="cert off" data-testid="cert-row">Install certificate: the device has no local CA yet (<code>unkvm tls init-ca</code>).</p>
    {:else if linkKind === 'remote'}
      <p class="cert off" data-testid="cert-row">Install certificate: open this page at home or over the VPN for it (needed once per device for the app to work offline).</p>
    {:else}
      <p class="cert" data-testid="cert-row">
        Install certificate:
        {#if apple}<a href="/ca.mobileconfig" download>profile for iPhone/iPad</a> or <a href="/ca.crt" download>certificate file</a>{:else}<a href="/ca.crt" download>certificate file</a> (iPhone/iPad: <a href="/ca.mobileconfig" download>profile</a>){/if}
        — needed once per device for the app to work offline.
        {#if ca.fingerprint}<span class="fp">CA fingerprint {ca.fingerprint.slice(0, 23)}…</span>{/if}
      </p>
    {/if}
  {/if}
</div>

<style>
  .remote { display: grid; gap: 10px; }
  .switch-row { display: flex; align-items: center; gap: 12px; min-height: 44px; }
  .switch-row > span:first-child { flex: 1; font-weight: 600; }
  .switch {
    position: relative;
    width: 52px;
    height: 32px;
    flex: none;
    padding: 0;
    border: 1px solid var(--line);
    border-radius: 16px;
    background: var(--panel-2);
    cursor: pointer;
  }
  .switch[aria-checked='true'] { background: var(--accent); }
  .switch:disabled { opacity: 0.5; cursor: default; }
  .knob { position: absolute; top: 3px; left: 3px; width: 24px; height: 24px; border-radius: 50%; background: var(--text); transition: left 0.15s; }
  .switch[aria-checked='true'] .knob { left: 23px; background: #fff; }
  .state { color: var(--muted); font-size: 0.85rem; min-width: 4.5em; }
  .err, .warn { margin: 0; color: var(--danger); font-size: 0.85rem; }
  .opts { display: grid; gap: 8px; }
  .opts label { display: flex; align-items: center; justify-content: space-between; gap: 12px; font-size: 0.85rem; }
  .opts select {
    min-height: 44px;
    padding: 0 8px;
    background: var(--panel-2);
    border: 1px solid var(--line);
    border-radius: 10px;
    color: var(--text);
    font-size: 16px; /* no zoom on focus in iOS */
  }
  dl.rows { display: grid; grid-template-columns: auto 1fr; gap: 4px 12px; margin: 0; }
  dt { color: var(--muted); font-size: 0.8rem; }
  dd { margin: 0; font: 0.85rem/1.4 var(--ui); overflow-wrap: anywhere; }
  .hint, .cert { margin: 0; color: var(--muted); font-size: 0.8rem; }
  .cert a { color: var(--accent); }
  .cert.off { opacity: 0.7; }
  .fp { display: block; }
  .confirm { display: grid; gap: 8px; font-size: 0.85rem; }
  button.text {
    min-height: 44px;
    padding: 0 12px;
    background: var(--panel-2);
    border: 1px solid var(--line);
    border-radius: 10px;
    color: var(--text);
    font: inherit;
    cursor: pointer;
  }
</style>
