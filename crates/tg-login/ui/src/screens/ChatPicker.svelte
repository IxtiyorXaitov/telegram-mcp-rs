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
    // The chat list loaded so far, newest first.
    chats: Chat[] | null;
    // More chats can be loaded.
    more: boolean;
    loadingMore: boolean;
    // Every chat seen so far, also through search, by id.
    known: Map<number, Chat>;
    error: string;
    chosen: number[];
    onclose: () => void;
    onsave: (ids: number[]) => void;
    onretry: () => void;
    onmore: () => void;
    // Searches all chats of the account on the server.
    onsearch: (query: string) => Promise<Chat[]>;
  }

  let {
    open,
    title,
    chats,
    more,
    loadingMore,
    known,
    error,
    chosen,
    onclose,
    onsave,
    onretry,
    onmore,
    onsearch,
  }: Props = $props();

  let picked = $state<number[]>([]);
  let query = $state('');
  let search = $state<HTMLInputElement>();
  // Server results for `resultsFor`; until they come, the loaded chats are filtered here.
  let results = $state<Chat[] | null>(null);
  let resultsFor = $state('');
  let searching = $state(false);
  let searchError = $state('');
  let searchTimer = 0;
  let searchRun = 0;

  $effect(() => {
    if (open) {
      picked = [...chosen];
      query = '';
    }
  });

  const q = $derived(query.trim());

  $effect(() => {
    const text = q;
    clearTimeout(searchTimer);
    searchError = '';
    if (!text) {
      results = null;
      searching = false;
      return;
    }
    searching = true;
    const run = ++searchRun;
    searchTimer = window.setTimeout(async () => {
      try {
        const found = await onsearch(text);
        if (run !== searchRun) return;
        results = found;
        resultsFor = text;
      } catch (err) {
        if (run === searchRun) searchError = (err as Error).message;
      } finally {
        if (run === searchRun) searching = false;
      }
    }, 300);
    return () => clearTimeout(searchTimer);
  });

  function localMatch(c: Chat, text: string): boolean {
    const t = text.toLowerCase().replace(/^@/, '');
    return (
      c.title.toLowerCase().includes(t) ||
      (c.username ?? '').toLowerCase().includes(t) ||
      String(c.id) === t
    );
  }

  const shown = $derived.by(() => {
    const list = chats ?? [];
    if (!q) return list;
    if (results && resultsFor === q) return results;
    return list.filter((c) => localMatch(c, q));
  });

  // Loads the next page when the end of the list scrolls into view.
  function whenVisible(node: HTMLElement) {
    const io = new IntersectionObserver((entries) => {
      if (entries.some((e) => e.isIntersecting)) onmore();
    });
    io.observe(node);
    return () => io.disconnect();
  }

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
        {@const chat = known.get(id)}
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
    <div class="empty">
      {#if searching}
        <Spinner />
      {:else}
        <p>{searchError || `No chats match “${query}”.`}</p>
      {/if}
    </div>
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
      {#if q}
        {#if searching}
          <div class="more"><Spinner size={1.75} /></div>
        {:else if searchError}
          <p class="note">{searchError}</p>
        {/if}
      {:else if more}
        <div {@attach whenVisible}>
          <ListItem
            primary
            disabled={loadingMore}
            onclick={onmore}
            title={loadingMore ? 'Loading more chats…' : 'Show more chats'}
          />
        </div>
      {/if}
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

  .more {
    display: flex;
    justify-content: center;
    padding: 1rem;
  }

  .note {
    padding: 0.75rem 1rem;
    color: var(--color-text-secondary);
    font-size: 0.875rem;
    text-align: center;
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
