<script lang="ts">
  // The round check of the Telegram chat picker, or the ring of a radio row.
  let { checked = false, radio = false }: { checked?: boolean; radio?: boolean } = $props();
</script>

<span class="check" class:checked class:radio aria-hidden="true">
  {#if radio}
    <span class="dot"></span>
  {:else}
    <svg viewBox="0 0 24 24"><path d="M5.5 12.5l4 4 9-9" /></svg>
  {/if}
</span>

<style>
  .check {
    position: relative;
    display: inline-flex;
    flex-shrink: 0;
    align-items: center;
    justify-content: center;
    width: 1.375rem;
    height: 1.375rem;
    border: 2px solid var(--color-borders-input);
    border-radius: 50%;
    transition:
      border-color 0.2s var(--ease),
      background-color 0.2s var(--ease);
  }

  .checked {
    border-color: var(--color-primary);
    background: var(--color-primary);
  }

  .radio.checked {
    background: transparent;
  }

  svg {
    width: 1rem;
    height: 1rem;
    fill: none;
    stroke: var(--color-white);
    stroke-width: 2.6;
    stroke-linecap: round;
    stroke-linejoin: round;
    stroke-dasharray: 20;
    stroke-dashoffset: 20;
    transition: stroke-dashoffset 0.25s var(--ease-out) 0.05s;
  }

  .checked svg {
    stroke-dashoffset: 0;
  }

  .dot {
    width: 0.625rem;
    height: 0.625rem;
    border-radius: 50%;
    background: var(--color-primary);
    transform: scale(0);
    transition: transform 0.2s var(--ease-out);
  }

  .checked .dot {
    transform: scale(1);
  }
</style>
