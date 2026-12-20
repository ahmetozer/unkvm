<!--
  SPDX-License-Identifier: GPL-3.0-only
  SPDX-FileCopyrightText: 2026 Ahmet OZER
-->
<script lang="ts">
  import { login, setup } from '../lib/api';

  let { mode, done, note = '' }: { mode: 'login' | 'setup'; done: () => void; note?: string } = $props();

  let password = $state('');
  let repeat = $state('');
  let error = $state('');
  let busy = $state(false);
  const isSetup = $derived(mode === 'setup');

  async function submit(e: SubmitEvent) {
    e.preventDefault();
    error = '';
    if (isSetup) {
      if (password.length < 8) return void (error = 'Use at least 8 characters.');
      if (password !== repeat) return void (error = 'The two passwords differ.');
    }
    busy = true;
    const r = await (isSetup ? setup : login)(password);
    busy = false;
    if (r.ok) return done();
    error = r.retryAfter ? `Too many attempts. Try again in ${r.retryAfter} s.` : (r.error ?? 'Failed.');
    password = repeat = '';
  }
</script>

<main>
  <form onsubmit={submit} aria-labelledby="t">
    <div class="mark" aria-hidden="true"></div>
    <h1 id="t">{isSetup ? 'Set a password' : 'unkvm'}</h1>
    {#if note}<p class="hint" data-testid="auth-note">{note}</p>{/if}
    {#if isSetup}
      <p class="hint">First run. Choose the password that protects this device.</p>
    {/if}
    <label>
      <span>{isSetup ? 'New password' : 'Password'}</span>
      <!-- svelte-ignore a11y_autofocus -->
      <input
        type="password"
        bind:value={password}
        autocomplete={isSetup ? 'new-password' : 'current-password'}
        required
        minlength={isSetup ? 8 : undefined}
        autofocus
      />
    </label>
    {#if isSetup}
      <label>
        <span>Repeat password</span>
        <input type="password" bind:value={repeat} autocomplete="new-password" required minlength="8" />
      </label>
    {/if}
    <p class="error" role="alert">{error}</p>
    <button disabled={busy}>{busy ? 'Please wait' : isSetup ? 'Set password' : 'Log in'}</button>
  </form>
</main>

<style>
  main {
    min-height: 100%;
    display: grid;
    place-items: center;
    padding: calc(24px + var(--sat)) calc(20px + var(--sar)) calc(24px + var(--sab)) calc(20px + var(--sal));
  }
  form {
    width: min(100%, 360px);
    display: grid;
    gap: 14px;
    padding: 28px 24px 24px;
    background: var(--panel);
    border: 1px solid var(--line);
    border-radius: 16px;
    box-shadow: var(--shadow);
  }
  .mark {
    width: 28px;
    height: 20px;
    border: 2px solid var(--accent);
    border-radius: 4px;
    position: relative;
  }
  .mark::after {
    content: '';
    position: absolute;
    left: 50%;
    bottom: -7px;
    width: 12px;
    height: 2px;
    background: var(--accent);
    transform: translateX(-50%);
  }
  h1 { margin: 6px 0 0; font-size: 1.5rem; font-weight: 650; letter-spacing: -0.01em; }
  .hint { margin: -6px 0 0; color: var(--muted); font-size: 0.9rem; }
  label { display: grid; gap: 6px; }
  label span { font-size: 0.8rem; color: var(--muted); }
  input {
    width: 100%;
    min-height: 46px;
    padding: 0 14px;
    font-size: 16px; /* 16px stops iOS zooming into the field */
    background: var(--bg);
    border: 1px solid var(--line);
    border-radius: 10px;
  }
  input:focus { border-color: var(--accent); outline: none; box-shadow: 0 0 0 3px color-mix(in srgb, var(--accent) 25%, transparent); }
  .error { margin: 0; min-height: 1.3em; color: var(--danger); font-size: 0.9rem; }
  button {
    min-height: 48px;
    border: 0;
    border-radius: 10px;
    background: var(--accent);
    color: var(--accent-text);
    font-weight: 600;
    cursor: pointer;
  }
  button:disabled { opacity: 0.6; cursor: default; }
</style>
