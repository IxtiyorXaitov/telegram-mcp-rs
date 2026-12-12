<script lang="ts" module>
  // Short notices at the bottom of the window, like the Telegram apps show after an action.
  let items = $state<{ id: number; text: string; error: boolean }[]>([]);
  let next = 0;

  export function toast(text: string, error = false) {
    const id = (next += 1);
    items.push({ id, text, error });
    setTimeout(() => {
      items = items.filter((t) => t.id !== id);
    }, 3200);
  }
</script>

<script lang="ts">
  import { fly } from 'svelte/transition';
</script>

<div class="toasts" role="status" aria-live="polite">
  {#each items as t (t.id)}
    <div class="toast" class:error={t.error} transition:fly={{ y: 16, duration: 200 }}>{t.text}</div>
  {/each}
</div>

<style>
  .toasts {
    position: fixed;
    inset-inline: 0;
    bottom: 1rem;
    z-index: 60;
    display: flex;
    flex-direction: column;
    align-items: center;
    gap: 0.5rem;
    padding: 0 1rem;
    pointer-events: none;
  }

  .toast {
    max-width: 26rem;
    padding: 0.75rem 1rem;
    border-radius: var(--radius-default);
    background: rgba(0, 0, 0, 0.82);
    color: #ffffff;
    font-size: 0.9375rem;
    box-shadow: 0 0.25rem 1rem rgba(0, 0, 0, 0.2);
    backdrop-filter: blur(10px);
  }

  .toast.error {
    background: color-mix(in srgb, var(--color-error) 92%, black);
  }
</style>
