<script lang="ts">
  import { fly, scale } from 'svelte/transition';
  import { flip } from 'svelte/animate';
  import Bookmark from '@lucide/svelte/icons/bookmark';
  import X from '@lucide/svelte/icons/x';
  import Modal from '../components/Modal.svelte';
  import Avatar from '../components/Avatar.svelte';
  import Check from '../components/Check.svelte';
  import ListItem from '../components/ListItem.svelte';
  import Button from '../components/Button.svelte';
  import Spinner from '../components/Spinner.svelte';
  import type { Chat } from '../lib/api';
  import { kindText } from '../lib/chats';

  interface Props {
    open: boolean;
    title: string;
    chats: Chat[] | null;
    error: string;
    chosen: number[];
    onclose: () => void;
    onsave: (ids: number[]) => void;
    onretry: () => void;
  }

  let { open, title, chats, error, chosen, onclose, onsave, onretry }: Props = $props();

  let picked = $state<number[]>([]);
  let query = $state('');
  let search = $state<HTMLInputElement>();

  $effect(() => {
    if (open) {
      picked = [...chosen];
      query = '';
    }
  });

  const byId = $derived(new Map((chats ?? []).map((c) => [c.id, c])));

  const shown = $derived.by(() => {
    const q = query.trim().toLowerCase().replace(/^@/, '');
    const list = chats ?? [];
    if (!q) return list;
    return list.filter(
      (c) => c.title.toLowerCase().includes(q) || (c.username ?? '').toLowerCase().includes(q),
    );
  });

  function toggle(id: number) {
    picked = picked.includes(id) ? picked.filter((p) => p !== id) : [...picked, id];
  }

  function keydown(e: KeyboardEvent) {
    if (e.key === 'Backspace' && !query && picked.length) picked = picked.slice(0, -1);
  }
</script>

<Modal {open} {title} {onclose} wide>
  {#snippet header()}
    <!-- svelte-ignore a11y_click_events_have_key_events -->
    <!-- svelte-ignore a11y_no_static_element_interactions -->
    <div class="picker-search" onclick={() => search?.focus()}>
      {#each picked as id (id)}
        {@const chat = byId.get(id)}
        <button
          type="button"
          class="chip"
          animate:flip={{ duration: 200 }}
          in:scale={{ duration: 180, start: 0.6 }}
          onclick={() => toggle(id)}
          aria-label="Remove {chat?.title ?? id}"
        >
          <span class="chip-avatar">
            {#if chat?.kind === 'saved'}
              <Avatar title="Saved Messages" size={2}>
                {#snippet icon()}<Bookmark />{/snippet}
              </Avatar>
            {:else}
              <Avatar title={chat?.title ?? String(id)} {id} size={2} />
            {/if}
            <span class="chip-x"><X size={18} /></span>
          </span>
          <span class="chip-name">{chat?.title ?? id}</span>
        </button>
      {/each}
      <input
        bind:this={search}
        bind:value={query}
        onkeydown={keydown}
        placeholder={picked.length ? '' : 'Search chats'}
        aria-label="Search chats"
        autocomplete="off"
        spellcheck="false"
      />
    </div>
  {/snippet}

  {#if error}
    <div class="empty">
      <p>{error}</p>
      <Button variant="tint" size="small" onclick={onretry}>Try again</Button>
    </div>
  {:else if chats === null}
    <div class="empty"><Spinner /></div>
  {:else if !shown.length}
    <div class="empty"><p>No chats match “{query}”.</p></div>
  {:else}
    <div class="list" role="listbox" aria-multiselectable="true" aria-label={title}>
      {#each shown as chat (chat.id)}
        <ListItem
          role="option"
          checked={picked.includes(chat.id)}
          onclick={() => toggle(chat.id)}
          title={chat.kind === 'saved' ? 'Saved Messages' : chat.title}
          subtitle={kindText(chat)}
        >
          {#snippet leading()}
            {#if chat.kind === 'saved'}
              <Avatar title="Saved Messages">
                {#snippet icon()}<Bookmark />{/snippet}
              </Avatar>
            {:else}
              <Avatar title={chat.title} id={chat.id} />
            {/if}
          {/snippet}
          {#snippet trailing()}
            <Check checked={picked.includes(chat.id)} />
          {/snippet}
        </ListItem>
      {/each}
    </div>
  {/if}

  {#snippet footer()}
    <Button variant="text" size="small" onclick={onclose}>Cancel</Button>
    <Button variant="text" size="small" onclick={() => onsave(picked)} disabled={!picked.length}>
      Save{picked.length ? ` (${picked.length})` : ''}
    </Button>
  {/snippet}
</Modal>

{#if open && picked.length}
  <span class="visually-hidden" aria-live="polite" in:fly={{ duration: 0 }}>
    {picked.length} chosen
  </span>
{/if}

<style>
  .picker-search {
    flex-shrink: 0;
    display: flex;
    flex-wrap: wrap;
    align-items: center;
    gap: 0.5rem;
    max-height: 9rem;
    margin: 0 1rem 0.5rem;
    padding: 0.375rem 0.25rem 0.75rem;
    overflow-y: auto;
    border-bottom: 1px solid var(--color-borders);
    cursor: text;
  }

  .picker-search input {
    flex: 1;
    min-width: 8rem;
    height: 2rem;
    padding: 0 0.25rem;
    border: 0;
    outline: none;
    background: transparent;
    font-size: 1rem;
  }

  .picker-search input::placeholder {
    color: var(--color-text-secondary);
  }

  .chip {
    display: inline-flex;
    align-items: center;
    gap: 0.5rem;
    max-width: 12rem;
    height: 2rem;
    padding: 0 0.75rem 0 0;
    border: 0;
    border-radius: 1rem;
    background: var(--color-chip);
    color: var(--color-text);
    font-size: 0.9375rem;
    cursor: pointer;
    transition: background-color 0.15s var(--ease);
  }

  .chip:hover {
    background: var(--color-error-tint);
  }

  .chip-avatar {
    position: relative;
    display: flex;
  }

  .chip-x {
    position: absolute;
    inset: 0;
    display: flex;
    align-items: center;
    justify-content: center;
    border-radius: 50%;
    background: var(--color-error);
    color: var(--color-white);
    opacity: 0;
    transform: rotate(-90deg);
    transition:
      opacity 0.15s var(--ease),
      transform 0.2s var(--ease);
  }

  .chip:hover .chip-x,
  .chip:focus-visible .chip-x {
    opacity: 1;
    transform: none;
  }

  .chip-name {
    overflow: hidden;
    white-space: nowrap;
    text-overflow: ellipsis;
  }

  .list {
    display: flex;
    flex-direction: column;
  }

  .empty {
    display: flex;
    flex-direction: column;
    align-items: center;
    justify-content: center;
    gap: 1rem;
    min-height: 12rem;
    padding: 1rem;
    color: var(--color-text-secondary);
    text-align: center;
  }
</style>
