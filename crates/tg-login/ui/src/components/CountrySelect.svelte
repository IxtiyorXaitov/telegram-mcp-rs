<script lang="ts">
  import { fly } from 'svelte/transition';
  import ChevronDown from '@lucide/svelte/icons/chevron-down';
  import type { Country } from '../lib/api';
  import { flag } from '../lib/phone';
  import { ripple } from '../lib/ripple';

  // The country field of the phone page: type to filter, pick to fill in the calling code.
  let {
    countries,
    selected,
    onpick,
  }: { countries: Country[]; selected: Country | undefined; onpick: (c: Country) => void } = $props();

  let open = $state(false);
  let query = $state('');
  let active = $state(0);
  let field = $state<HTMLInputElement>();
  let list = $state<HTMLUListElement>();

  const shown = $derived.by(() => {
    const q = query.trim().toLowerCase().replace(/^\+/, '');
    if (!open || !q) return countries;
    return countries.filter(
      (c) => c.name.toLowerCase().includes(q) || c.codes.some((code) => code.code.startsWith(q)),
    );
  });

  const value = $derived(open ? query : (selected?.name ?? ''));

  function pick(c: Country) {
    onpick(c);
    open = false;
    query = '';
    field?.blur();
  }

  function keydown(e: KeyboardEvent) {
    if (!open && (e.key === 'ArrowDown' || e.key === 'Enter')) {
      open = true;
      e.preventDefault();
      return;
    }
    if (e.key === 'ArrowDown') active = Math.min(active + 1, shown.length - 1);
    else if (e.key === 'ArrowUp') active = Math.max(active - 1, 0);
    else if (e.key === 'Enter') {
      const c = shown[active];
      if (c) pick(c);
    } else if (e.key === 'Escape') {
      open = false;
      query = '';
      return;
    } else return;
    e.preventDefault();
    list?.children[active]?.scrollIntoView({ block: 'nearest' });
  }
</script>

<div class="country" class:open>
  <div class="input-group" class:touched={open || !!selected} class:focused={open}>
    <input
      bind:this={field}
      id="country"
      class="form-control"
      {value}
      oninput={(e) => {
        query = e.currentTarget.value;
        active = 0;
        open = true;
      }}
      onfocus={() => {
        open = true;
        query = '';
        active = 0;
      }}
      onblur={() => setTimeout(() => (open = false), 120)}
      onkeydown={keydown}
      role="combobox"
      aria-expanded={open}
      aria-controls="country-list"
      aria-autocomplete="list"
      autocomplete="off"
      spellcheck="false"
    />
    <label for="country">Country</label>
    <span class="chevron" aria-hidden="true"><ChevronDown size={20} /></span>
  </div>
  {#if open && shown.length}
    <ul
      id="country-list"
      class="menu"
      role="listbox"
      bind:this={list}
      transition:fly={{ y: -8, duration: 150 }}
    >
      {#each shown as c, i (c.iso2)}
        <li role="option" aria-selected={i === active}>
          <button
            type="button"
            class:active={i === active}
            tabindex="-1"
            onmousedown={(e) => e.preventDefault()}
            onclick={() => pick(c)}
            {@attach ripple()}
          >
            <span class="flag">{flag(c.iso2)}</span>
            <span class="name">{c.name}</span>
            <span class="code">+{c.codes[0]?.code}</span>
          </button>
        </li>
      {/each}
    </ul>
  {/if}
</div>

<style>
  .country {
    position: relative;
    margin-bottom: 1.25rem;
    text-align: start;
  }

  .input-group {
    position: relative;
  }

  .form-control {
    display: block;
    width: 100%;
    height: 3.375rem;
    padding: calc(0.75rem - 1px) 3rem calc(0.75rem - 1px) calc(1rem - 1px);
    border: 1px solid var(--color-borders-input);
    border-radius: var(--radius-default);
    background: var(--color-background);
    color: var(--color-text);
    font-size: 1rem;
    outline: none;
    cursor: pointer;
    caret-color: var(--color-primary);
    transition: border-color 0.15s var(--ease), box-shadow 0.15s var(--ease);
  }

  .form-control:hover,
  .focused .form-control {
    border-color: var(--color-primary);
  }

  .focused .form-control {
    box-shadow: inset 0 0 0 1px var(--color-primary);
    cursor: text;
  }

  label {
    position: absolute;
    inset-inline-start: 0.75rem;
    top: 1rem;
    padding: 0 0.25rem;
    background: var(--color-background);
    color: var(--color-text-secondary);
    line-height: 1.25rem;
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

  .chevron {
    position: absolute;
    inset-inline-end: 1rem;
    top: 1.0625rem;
    display: flex;
    color: var(--color-text-secondary);
    pointer-events: none;
    transition: transform 0.2s var(--ease);
  }

  .open .chevron {
    transform: rotate(180deg);
    color: var(--color-primary);
  }

  .menu {
    position: absolute;
    inset-inline: 0;
    top: calc(100% + 0.5rem);
    z-index: 10;
    max-height: 18.75rem;
    margin: 0;
    padding: 0.5rem 0;
    overflow-y: auto;
    list-style: none;
    border-radius: var(--radius-default);
    background: var(--color-background);
    box-shadow: 0 0.25rem 0.5rem 0.125rem var(--color-shadow);
  }

  .menu button {
    display: flex;
    align-items: center;
    gap: 1rem;
    width: 100%;
    min-height: 3.5rem;
    padding: 0 1rem;
    border: 0;
    background: transparent;
    color: var(--color-text);
    text-align: start;
    cursor: pointer;
  }

  .menu button:hover,
  .menu button.active {
    background: var(--color-chat-hover);
  }

  .flag {
    width: 1.5rem;
    font-size: 1.25rem;
    line-height: 1;
  }

  .name {
    flex: 1;
    min-width: 0;
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
  }

  .code {
    color: var(--color-text-secondary);
  }
</style>
