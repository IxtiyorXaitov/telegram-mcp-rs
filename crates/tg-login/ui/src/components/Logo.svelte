<script lang="ts">
  import type { Snippet } from 'svelte';

  // The round mark at the top of the login pages; holds the project mark or a step's icon.
  let { size = 10, tint = false, children }: { size?: number; tint?: boolean; children?: Snippet } =
    $props();
</script>

<div class="logo" class:tint style:--size="{size}rem" aria-hidden="true">
  {#if children}
    {@render children()}
  {:else}
    <svg viewBox="0 0 64 64"><path d="M19 23h26M32 23v22" /></svg>
  {/if}
</div>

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

  svg {
    width: 100%;
    height: 100%;
    fill: none;
    stroke: currentColor;
    stroke-width: 6;
    stroke-linecap: round;
  }

  .logo :global(.lucide) {
    width: 42%;
    height: 42%;
    stroke-width: 1.6;
  }
</style>
