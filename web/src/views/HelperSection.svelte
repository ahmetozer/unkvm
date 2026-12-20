<!--
  SPDX-License-Identifier: GPL-3.0-only
  SPDX-FileCopyrightText: 2026 Ahmet OZER
-->
<script lang="ts">
  // Settings > Helper: the USB helper the keyboard and mouse come from (docs/link.md). The
  // `helper` control message keeps it current; GET /api/link adds the helper's health.
  import { onMount } from 'svelte';
  import HelpTip from './HelpTip.svelte';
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
</script>

<HelpTip label="The USB helper">
  {#snippet head()}<span>The helper</span>{/snippet}
  The helper is a second unkvm whose USB port is the target's keyboard and mouse. If it is not connected, check that it runs and can reach this device (`unkvm doctor` on both).
</HelpTip>
<dl class="helper" data-testid="helper-rows">
  {#each rows as r (r.label)}
    <dt>{r.label}</dt>
    <dd class:warn={r.warn}>{r.value}</dd>
  {/each}
</dl>

<style>
  .helper { display: grid; grid-template-columns: max-content 1fr; gap: 4px 12px; margin: 0; font-size: 0.9rem; }
  dt { color: var(--muted); }
  dd { margin: 0; }
  .warn { color: var(--warn); }
</style>
