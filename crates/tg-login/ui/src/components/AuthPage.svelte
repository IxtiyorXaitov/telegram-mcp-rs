<script lang="ts">
  import type { Snippet } from 'svelte';
  import { fly } from 'svelte/transition';

  // The narrow centred column of the login pages.
  let { children }: { children: Snippet } = $props();
</script>

<main class="auth" in:fly={{ x: 24, duration: 300, opacity: 0 }}>
  <div class="column">
    {@render children()}
  </div>
</main>

<style>
  .auth {
    display: flex;
    justify-content: center;
    min-height: 100vh;
    padding: max(2rem, min(9vh, 6.5rem)) 1rem 2rem;
    text-align: center;
  }

  .column {
    width: 100%;
    max-width: 22.5rem;
  }

  .auth :global(h1) {
    margin-bottom: 0.75rem;
    font-size: 2rem;
    font-weight: 500;
    line-height: 1.25;
    overflow-wrap: break-word;
    min-width: 0;
  }

  .auth :global(.note) {
    margin-bottom: 2.75rem;
    color: var(--color-text-secondary);
    font-size: 1rem;
    line-height: 1.35;
  }

  .auth :global(.actions) {
    display: flex;
    flex-direction: column;
    gap: 0.75rem;
    margin-top: 0.25rem;
  }

  .auth :global(.form-error) {
    margin: -0.5rem 0 1rem;
    color: var(--color-error);
    font-size: 0.9375rem;
  }

  @media (max-width: 600px) {
    .auth :global(h1) {
      font-size: 1.5rem;
    }
  }
</style>
