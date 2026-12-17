<script lang="ts">
  import { onMount } from 'svelte';
  import { slide } from 'svelte/transition';
  import AtSign from '@lucide/svelte/icons/at-sign';
  import Bookmark from '@lucide/svelte/icons/bookmark';
  import Check from '@lucide/svelte/icons/check';
  import ChevronDown from '@lucide/svelte/icons/chevron-down';
  import Copy from '@lucide/svelte/icons/copy';
  import Folder from '@lucide/svelte/icons/folder';
  import FolderLock from '@lucide/svelte/icons/folder-lock';
  import Moon from '@lucide/svelte/icons/moon';
  import Phone from '@lucide/svelte/icons/phone';
  import Plus from '@lucide/svelte/icons/plus';
  import RotateCw from '@lucide/svelte/icons/rotate-cw';
  import SlidersHorizontal from '@lucide/svelte/icons/sliders-horizontal';
  import Sun from '@lucide/svelte/icons/sun';
  import Terminal from '@lucide/svelte/icons/terminal';
  import Trash from '@lucide/svelte/icons/trash';
  import Unplug from '@lucide/svelte/icons/unplug';
  import X from '@lucide/svelte/icons/x';
  import Avatar from '../components/Avatar.svelte';
  import Button from '../components/Button.svelte';
  import Input from '../components/Input.svelte';
  import ListItem from '../components/ListItem.svelte';
  import Modal from '../components/Modal.svelte';
  import RadioMark from '../components/Check.svelte';
  import Spinner from '../components/Spinner.svelte';
  import { toast } from '../components/Toast.svelte';
  import ChatPicker from './ChatPicker.svelte';
  import {
    ApiError,
    get,
    post,
    type Access,
    type Account,
    type Chat,
    type Client,
    type State,
  } from '../lib/api';
  import { kindText } from '../lib/chats';
  import { newerVersion, type Update } from '../lib/update';
  import { theme, toggleTheme } from '../lib/theme.svelte';

  interface Props {
    info: State;
    onaddaccount: (label: string) => void;
    onrelogin: (label: string) => void;
    onfinish: () => void;
    onchanged: () => void;
  }

  let { info, onaddaccount, onrelogin, onfinish, onchanged }: Props = $props();

  const labels = $derived(info.accounts.map((a) => a.label));
  const main = $derived(labels.includes('') ? '' : (labels[0] ?? ''));

  // An account that could not be read keeps the error and its HTTP status: 502 means Telegram
  // or the keychain could not be reached, anything else that logging in again may help.
  let accounts = $state<Record<string, Account | { error: string; status: number }>>({});
  let access = $state<Access>({ mode: 'all', chats: [] });
  let chats = $state<Chat[] | null>(null);
  let moreChats = $state(false);
  let loadingMore = $state(false);
  // Every chat seen so far (pages and searches), so chosen chats keep their names.
  let known = $state(new Map<number, Chat>());
  let chatsError = $state('');
  let picker = $state(false);
  let clients = $state<Client[] | null>(null);
  let snippet = $state('');
  let showSnippet = $state(false);
  let connecting = $state('');
  let disconnecting = $state<Client | null>(null);
  let disconnectBusy = $state(false);
  let adding = $state(false);
  let newLabel = $state('');
  let removing = $state<string | null>(null);
  let removeBusy = $state(false);
  let removeFailed = $state<{ label: string; message: string } | null>(null);
  let advanced = $state(false);
  let update = $state<Update | null>(null);
  let folders = $state<string[]>([]);
  let addingFolder = $state(false);
  let folderPath = $state('');
  let folderError = $state('');
  let folderBusy = $state(false);
  let finishing = $state(false);

  $effect.pre(() => {
    access = { ...info.access, chats: [...info.access.chats] };
  });

  $effect.pre(() => {
    folders = [...info.folders];
  });

  const folderChoices = $derived(
    info.folder_suggestions.filter((s) => !folders.includes(s.path)),
  );

  const me = $derived(accounts[main]);
  const chatById = $derived(known);
  const chosenIds = $derived(access.chats.filter((c): c is number => typeof c === 'number'));
  // Entries such as @team or -100123:4 that were written by hand: the picker does not list
  // them, so they are kept as they are.
  const writtenEntries = $derived(access.chats.filter((c): c is string => typeof c === 'string'));

  async function loadAccount(label: string) {
    try {
      accounts[label] = await post<Account>('/account', { label });
    } catch (err) {
      accounts[label] = {
        error: (err as Error).message,
        status: err instanceof ApiError ? err.status : 0,
      };
    }
  }

  type ChatPage = { chats: Chat[]; more: boolean };

  function remember(list: Chat[]) {
    const next = new Map(known);
    for (const c of list) next.set(c.id, c);
    known = next;
  }

  async function loadChats() {
    chatsError = '';
    try {
      const page = await post<ChatPage>('/chats', { label: main, offset: 0 });
      chats = page.chats;
      moreChats = page.more;
      remember(page.chats);
    } catch (err) {
      chatsError = (err as Error).message;
    }
  }

  async function loadMoreChats() {
    if (loadingMore || !moreChats || chats === null) return;
    loadingMore = true;
    try {
      const page = await post<ChatPage>('/chats', { label: main, offset: chats.length });
      const seen = new Set(chats.map((c) => c.id));
      chats = [...chats, ...page.chats.filter((c) => !seen.has(c.id))];
      moreChats = page.more;
      remember(page.chats);
    } catch (err) {
      toast((err as Error).message, true);
    } finally {
      loadingMore = false;
    }
  }

  async function searchChats(query: string): Promise<Chat[]> {
    const page = await post<ChatPage>('/chats', { label: main, query });
    remember(page.chats);
    return page.chats;
  }

  async function loadClients() {
    const res = await get<{ clients: Client[]; snippet: string }>('/clients');
    clients = res.clients;
    snippet = res.snippet;
  }

  onMount(() => {
    for (const label of labels) loadAccount(label);
    loadClients().catch((err) => toast((err as Error).message, true));
    if (access.mode !== 'all') loadChats();
    newerVersion().then((u) => (update = u));
  });

  async function saveAccess(mode: Access['mode'], ids: (number | string)[]) {
    const before = access;
    access = { mode, chats: ids };
    try {
      access = await post<Access>('/access', { mode, chats: ids });
      toast('Saved');
      onchanged();
    } catch (err) {
      access = before;
      toast((err as Error).message, true);
    }
  }

  function chooseMode(mode: Access['mode']) {
    if (mode === access.mode) return;
    if (mode === 'all') {
      saveAccess('all', []);
      return;
    }
    if (access.chats.length) {
      saveAccess(mode, access.chats);
    } else {
      access = { mode, chats: [] };
      openPicker();
    }
  }

  function openPicker() {
    picker = true;
    if (chats === null) loadChats();
  }

  function closePicker() {
    picker = false;
    if (access.mode !== 'all' && !access.chats.length) access = { ...info.access };
  }

  async function connect(client: Client) {
    connecting = client.id;
    try {
      const res = await post<{ message: string; client: Client }>(`/clients/${client.id}`);
      clients = (clients ?? []).map((c) => (c.id === client.id ? res.client : c));
      toast(res.message);
    } catch (err) {
      toast((err as Error).message, true);
    } finally {
      connecting = '';
    }
  }

  async function disconnect(client: Client) {
    disconnectBusy = true;
    try {
      const res = await post<{ message: string; client: Client }>(
        `/clients/${client.id}/disconnect`,
      );
      clients = (clients ?? []).map((c) => (c.id === client.id ? res.client : c));
      toast(res.message);
    } catch (err) {
      toast((err as Error).message, true);
    } finally {
      disconnectBusy = false;
      disconnecting = null;
    }
  }

  // Saves the folder list; returns the error message, if any.
  async function saveFolders(list: string[]): Promise<string> {
    folderBusy = true;
    try {
      folders = (await post<{ folders: string[] }>('/folders', { folders: list })).folders;
      toast('Saved. Restart your AI apps to use it.');
      onchanged();
      return '';
    } catch (err) {
      return (err as Error).message;
    } finally {
      folderBusy = false;
    }
  }

  async function addFolder(path: string) {
    folderError = await saveFolders([...folders, path]);
    if (!folderError) {
      addingFolder = false;
      folderPath = '';
    }
  }

  async function removeFolder(path: string) {
    const error = await saveFolders(folders.filter((f) => f !== path));
    if (error) toast(error, true);
  }

  async function copyText(text: string) {
    try {
      await navigator.clipboard.writeText(text);
      toast('Copied to clipboard');
    } catch {
      toast('Select the text and copy it.', true);
    }
  }

  async function copySnippet() {
    try {
      await navigator.clipboard.writeText(snippet);
      toast('Copied to clipboard');
    } catch {
      toast('Select the text and copy it.', true);
    }
  }

  async function removeAccount(label: string, local = false) {
    removeBusy = true;
    try {
      const res = await post<{ logged_out: boolean }>('/accounts/remove', { label, local });
      toast(
        res.logged_out
          ? 'Logged out and removed from this computer.'
          : 'The account was removed from this computer.',
      );
      onchanged();
    } catch (err) {
      // Nothing was deleted: offer to remove the session here without logging it out.
      if (!local) removeFailed = { label, message: (err as Error).message };
      else toast((err as Error).message, true);
    } finally {
      removeBusy = false;
      removing = null;
      if (local) removeFailed = null;
    }
  }

  function canLogInAgain(label: string): boolean {
    const a = accounts[label];
    return !!a && 'error' in a && a.status !== 502 && a.status !== 0;
  }

  const newName = $derived(newLabel.trim().toLowerCase().replace(/-/g, '_'));
  const newNameProblem = $derived(
    !newName
      ? ''
      : !/^[a-z0-9_]+$/.test(newName)
        ? 'Only letters, digits and _'
        : newName === 'default'
          ? 'Reserved for the main account'
          : labels.includes(newName)
            ? 'Already saved'
            : '',
  );

  function addAccount() {
    if (!newName || newNameProblem) return;
    adding = false;
    onaddaccount(newName);
    newLabel = '';
  }

  async function finish() {
    finishing = true;
    try {
      await post('/finish');
      onfinish();
    } catch (err) {
      toast((err as Error).message, true);
      finishing = false;
    }
  }

  const accessText = {
    all: 'The assistant can read and write in every chat of this account.',
    allow: 'The assistant sees only the chats below. Everything else stays hidden from it.',
    block: 'The assistant sees every chat except the ones below.',
  };

  function clientSubtitle(c: Client): string {
    if (c.connected && !c.ours) return 'Uses another server named telegram';
    if (c.connected) return 'Connected';
    return c.detected ? 'Found on this computer' : 'Not found on this computer';
  }

  function accountName(label: string): string {
    const a = accounts[label];
    if (a && 'name' in a) return a.name || 'Telegram account';
    return label ? label : 'Main account';
  }
</script>

<div class="wallpaper" aria-hidden="true"></div>

<main class="column">
  <header class="topbar">
    <h1>telegram-mcp</h1>
    <Button
      variant="text"
      round
      onclick={toggleTheme}
      aria-label={theme.value === 'dark' ? 'Switch to day mode' : 'Switch to night mode'}
    >
      {#if theme.value === 'dark'}<Sun size={22} />{:else}<Moon size={22} />{/if}
    </Button>
  </header>

  <div class="scroll">
    {#if update}
      <section class="update" transition:slide={{ duration: 200 }} aria-live="polite">
        <p>
          <strong>A newer version is available: {update.version}</strong> (this one is {info.version}).
          To update, run this in a terminal, then open this page again:
        </p>
        <pre>{update.command}</pre>
        <div class="update-actions">
          <Button variant="tint" size="small" onclick={() => update && copyText(update.command)}>
            <Copy size={18} /> Copy
          </Button>
          {#if update.url}
            <a href={update.url} target="_blank" rel="noreferrer">What's new</a>
          {/if}
        </div>
      </section>
    {/if}
    <section class="profile">
      {#if me && 'name' in me}
        <Avatar title={me.name} id={me.id} size={7.5} />
        <h2>{me.name}</h2>
        <p class="status">logged in</p>
      {:else if me && 'error' in me}
        <Avatar title="?" size={7.5} />
        <h2>{main ? main : 'Main account'}</h2>
        <p class="status error">{me.error}</p>
        {#if canLogInAgain(main)}
          <div class="relogin">
            <Button variant="tint" size="small" onclick={() => onrelogin(main)}>
              <RotateCw size={18} /> Log in again
            </Button>
          </div>
        {/if}
      {:else}
        <div class="avatar-skeleton"></div>
        <div class="name-skeleton"></div>
        <p class="status">connecting…</p>
      {/if}
    </section>

    {#if me && 'name' in me}
      <section class="section info">
        {#if me.phone}
          <ListItem title={me.phone} subtitle="Phone">
            {#snippet icon()}<Phone />{/snippet}
          </ListItem>
        {/if}
        {#if me.username}
          <ListItem title="@{me.username}" subtitle="Username">
            {#snippet icon()}<AtSign />{/snippet}
          </ListItem>
        {/if}
      </section>
    {/if}

    <section class="section" aria-labelledby="access-title">
      <h3 class="section-title" id="access-title">Chats the assistant can use</h3>
      <div role="radiogroup" aria-labelledby="access-title">
        <ListItem
          role="radio"
          checked={access.mode === 'all'}
          onclick={() => chooseMode('all')}
          title="All chats"
          subtitle="Every chat on the account"
        >
          {#snippet icon()}<RadioMark radio checked={access.mode === 'all'} />{/snippet}
        </ListItem>
        <ListItem
          role="radio"
          checked={access.mode === 'allow'}
          onclick={() => chooseMode('allow')}
          title="Only chosen chats"
          subtitle="The safest choice"
        >
          {#snippet icon()}<RadioMark radio checked={access.mode === 'allow'} />{/snippet}
        </ListItem>
        <ListItem
          role="radio"
          checked={access.mode === 'block'}
          onclick={() => chooseMode('block')}
          title="All chats except chosen"
          subtitle="Hide a few private chats"
        >
          {#snippet icon()}<RadioMark radio checked={access.mode === 'block'} />{/snippet}
        </ListItem>
      </div>

      {#if access.mode !== 'all'}
        <div transition:slide={{ duration: 200 }}>
          <ListItem
            primary
            onclick={openPicker}
            title={access.chats.length ? 'Edit chats' : 'Add chats'}
          >
            {#snippet icon()}<Plus />{/snippet}
          </ListItem>
          {#each access.chats as id (id)}
            {@const chat = typeof id === 'number' ? chatById.get(id) : undefined}
            <ListItem
              title={chat ? (chat.kind === 'saved' ? 'Saved Messages' : chat.title) : String(id)}
              subtitle={chat ? kindText(chat) : chats === null && !chatsError ? 'loading…' : 'chat'}
            >
              {#snippet leading()}
                {#if chat?.kind === 'saved'}
                  <Avatar title="Saved Messages" size={2.625}>
                    {#snippet icon()}<Bookmark />{/snippet}
                  </Avatar>
                {:else}
                  <Avatar
                    title={chat?.title ?? String(id)}
                    id={typeof id === 'number' ? id : 0}
                    size={2.625}
                  />
                {/if}
              {/snippet}
              {#snippet trailing()}
                <Button
                  variant="text"
                  round
                  aria-label="Remove {chat?.title ?? id}"
                  onclick={() => {
                    const rest = access.chats.filter((c) => c !== id);
                    if (rest.length) saveAccess(access.mode, rest);
                    else saveAccess('all', []);
                  }}
                >
                  <X size={20} />
                </Button>
              {/snippet}
            </ListItem>
          {/each}
        </div>
      {/if}
      <p class="footnote">{accessText[access.mode]}</p>
    </section>

    <section class="section" aria-labelledby="folders-title">
      <h3 class="section-title" id="folders-title">Folders the assistant may read and save files in</h3>
      {#each folders as folder (folder)}
        <ListItem title={folder.split(/[\\/]/).filter(Boolean).pop() ?? folder} subtitle={folder}>
          {#snippet icon()}<Folder />{/snippet}
          {#snippet trailing()}
            <Button
              variant="text"
              round
              aria-label="Stop sharing {folder}"
              disabled={folderBusy}
              onclick={() => removeFolder(folder)}
            >
              <X size={20} />
            </Button>
          {/snippet}
        </ListItem>
      {/each}
      <ListItem
        primary
        onclick={() => {
          folderError = '';
          addingFolder = true;
        }}
        title="Add folder"
      >
        {#snippet icon()}<Plus />{/snippet}
      </ListItem>
      <p class="footnote">
        {folders.length
          ? 'The assistant can open files in these folders to send them, and saves downloads there. Nothing outside them.'
          : 'No folders yet, so the assistant cannot send or save files. Add one, such as Downloads.'}
        An app that shares its own folders with telegram-mcp, such as an open project, uses those
        instead.
      </p>
    </section>

    <section class="section" aria-labelledby="apps-title">
      <h3 class="section-title" id="apps-title">Connect your AI apps</h3>
      {#if !info.server.found}
        <p class="warning">
          The telegram-mcp program was not found next to this one ({info.server.path}). Keep both
          files in the same folder.
        </p>
      {/if}
      {#if clients === null}
        <div class="loading"><Spinner size={1.75} /></div>
      {:else}
        {#each clients as client (client.id)}
          <ListItem title={client.name} subtitle={clientSubtitle(client)}>
            {#snippet leading()}
              <Avatar title={client.name} id={client.name.length * 3 + client.id.length} size={2.625} />
            {/snippet}
            {#snippet trailing()}
              {#if client.connected && client.ours}
                <span class="connected" aria-label="Connected"><Check size={22} /></span>
                <Button
                  variant="text"
                  round
                  aria-label="Disconnect {client.name}"
                  title="Disconnect"
                  onclick={() => (disconnecting = client)}
                >
                  <Unplug size={20} />
                </Button>
              {:else if client.detected}
                <Button
                  variant="tint"
                  size="smaller"
                  loading={connecting === client.id}
                  disabled={!info.server.found || (!!connecting && connecting !== client.id)}
                  onclick={() => connect(client)}
                >
                  {client.connected ? 'Replace' : 'Connect'}
                </Button>
              {/if}
            {/snippet}
          </ListItem>
        {/each}
        <ListItem
          onclick={() => (showSnippet = !showSnippet)}
          title="Another app"
          subtitle="Copy the settings by hand"
        >
          {#snippet icon()}<Terminal />{/snippet}
        </ListItem>
        {#if showSnippet}
          <div class="snippet" transition:slide={{ duration: 200 }}>
            <pre>{snippet}</pre>
            <Button variant="tint" size="small" onclick={copySnippet}>
              <Copy size={18} /> Copy
            </Button>
          </div>
        {/if}
      {/if}
      <p class="footnote">
        Each app gets one entry named telegram that starts telegram-mcp; comments and other
        settings in its file stay as they are, and the file's first version is kept as a .bak
        copy. Your session stays on this computer.
      </p>
    </section>

    <section class="section" aria-labelledby="accounts-title">
      <h3 class="section-title" id="accounts-title">Accounts</h3>
      {#each labels as label (label)}
        {@const a = accounts[label]}
        <ListItem
          title={accountName(label)}
          subtitle={a && 'error' in a
            ? a.error
            : label
              ? `account name: ${label}`
              : 'main account'}
        >
          {#snippet leading()}
            <Avatar title={accountName(label)} id={a && 'id' in a ? a.id : 0} size={2.625} />
          {/snippet}
          {#snippet trailing()}
            {#if canLogInAgain(label)}
              <Button
                variant="text"
                round
                aria-label="Log in to {accountName(label)} again"
                title="Log in again"
                onclick={() => onrelogin(label)}
              >
                <RotateCw size={20} />
              </Button>
            {/if}
            <Button
              variant="text"
              round
              aria-label="Remove {accountName(label)} from this computer"
              onclick={() => (removing = label)}
            >
              <Trash size={20} />
            </Button>
          {/snippet}
        </ListItem>
      {/each}
      <ListItem primary onclick={() => (adding = true)} title="Add account">
        {#snippet icon()}<Plus />{/snippet}
      </ListItem>
    </section>

    <section class="section">
      <div class="finish">
        <Button onclick={finish} loading={finishing}>Finish setup</Button>
      </div>
    </section>

    <section class="section last">
      <ListItem onclick={() => (advanced = !advanced)} title="Advanced">
        {#snippet icon()}<SlidersHorizontal />{/snippet}
        {#snippet trailing()}
          <span class="chevron" class:open={advanced} aria-hidden="true"><ChevronDown size={20} /></span>
        {/snippet}
      </ListItem>
      {#if advanced}
        <div transition:slide={{ duration: 200 }}>
          {#if info.settings_file}
            <ListItem title="Settings file" subtitle={info.settings_file} multiline>
              {#snippet icon()}<FolderLock />{/snippet}
            </ListItem>
          {/if}
          <p class="footnote">
            {info.secrets === 'keychain'
              ? 'Your session is kept in the system keychain. The settings file holds only the other settings.'
              : 'Your session is kept in a private file that only you can read.'}
          </p>
          <p class="footnote">
            To remove telegram-mcp from this computer, run <code>telegram-mcp-login --uninstall</code>
            in a terminal. It takes telegram-mcp out of your AI apps and deletes its settings and
            keychain items, then lists what is left to delete by hand.
          </p>
        </div>
      {/if}
    </section>
  </div>
</main>

<ChatPicker
  open={picker}
  title={access.mode === 'block' ? 'Hidden chats' : 'Chosen chats'}
  {chats}
  more={moreChats}
  {loadingMore}
  {known}
  error={chatsError}
  chosen={chosenIds}
  onclose={closePicker}
  onretry={loadChats}
  onmore={loadMoreChats}
  onsearch={searchChats}
  onsave={(ids) => {
    picker = false;
    saveAccess(access.mode === 'all' ? 'allow' : access.mode, [...ids, ...writtenEntries]);
  }}
/>

<Modal open={adding} title="Add account" onclose={() => (adding = false)}>
  <form
    class="modal-form"
    onsubmit={(e) => {
      e.preventDefault();
      addAccount();
    }}
  >
    <p class="modal-text">
      Give the account a short name, such as work. The assistant uses it to tell your accounts
      apart. The name default is taken by the main account.
    </p>
    <Input
      label="Account name"
      bind:value={newLabel}
      error={newNameProblem}
      autocomplete="off"
      spellcheck="false"
    />
  </form>
  {#snippet footer()}
    <Button variant="text" size="small" onclick={() => (adding = false)}>Cancel</Button>
    <Button variant="text" size="small" disabled={!newName || !!newNameProblem} onclick={addAccount}>
      Next
    </Button>
  {/snippet}
</Modal>

<Modal open={addingFolder} title="Add folder" onclose={() => !folderBusy && (addingFolder = false)}>
  {#if folderChoices.length}
    <div class="folder-choices">
      {#each folderChoices as choice (choice.path)}
        <ListItem
          title={choice.name}
          subtitle={choice.path}
          disabled={folderBusy}
          onclick={() => addFolder(choice.path)}
        >
          {#snippet icon()}<Folder />{/snippet}
        </ListItem>
      {/each}
    </div>
  {/if}
  <form
    class="modal-form"
    onsubmit={(e) => {
      e.preventDefault();
      if (folderPath.trim()) addFolder(folderPath);
    }}
  >
    <p class="modal-text">
      {folderChoices.length ? 'Or type' : 'Type'} the full path of a folder on this computer, such as
      {info.os === 'windows' ? 'C:\\Users\\you\\Documents' : '~/Documents'}. Folders inside it are
      included.
    </p>
    <Input
      label="Folder path"
      bind:value={folderPath}
      error={folderError ? 'Folder path' : ''}
      autocomplete="off"
      spellcheck="false"
    />
    {#if folderError}
      <p class="folder-error" role="alert">{folderError}</p>
    {/if}
  </form>
  {#snippet footer()}
    <Button variant="text" size="small" disabled={folderBusy} onclick={() => (addingFolder = false)}>
      Cancel
    </Button>
    <Button
      variant="text"
      size="small"
      loading={folderBusy}
      disabled={!folderPath.trim()}
      onclick={() => addFolder(folderPath)}
    >
      Add
    </Button>
  {/snippet}
</Modal>

<Modal open={removing !== null} title="Remove account" onclose={() => !removeBusy && (removing = null)}>
  <p class="modal-text">
    Log out of {removing !== null ? accountName(removing) : ''} and remove it from this computer? Telegram
    ends this session and it is deleted here. The account itself stays as it is.
  </p>
  {#snippet footer()}
    <Button variant="text" size="small" disabled={removeBusy} onclick={() => (removing = null)}>
      Cancel
    </Button>
    <Button
      variant="danger-text"
      size="small"
      loading={removeBusy}
      onclick={() => removing !== null && removeAccount(removing)}
    >
      Remove
    </Button>
  {/snippet}
</Modal>

<Modal
  open={disconnecting !== null}
  title="Disconnect app"
  onclose={() => !disconnectBusy && (disconnecting = null)}
>
  <p class="modal-text">
    Remove telegram-mcp from {disconnecting?.name}? Only its telegram entry is removed; the app's
    other settings stay as they are. You can connect it again at any time.
  </p>
  {#snippet footer()}
    <Button
      variant="text"
      size="small"
      disabled={disconnectBusy}
      onclick={() => (disconnecting = null)}
    >
      Cancel
    </Button>
    <Button
      variant="danger-text"
      size="small"
      loading={disconnectBusy}
      onclick={() => disconnecting && disconnect(disconnecting)}
    >
      Disconnect
    </Button>
  {/snippet}
</Modal>

<Modal
  open={removeFailed !== null}
  title="Could not log out"
  onclose={() => !removeBusy && (removeFailed = null)}
>
  <p class="modal-text">{removeFailed?.message}</p>
  <p class="modal-text">
    Remove {removeFailed ? accountName(removeFailed.label) : ''} from this computer anyway? The session
    then stays active on Telegram until you end it in the Telegram app under Settings, Devices.
  </p>
  {#snippet footer()}
    <Button variant="text" size="small" disabled={removeBusy} onclick={() => (removeFailed = null)}>
      Cancel
    </Button>
    <Button
      variant="danger-text"
      size="small"
      loading={removeBusy}
      onclick={() => removeFailed && removeAccount(removeFailed.label, true)}
    >
      Remove anyway
    </Button>
  {/snippet}
</Modal>

<style>
  .wallpaper {
    position: fixed;
    inset: 0;
    z-index: -1;
    background:
      radial-gradient(circle at 15% 20%, var(--wallpaper-1) 0, transparent 55%),
      radial-gradient(circle at 85% 15%, var(--wallpaper-3) 0, transparent 50%),
      radial-gradient(circle at 80% 85%, var(--wallpaper-2) 0, transparent 55%),
      radial-gradient(circle at 20% 80%, var(--wallpaper-4) 0, transparent 55%),
      var(--wallpaper-2);
  }

  :global([data-theme='dark']) .wallpaper {
    opacity: 0.55;
    background-color: #000000;
  }

  .column {
    display: flex;
    flex-direction: column;
    max-width: 30rem;
    min-height: 100vh;
    margin: 0 auto;
    background: var(--color-background);
    box-shadow: 0 0 2rem var(--color-shadow);
  }

  .topbar {
    position: sticky;
    top: 0;
    z-index: 5;
    display: flex;
    align-items: center;
    justify-content: space-between;
    height: 3.5rem;
    padding: 0 0.5rem 0 1.25rem;
    background: var(--color-background);
  }

  .topbar h1 {
    font-size: 1.25rem;
    font-weight: 500;
  }

  .scroll {
    flex: 1;
  }

  .update {
    display: flex;
    flex-direction: column;
    gap: 0.75rem;
    margin: 0.5rem 1rem 0.75rem;
    padding: 0.875rem 1rem;
    border-radius: var(--radius-default);
    background: var(--color-primary-tint);
    font-size: 0.9375rem;
    line-height: 1.4;
  }

  .update strong {
    font-weight: 500;
  }

  .update-actions {
    display: flex;
    align-items: center;
    gap: 1rem;
  }

  .update a {
    color: var(--color-primary);
    font-size: 0.9375rem;
    text-decoration: none;
  }

  .update a:hover {
    text-decoration: underline;
  }

  .profile {
    display: flex;
    flex-direction: column;
    align-items: center;
    padding: 0.75rem 1rem 1.25rem;
    text-align: center;
  }

  .profile h2 {
    margin-top: 0.875rem;
    font-size: 1.25rem;
    font-weight: 500;
    overflow-wrap: break-word;
    min-width: 0;
    max-width: 100%;
  }

  .status {
    margin-top: 0.25rem;
    color: var(--color-primary);
    font-size: 0.875rem;
  }

  .status.error {
    color: var(--color-error);
  }

  .name-skeleton {
    width: 9rem;
    height: 1.25rem;
    margin-top: 1rem;
    border-radius: 0.625rem;
    background: var(--color-background-secondary);
  }

  .avatar-skeleton {
    width: 7.5rem;
    height: 7.5rem;
    border-radius: 50%;
    background: var(--color-background-secondary);
  }

  .section {
    padding: 0.5rem 0.5rem 0.75rem;
    border-top: 0.625rem solid var(--color-background-secondary);
  }

  .section.info {
    padding-top: 0.5rem;
  }

  .section-title {
    padding: 0.75rem 1rem 0.5rem;
    color: var(--color-primary);
    font-size: 0.9375rem;
    font-weight: 500;
  }

  .footnote {
    padding: 0.5rem 1rem 0.25rem;
    color: var(--color-text-secondary);
    font-size: 0.875rem;
    line-height: 1.35;
  }

  .warning {
    margin: 0 1rem 0.5rem;
    padding: 0.75rem 1rem;
    border-radius: var(--radius-default);
    background: var(--color-error-tint);
    color: var(--color-error);
    font-size: 0.875rem;
    overflow-wrap: anywhere;
  }

  .loading {
    display: flex;
    justify-content: center;
    padding: 1.5rem;
  }

  .connected {
    display: flex;
    padding-inline-end: 0.5rem;
    color: var(--color-green);
  }

  .snippet {
    display: flex;
    flex-direction: column;
    align-items: flex-start;
    gap: 0.75rem;
    margin: 0.25rem 1rem 0.5rem;
  }

  pre {
    width: 100%;
    margin: 0;
    padding: 0.875rem 1rem;
    overflow-x: auto;
    border-radius: var(--radius-default);
    background: var(--color-background-secondary);
    font-family: var(--font-mono);
    font-size: 0.8125rem;
    line-height: 1.5;
  }

  .finish {
    padding: 1rem 0.5rem 1.5rem;
  }

  .relogin {
    margin-top: 0.875rem;
  }

  .chevron {
    display: flex;
    padding-inline-end: 0.5rem;
    color: var(--color-text-secondary);
    transition: transform 0.2s ease;
  }

  .chevron.open {
    transform: rotate(180deg);
  }

  .section.last {
    padding-bottom: 0.5rem;
  }

  .folder-error {
    margin: -0.75rem 0 1rem;
    color: var(--color-error);
    font-size: 0.875rem;
    line-height: 1.35;
    overflow-wrap: anywhere;
  }

  .folder-choices {
    margin: 0 0 0.75rem;
  }

  .modal-form,
  .modal-text {
    padding: 0 0.75rem;
  }

  .modal-text {
    margin-bottom: 1.25rem;
    line-height: 1.4;
  }

  @media (min-width: 48rem) {
    .column {
      margin-block: 0;
    }
  }
</style>
