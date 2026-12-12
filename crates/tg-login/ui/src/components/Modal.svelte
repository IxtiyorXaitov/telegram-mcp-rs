<script lang="ts">
  import type { Snippet } from 'svelte';
  import { fade, scale } from 'svelte/transition';
  import X from '@lucide/svelte/icons/x';
  import Button from './Button.svelte';

  interface Props {
    open: boolean;
    title: string;
    onclose: () => void;
    wide?: boolean;
    header?: Snippet;
    footer?: Snippet;
    children: Snippet;
  }

  let { open, title, onclose, wide = false, header, footer, children }: Props = $props();

  let dialog = $state<HTMLDivElement>();
  let previous: Element | null = null;

  $effect(() => {
    if (!open) return;
    previous = document.activeElement;
    const keydown = (e: KeyboardEvent) => {
      if (e.key === 'Escape') onclose();
      if (e.key === 'Tab' && dialog) {
        const items = dialog.querySelectorAll<HTMLElement>(
          'button:not(:disabled), input:not(:disabled), [tabindex]:not([tabindex="-1"])',
        );
        const first = items[0];
        const last = items[items.length - 1];
        if (e.shiftKey && document.activeElement === first) {
          e.preventDefault();
          last?.focus();
        } else if (!e.shiftKey && document.activeElement === last) {
          e.preventDefault();
          first?.focus();
        }
      }
    };
    document.addEventListener('keydown', keydown);
    queueMicrotask(() => dialog?.querySelector<HTMLElement>('.body input, .body button, .footer button')?.focus());
    return () => {
      document.removeEventListener('keydown', keydown);
      if (previous instanceof HTMLElement) previous.focus();
    };
  });
</script>

{#if open}
  <div class="backdrop" transition:fade={{ duration: 200 }} onclick={onclose} role="presentation"></div>
  <div class="wrap" role="presentation">
    <div
      class="modal"
      class:wide
      role="dialog"
      aria-modal="true"
      aria-label={title}
      bind:this={dialog}
      transition:scale={{ duration: 200, start: 0.94, opacity: 0 }}
    >
      <div class="header">
        <Button variant="text" round onclick={onclose} aria-label="Close">
          <X size={24} />
        </Button>
        <h2>{title}</h2>
      </div>
      {#if header}{@render header()}{/if}
      <div class="body">
        {@render children()}
      </div>
      {#if footer}
        <div class="footer">{@render footer()}</div>
      {/if}
    </div>
  </div>
{/if}

<style>
  .backdrop {
    position: fixed;
    inset: 0;
    z-index: var(--layer-modal);
    background: var(--color-overlay);
  }

  .wrap {
    position: fixed;
    inset: 0;
    z-index: var(--layer-modal);
    display: flex;
    align-items: center;
    justify-content: center;
    padding: 1rem;
    pointer-events: none;
  }

  .modal {
    display: flex;
    flex-direction: column;
    width: 100%;
    max-width: 26.25rem;
    max-height: min(42rem, calc(100vh - 2rem));
    border-radius: var(--radius-modal);
    background: var(--color-background);
    box-shadow: 0 0.25rem 1.5rem var(--color-shadow);
    pointer-events: auto;
  }

  .wide {
    max-width: 30rem;
  }

  .header {
    display: flex;
    flex-shrink: 0;
    align-items: center;
    gap: 1.25rem;
    padding: 0.5rem 1rem 0.5rem 0.75rem;
  }

  h2 {
    font-size: 1.25rem;
    font-weight: 500;
    overflow-wrap: break-word;
    min-width: 0;
  }

  .body {
    flex: 1;
    min-height: 0;
    overflow-y: auto;
    padding: 0 0.5rem 0.5rem;
  }

  .footer {
    display: flex;
    flex-shrink: 0;
    justify-content: flex-end;
    gap: 0.5rem;
    padding: 0.5rem 1rem 1rem;
  }
</style>
