<!--
  SPDX-License-Identifier: GPL-3.0-only
  SPDX-FileCopyrightText: 2026 Ahmet OZER
-->
<script lang="ts">
  // One AI pairing request (docs/mcp.md): who asks, from where, the code it was given, and what
  // to allow for how long. Approve or deny; the code works once.
  import { approvePairing, clientName, denyPairing, DURATIONS, durationText, SCOPES, type McpPending, type McpScope } from '../lib/mcp';
  import { request } from '../lib/link';

  let {
    pending,
    req = request,
    onDone = () => {},
  }: {
    pending: McpPending;
    req?: (input: string, init?: RequestInit) => Promise<Response>;
    /** After an answer (the caller refreshes its state). */
    onDone?: () => void;
  } = $props();

  let picked = $state<Record<McpScope, boolean>>({ view: true, control: true, media: false });
  let duration = $state<string>(String(DURATIONS[0].s));
  let busy = $state(false);
  let error = $state('');
  const chosen = $derived(SCOPES.map((s) => s.id).filter((id) => picked[id]));

  async function act(f: () => Promise<void>) {
    busy = true;
    error = '';
    try {
      await f();
      onDone();
    } catch (e) {
      error = (e as Error).message;
    }
    busy = false;
  }
  const approve = () => act(() => approvePairing(req, pending.code, chosen, duration === 'null' ? null : Number(duration)));
  const deny = () => act(() => denyPairing(req, pending.code));
</script>

<div class="req" role="group" aria-label="AI access request" data-testid="mcp-request">
  <p class="who">
    <strong>{clientName(pending.client)}</strong>{#if pending.client.version}<small> {pending.client.version}</small>{/if}
    asks for access{#if pending.peer}<small> from {pending.peer}</small>{/if}
  </p>
  <p class="code">Code <span data-testid="mcp-code">{pending.code}</span> <small>({durationText(pending.expires_in_s)} left)</small></p>
  <p class="hint">Approve only if the AI client shows the same code.</p>
  <fieldset>
    <legend>Allow</legend>
    {#each SCOPES as s (s.id)}
      <label><input type="checkbox" bind:checked={picked[s.id]} data-testid={`mcp-scope-${s.id}`} /> {s.title} <small>{s.detail}</small></label>
    {/each}
  </fieldset>
  <label class="dur">For
    <select bind:value={duration} data-testid="mcp-duration">
      {#each DURATIONS as d (d.text)}<option value={String(d.s)}>{d.text}</option>{/each}
    </select>
  </label>
  <div class="actions">
    <button type="button" class="text danger" disabled={busy} onclick={deny} data-testid="mcp-deny">Deny</button>
    <button type="button" class="text primary" disabled={busy || chosen.length === 0} onclick={approve} data-testid="mcp-approve">Approve</button>
  </div>
  {#if error}<p class="err" role="alert">{error}</p>{/if}
</div>

<style>
  .req { display: grid; gap: 6px; padding: 10px; border: 1px solid var(--accent); border-radius: 10px; background: var(--panel); color: var(--text); min-width: 0; }
  p { margin: 0; overflow-wrap: anywhere; }
  small { color: var(--muted); font-size: 0.75rem; }
  .code { font-size: 0.9rem; }
  .code span { font-family: var(--mono); font-size: 1.2rem; font-weight: 700; letter-spacing: 0.08em; }
  .hint { color: var(--muted); font-size: 0.8rem; }
  fieldset { border: 0; margin: 0; padding: 0; display: grid; gap: 4px; }
  legend { padding: 0; font-size: 0.8rem; color: var(--muted); }
  label { display: flex; gap: 6px; align-items: center; font-size: 0.9rem; flex-wrap: wrap; }
  input[type='checkbox'] { width: 18px; height: 18px; accent-color: var(--accent); }
  select { min-height: 36px; background: var(--panel-2); color: var(--text); border: 1px solid var(--line); border-radius: 8px; font: inherit; }
  .actions { display: flex; gap: 8px; justify-content: flex-end; flex-wrap: wrap; }
  button.text { min-height: 44px; padding: 0 14px; background: var(--panel-2); border: 1px solid var(--line); border-radius: 10px; color: var(--text); font: inherit; cursor: pointer; }
  button.primary { background: var(--accent); border-color: var(--accent); color: var(--accent-text); }
  button.danger { border-color: var(--danger); color: var(--danger); }
  button:disabled { opacity: 0.6; }
  .err { color: var(--danger); font-size: 0.85rem; }
</style>
