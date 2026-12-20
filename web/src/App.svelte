<!--
  SPDX-License-Identifier: GPL-3.0-only
  SPDX-FileCopyrightText: 2026 Ahmet OZER
-->
<script lang="ts">
  import { onMount } from 'svelte';
  import { keepLoginFresh, probeSession, logout, type SessionState } from './lib/api';
  import { link, remoteKv, request, type LinkState } from './lib/link';
  import { keepRecordFresh, readInfo } from './lib/remote/keeper';
  import { obtainToken, revokeToken, tryResume } from './lib/remote/resume';
  import { offlineScreen } from './lib/linktext';
  import AuthForm from './views/AuthForm.svelte';
  import Main from './views/Main.svelte';
  import Latency from './views/Latency.svelte';

  let view = $state<SessionState | 'boot' | 'unreachable'>('boot');
  let ls = $state<LinkState>({ kind: 'checking', reason: null, detail: '', retryAt: null, tunnelEpoch: 0 });
  /** A new tunnel replaced one this page was logged in on: say why the password is asked again. */
  let relogin = $state(false);
  /** Why the remembered login did not work on this tunnel (shown on the password form). */
  let resumeNote = $state('');
  let now = $state(Date.now());
  const latencyTest = new URLSearchParams(location.search).get('test') === 'latency';
  const l = link();
  const kv = remoteKv();

  /** Asks the device who we are, over whichever way it is reached now. */
  async function boot() {
    const s = await probeSession();
    if (s === 'unreachable') {
      view = s;
      if (ls.kind === 'direct') l.recheck();
      return;
    }
    // Keep the address bar honest: /login only while logged out.
    if (s === 'ok' && location.pathname === '/login') history.replaceState(null, '', '/');
    if (s === 'login' && location.pathname !== '/login') history.replaceState(null, '', '/login');
    view = s;
  }

  /** A new tunnel has no login: try the remembered one first, the password form only if that fails. */
  async function resumeThenBoot() {
    resumeNote = '';
    const r = await tryResume(kv, request);
    if (r?.ok) relogin = false;
    else if (r?.why === 'clock') resumeNote = "The device's clock is not set yet, so it cannot check the remembered login. Enter the password.";
    else if (r && (r.why === 'expired' || r.why === 'invalid' || r.why === 'revoked')) resumeNote = 'The remembered login has expired or was revoked. Enter the password.';
    else if (r?.why === 'rate_limited') resumeNote = `Too many failed attempts from this address; the remembered login is kept. Enter the password${r.retryAfter ? ` in ${r.retryAfter} s` : ' later'}.`;
    void readInfo(kv);
    await boot();
  }

  onMount(() => {
    void readInfo(kv);
    const off = l.state.subscribe((s) => {
      const prev = ls;
      ls = s;
      if (s.kind === 'unreachable') {
        view = 'unreachable';
      } else if (s.kind === 'connecting' && prev.kind === 'remote') {
        // the tunnel ended: its login ended with it (docs/remote.md, Login)
        if (view === 'ok') relogin = true;
        view = 'unreachable';
      } else if (s.kind === 'remote' && s.tunnelEpoch !== prev.tunnelEpoch) {
        void resumeThenBoot();
      } else if (s.kind === 'direct' && s.kind !== prev.kind) {
        void boot();
      }
    });
    l.start();
    const tick = setInterval(() => (now = Date.now()), 1000);
    return () => {
      off();
      clearInterval(tick);
    };
  });

  // While logged in, keep the session cookie sliding (the sockets alone cannot renew it).
  $effect(() => {
    if (view !== 'ok') return;
    return keepLoginFresh();
  });

  // While logged in, keep the endpoint record fresh (on the LAN/VPN that is what saves it).
  $effect(() => {
    if (view !== 'ok') return;
    return keepRecordFresh(kv, request);
  });

  function retry() {
    l.retryNow();
  }

  async function loggedIn() {
    relogin = false;
    resumeNote = '';
    // Remember this browser for later remote connections (stored next to the endpoint record).
    await obtainToken(kv, request);
    void readInfo(kv);
    if (l.tunnel) {
      // No navigation over the tunnel: a page load would end it (and its login).
      history.replaceState(null, '', latencyTest ? '/?test=latency' : '/');
      view = 'ok';
      return;
    }
    // Full navigation: the session cookie is fresh and nothing stale is kept.
    location.href = latencyTest ? '/?test=latency' : '/';
  }
  async function signOut() {
    await revokeToken(kv, request);
    void readInfo(kv);
    await logout();
    if (l.tunnel) {
      l.tunnel.control.forget();
      history.replaceState(null, '', '/login');
      view = 'login';
      return;
    }
    location.href = '/login';
  }
  function sessionLost() {
    if (l.tunnel || ls.kind !== 'direct') {
      void boot();
      return;
    }
    void probeSession().then((s) => {
      if (s === 'unreachable') {
        // left home with the page open: look again, and dial when home does not answer
        view = 'unreachable';
        l.recheck();
      } else location.href = '/login';
    });
  }

  const offline = $derived(offlineScreen(ls, now));
  const remoteNote = $derived(
    l.tunnel || ls.kind === 'remote'
      ? resumeNote
        ? resumeNote
        : relogin
        ? 'The remote connection was set up again. The device ends a login together with its connection, so enter the password again.'
        : 'Connected from outside through remote access.'
      : '',
  );
</script>

{#if view === 'unreachable' || (view === 'boot' && ls.kind === 'connecting')}
  <main class="offline" role="alert" aria-live="polite" data-testid="offline">
    <h1>{offline.title}</h1>
    {#each offline.lines as line}<p>{line}</p>{/each}
    {#if offline.retry}
      <button onclick={retry} disabled={offline.busy}>{offline.busy ? 'Trying...' : 'Retry'}</button>
    {/if}
  </main>
{:else if view === 'login'}
  <AuthForm mode="login" done={loggedIn} note={remoteNote} />
{:else if view === 'setup'}
  <AuthForm mode="setup" done={loggedIn} note={remoteNote} />
{:else if view === 'ok'}
  {#if latencyTest}
    <Latency {sessionLost} />
  {:else}
    <Main {signOut} {sessionLost} linkKind={ls.kind} />
  {/if}
{/if}

<style>
  .offline {
    min-height: 100dvh;
    display: flex;
    flex-direction: column;
    align-items: center;
    justify-content: center;
    gap: 12px;
    padding: 24px;
    text-align: center;
  }
  .offline h1 { margin: 0; font-size: 1.3rem; }
  .offline p { margin: 0; max-width: 32rem; color: var(--muted); }
  .offline button {
    min-height: 48px;
    min-width: 140px;
    border: 0;
    border-radius: 10px;
    background: var(--accent);
    color: var(--accent-text);
    font-weight: 600;
    cursor: pointer;
  }
  .offline button:disabled { opacity: 0.6; cursor: default; }
</style>
