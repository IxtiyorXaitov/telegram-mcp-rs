<script lang="ts">
  import type { Snippet } from 'svelte';

  // The mark at the top of the login pages: the app icon, or a round badge with a step's icon.
  let { size = 10, tint = false, children }: { size?: number; tint?: boolean; children?: Snippet } =
    $props();
</script>

{#if children}
  <div class="logo" class:tint style:--size="{size}rem" aria-hidden="true">
    {@render children()}
  </div>
{:else}
  <img class="icon" src="/logo.webp" alt="" width="160" height="160" style:--size="{size}rem" />
{/if}

<style>
  .logo {
    display: flex;
    align-items: center;
    justify-content: center;
    width: var(--size);
    height: var(--size);
    margin: 0 auto 1.75rem;
    border-radius: 50%;
    background: var(--color-primary);
    color: var(--color-white);
    transition: background-color 0.2s var(--ease);
  }

  .tint {
    background: var(--color-primary-tint);
    color: var(--color-primary);
  }

  .icon {
    display: block;
    width: var(--size);
    height: var(--size);
    margin: 0 auto 1.75rem;
    filter: drop-shadow(0 0.75rem 1.5rem rgba(34, 158, 217, 0.28));
  }

  .logo :global(.lucide) {
    width: 42%;
    height: 42%;
    stroke-width: 1.6;
  }
</style>
