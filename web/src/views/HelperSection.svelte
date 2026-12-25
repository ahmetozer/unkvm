<!--
  SPDX-License-Identifier: GPL-3.0-only
  SPDX-FileCopyrightText: 2026 Ahmet OZER
-->
<script lang="ts">
  // Settings > Helper: the USB helper the keyboard and mouse come from (docs/link.md). The
  // `helper` control message keeps it current; GET /api/link adds the helper's health.
  import { onMount } from 'svelte';
  import HelpTip from './HelpTip.svelte';
  import Fold from './Fold.svelte';
  import type { ControlState } from '../lib/control';
  import { helperRows, type HelperHealth } from '../lib/helper';
  import { request } from '../lib/link';

  let { control }: { control: ControlState } = $props();

  let health = $state<HelperHealth | null>(null);
  let now = $state(Date.now());
  onMount(() => {
    const poll = () =>
      request('/api/link', { credentials: 'same-origin', cache: 'no-store' })
        .then((r) => (r.ok ? r.json() : null))
        .then((v) => (health = v?.health ?? null))
        .catch(() => {});
    poll();
    const t = setInterval(() => {
      now = Date.now();
      poll();
    }, 5000);
    return () => clearInterval(t);
  });
  const rows = $derived(control.helper ? helperRows(control.helper, health, control.helperAt ? (now - control.helperAt) / 1000 : 0) : []);
  const stateRow = $derived(rows.find((r) => r.label === 'State') ?? null);
  const problems = $derived(rows.filter((r) => r.warn && r.label !== 'State'));
  // Behind "Details": everything that is not already in the open.
  const rest = $derived(rows.filter((r) => !r.warn && r.label !== 'State'));
  const version = $derived(rows.find((r) => r.label === 'Version')?.value ?? '');
</script>

<!-- The state and anything wrong in the open; the helper's own figures behind "Details". -->
<HelpTip label="The USB helper">
  {#snippet head()}<span>The helper</span>{/snippet}
  {#snippet value()}{#if stateRow}<span class="hstate" class:warn={stateRow.warn} data-testid="helper-state">{stateRow.value}</span>{/if}{/snippet}
  The helper is a second unkvm whose USB port is the target's keyboard and mouse. If it is not connected, check that it runs and can reach this device (`unkvm doctor` on both).
</HelpTip>
{#if problems.length}
  <dl class="helper" data-testid="helper-problems">
    {#each problems as r (r.label)}
      <dt>{r.label}</dt>
      <dd class="warn">{r.value}</dd>
    {/each}
  </dl>
{/if}
<Fold label="Details" summary={version} testid="helper-details">
  <dl class="figs" data-testid="helper-rows">
    {#each rest as r (r.label)}
      <dt>{r.label}</dt>
      <dd>{r.value}</dd>
    {/each}
  </dl>
</Fold>

<style>
  .helper { display: grid; grid-template-columns: max-content minmax(0, 1fr); gap: 3px 12px; margin: 0; font-size: 0.82rem; }
  dt { color: var(--muted); }
  dd { margin: 0; overflow-wrap: anywhere; }
  .hstate { color: var(--text); font-weight: 600; font-size: 0.85rem; }
  .warn { color: var(--warn); }
</style>
