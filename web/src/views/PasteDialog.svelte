<!--
  SPDX-License-Identifier: GPL-3.0-only
  SPDX-FileCopyrightText: 2026 Ahmet OZER
-->
<script lang="ts">
  // Fallback when the browser will not hand over the clipboard: paste into the box, then send.
  let { initial = '', onSend, onClose }: { initial?: string; onSend: (text: string) => void; onClose: () => void } = $props();
  // svelte-ignore state_referenced_locally
  let text = $state(initial);
  let box = $state<HTMLTextAreaElement>();
  $effect(() => box?.focus());
</script>

<div class="back" role="presentation" onpointerdown={onClose}>
  <div class="dlg" role="dialog" aria-modal="true" aria-label="Paste text to the target" tabindex="-1" onpointerdown={(e) => e.stopPropagation()}>
    <p>Text to type on the target (US keyboard layout):</p>
    <textarea bind:this={box} bind:value={text} rows="5" spellcheck="false" autocapitalize="off" autocomplete="off"></textarea>
    <div class="act">
      <button onclick={onClose}>Cancel</button>
      <button class="go" disabled={!text} onclick={() => onSend(text)}>Type it</button>
    </div>
  </div>
</div>

<style>
  .back { position: fixed; inset: 0; z-index: 20; display: grid; place-items: start center; padding: calc(16px + var(--sat)) 12px 12px; background: rgb(0 0 0 / 0.5); }
  .dlg { width: min(480px, 100%); padding: 14px; background: var(--panel); border: 1px solid var(--line); border-radius: 14px; box-shadow: var(--shadow); }
  p { margin: 0 0 8px; color: var(--muted); font-size: 0.9rem; }
  textarea { width: 100%; font: 16px var(--mono); padding: 8px; background: var(--bg); color: var(--text); border: 1px solid var(--line); border-radius: 8px; resize: vertical; }
  .act { display: flex; justify-content: flex-end; gap: 8px; margin-top: 10px; }
  button { min-width: 88px; height: 44px; border-radius: 10px; border: 1px solid var(--line); background: var(--panel-2); cursor: pointer; }
  button.go { background: var(--accent); color: var(--accent-text); border-color: var(--accent); }
  button:disabled { opacity: 0.5; cursor: default; }
</style>
