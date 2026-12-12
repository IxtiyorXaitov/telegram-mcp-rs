<script lang="ts">
  import type { Snippet } from 'svelte';
  import { ripple } from '../lib/ripple';

  interface Props {
    title?: string;
    subtitle?: string;
    icon?: Snippet;
    leading?: Snippet;
    trailing?: Snippet;
    children?: Snippet;
    onclick?: () => void;
    role?: string;
    checked?: boolean;
    primary?: boolean;
    destructive?: boolean;
    disabled?: boolean;
    multiline?: boolean;
  }

  let {
    title = '',
    subtitle = '',
    icon,
    leading,
    trailing,
    children,
    onclick,
    role,
    checked,
    primary = false,
    destructive = false,
    disabled = false,
    multiline = false,
  }: Props = $props();
</script>

{#snippet body()}
  {#if icon}
    <span class="icon">{@render icon()}</span>
  {/if}
  {#if leading}
    <span class="leading">{@render leading()}</span>
  {/if}
  <span class="text" class:multiline>
    {#if children}
      {@render children()}
    {:else}
      <span class="title">{title}</span>
      {#if subtitle}<span class="subtitle">{subtitle}</span>{/if}
    {/if}
  </span>
  {#if trailing}
    <span class="trailing">{@render trailing()}</span>
  {/if}
{/snippet}

{#if onclick}
  <button
    type="button"
    class="list-item interactive"
    class:primary
    class:destructive
    class:has-leading={!!leading}
    {role}
    aria-checked={role ? checked : undefined}
    {disabled}
    {onclick}
    {@attach ripple()}
  >
    {@render body()}
  </button>
{:else}
  <div class="list-item" class:primary class:destructive class:has-leading={!!leading}>
    {@render body()}
  </div>
{/if}

<style>
  .list-item {
    display: flex;
    align-items: center;
    width: 100%;
    min-height: 3.5rem;
    padding: 0.5rem 1rem;
    border: 0;
    border-radius: var(--radius-default);
    background: transparent;
    color: var(--color-text);
    text-align: start;
    outline: none;
    -webkit-tap-highlight-color: transparent;
  }

  .has-leading {
    min-height: 4.5rem;
    padding-block: 0.5625rem;
    padding-inline-start: 0.75rem;
  }

  .interactive {
    cursor: pointer;
    transition: background-color 0.15s var(--ease);
  }

  .interactive:hover:not(:disabled) {
    background: var(--color-chat-hover);
  }

  .interactive:focus-visible {
    outline: 2px solid var(--color-primary);
    outline-offset: -2px;
  }

  .interactive:disabled {
    cursor: default;
    opacity: 0.5;
  }

  .icon {
    display: flex;
    flex-shrink: 0;
    margin-inline-end: 2rem;
    color: var(--color-text-secondary);
  }

  .icon :global(svg) {
    width: 1.5rem;
    height: 1.5rem;
  }

  .leading {
    display: flex;
    flex-shrink: 0;
    margin-inline-end: 0.75rem;
  }

  .text {
    display: flex;
    flex: 1;
    flex-direction: column;
    gap: 0.125rem;
    min-width: 0;
  }

  .title,
  .subtitle {
    overflow: hidden;
    white-space: nowrap;
    text-overflow: ellipsis;
  }

  .multiline .title,
  .multiline .subtitle {
    white-space: normal;
    overflow-wrap: anywhere;
  }

  .title {
    font-size: 1rem;
    line-height: 1.375rem;
  }

  .has-leading .title {
    font-weight: 500;
  }

  .subtitle {
    color: var(--color-text-secondary);
    font-size: 0.875rem;
    line-height: 1.125rem;
  }

  .primary,
  .primary .icon {
    color: var(--color-primary);
  }

  .destructive,
  .destructive .icon {
    color: var(--color-error);
  }

  .trailing {
    display: flex;
    flex-shrink: 0;
    align-items: center;
    margin-inline-start: 0.75rem;
  }
</style>
