<script lang="ts">
  import type { Snippet } from 'svelte';

  let {
    title,
    id = 0,
    size = 3.375,
    icon,
  }: { title: string; id?: number; size?: number; icon?: Snippet } = $props();

  // The seven peer colours, picked from the id the way the Telegram apps do.
  const color = $derived((Math.abs(Number(id)) % 7) + 1);

  const initials = $derived.by(() => {
    const words = title
      .replace(/[^\p{L}\p{N}\s]/gu, '')
      .trim()
      .split(/\s+/)
      .filter(Boolean);
    const first = [...(words[0] ?? '')][0] ?? '';
    const second = words.length > 1 ? ([...(words[words.length - 1] ?? '')][0] ?? '') : '';
    return (first + second).toUpperCase();
  });
</script>

<span
  class="avatar"
  style:--size="{size}rem"
  style:background="var(--peer-{icon ? 6 : color})"
  aria-hidden="true"
>
  {#if icon}
    {@render icon()}
  {:else}
    {initials}
  {/if}
</span>

<style>
  .avatar {
    display: inline-flex;
    flex-shrink: 0;
    align-items: center;
    justify-content: center;
    width: var(--size);
    height: var(--size);
    border-radius: 50%;
    color: var(--color-white);
    font-size: calc(var(--size) * 0.4);
    font-weight: 500;
    line-height: 1;
    user-select: none;
  }

  .avatar :global(svg) {
    width: 50%;
    height: 50%;
  }
</style>
