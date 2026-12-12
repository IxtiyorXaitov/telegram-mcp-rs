<script lang="ts">
  import type { Snippet } from 'svelte';
  import type { HTMLButtonAttributes } from 'svelte/elements';
  import { ripple } from '../lib/ripple';
  import Spinner from './Spinner.svelte';

  interface Props extends HTMLButtonAttributes {
    variant?: 'primary' | 'text' | 'tint' | 'danger' | 'danger-text';
    size?: 'default' | 'small' | 'smaller';
    loading?: boolean;
    round?: boolean;
    children: Snippet;
  }

  let {
    variant = 'primary',
    size = 'default',
    loading = false,
    round = false,
    type = 'button',
    disabled,
    children,
    ...rest
  }: Props = $props();
</script>

<button
  {type}
  class="button {variant} {size}"
  class:round
  class:loading
  disabled={disabled || loading}
  aria-busy={loading}
  {@attach ripple(variant === 'primary' || variant === 'danger')}
  {...rest}
>
  <span class="content">{@render children()}</span>
  {#if loading}
    <span class="spinner"><Spinner size={1.75} light={variant === 'primary'} /></span>
  {/if}
</button>

<style>
  .button {
    position: relative;
    display: inline-flex;
    align-items: center;
    justify-content: center;
    gap: 0.5rem;
    width: 100%;
    height: 3.5rem;
    padding: 0.625rem 1rem;
    border: 0;
    border-radius: var(--radius-default);
    background: var(--color-primary);
    color: var(--color-white);
    font-size: 1rem;
    font-weight: 500;
    line-height: 1.2;
    cursor: pointer;
    outline: none;
    white-space: nowrap;
    transition:
      background-color 0.15s var(--ease),
      color 0.15s var(--ease),
      opacity 0.15s var(--ease);
    -webkit-tap-highlight-color: transparent;
  }

  .button:focus-visible {
    outline: 2px solid var(--color-primary);
    outline-offset: 2px;
  }

  .primary:hover:not(:disabled) {
    background: var(--color-primary-shade);
  }

  .text {
    background: transparent;
    color: var(--color-primary);
  }

  .text:hover:not(:disabled) {
    background: var(--color-primary-tint);
  }

  .tint {
    background: var(--color-primary-tint);
    color: var(--color-primary);
  }

  .tint:hover:not(:disabled) {
    background: color-mix(in srgb, var(--color-primary) 16%, transparent);
  }

  .danger {
    background: var(--color-error);
  }

  .danger-text {
    background: transparent;
    color: var(--color-error);
  }

  .danger-text:hover:not(:disabled) {
    background: var(--color-error-tint);
  }

  .small {
    width: auto;
    height: 2.5rem;
    padding: 0 1rem;
    border-radius: var(--radius-small);
    font-size: 0.9375rem;
  }

  .smaller {
    width: auto;
    height: 1.875rem;
    padding: 0 0.875rem;
    border-radius: 1rem;
    font-size: 0.875rem;
  }

  .round {
    width: 2.5rem;
    height: 2.5rem;
    padding: 0;
    border-radius: 50%;
    color: var(--color-text-secondary);
  }

  .round.text:hover:not(:disabled) {
    background: var(--color-chat-hover);
  }

  .button:disabled {
    cursor: default;
  }

  .button:disabled:not(.loading) {
    opacity: 0.5;
  }

  .content {
    display: inline-flex;
    align-items: center;
    gap: 0.5rem;
    transition: opacity 0.15s var(--ease);
  }

  .loading .content {
    opacity: 0;
  }

  .spinner {
    position: absolute;
    inset: 0;
    display: flex;
    align-items: center;
    justify-content: center;
  }
</style>
