<script lang="ts">
  import type { Snippet } from 'svelte';
  import type { HTMLInputAttributes } from 'svelte/elements';

  interface Props extends Omit<HTMLInputAttributes, 'value'> {
    label: string;
    value: string;
    error?: string;
    hint?: string;
    input?: HTMLInputElement;
    suffix?: Snippet;
  }

  let {
    label,
    value = $bindable(''),
    error = '',
    hint = '',
    input = $bindable(),
    suffix,
    id = `input-${Math.random().toString(36).slice(2, 9)}`,
    ...rest
  }: Props = $props();

  let focused = $state(false);
  const touched = $derived(focused || value !== '');
</script>

<div class="input-group" class:touched class:focused class:error={!!error} class:with-suffix={!!suffix}>
  <input
    {id}
    class="form-control"
    bind:value
    bind:this={input}
    onfocus={() => (focused = true)}
    onblur={() => (focused = false)}
    aria-invalid={!!error}
    aria-describedby={error || hint ? `${id}-note` : undefined}
    {...rest}
  />
  <label for={id}>{error || label}</label>
  {#if suffix}
    <span class="suffix">{@render suffix()}</span>
  {/if}
  {#if hint && !error}
    <p class="note" id="{id}-note">{hint}</p>
  {:else if error}
    <span class="visually-hidden" id="{id}-note">{error}</span>
  {/if}
</div>

<style>
  .input-group {
    position: relative;
    margin-bottom: 1.25rem;
    text-align: start;
  }

  .form-control {
    display: block;
    width: 100%;
    height: 3.375rem;
    padding: calc(0.75rem - 1px) calc(1rem - 1px);
    border: 1px solid var(--color-borders-input);
    border-radius: var(--radius-default);
    background: var(--color-background);
    color: var(--color-text);
    font-size: 1rem;
    line-height: 1.25rem;
    outline: none;
    caret-color: var(--color-primary);
    transition: border-color 0.15s var(--ease), box-shadow 0.15s var(--ease);
    -webkit-appearance: none;
    appearance: none;
  }

  .form-control:hover {
    border-color: var(--color-primary);
  }

  .focused .form-control {
    border-color: var(--color-primary);
    box-shadow: inset 0 0 0 1px var(--color-primary);
  }

  .form-control:focus-visible {
    outline: none;
  }

  .with-suffix .form-control {
    padding-inline-end: 3rem;
  }

  label {
    position: absolute;
    inset-inline-start: 0.75rem;
    top: 1rem;
    max-width: calc(100% - 1.5rem);
    padding: 0 0.25rem;
    overflow: hidden;
    background: var(--color-background);
    color: var(--color-text-secondary);
    font-size: 1rem;
    line-height: 1.25rem;
    white-space: nowrap;
    text-overflow: ellipsis;
    pointer-events: none;
    transform-origin: left center;
    transition:
      transform 0.15s var(--ease-out),
      color 0.15s var(--ease);
  }

  .touched label {
    transform: translate(0, -1.6875rem) scale(0.75);
  }

  .focused label {
    color: var(--color-primary);
  }

  .error .form-control,
  .error .form-control:hover {
    border-color: var(--color-error);
  }

  .error.focused .form-control {
    box-shadow: inset 0 0 0 1px var(--color-error);
  }

  .error label {
    color: var(--color-error);
  }

  .suffix {
    position: absolute;
    inset-inline-end: 0.375rem;
    top: 0.4375rem;
    display: flex;
  }

  .note {
    margin-top: 0.375rem;
    padding: 0 1rem;
    color: var(--color-text-secondary);
    font-size: 0.8125rem;
  }
</style>
