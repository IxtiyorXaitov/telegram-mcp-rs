<script lang="ts">
  import KeyRound from '@lucide/svelte/icons/key-round';
  import AuthPage from '../components/AuthPage.svelte';
  import Logo from '../components/Logo.svelte';
  import Button from '../components/Button.svelte';
  import Spinner from '../components/Spinner.svelte';

  // Shown while the saved secrets are read from the system keychain, which on macOS asks the
  // user first after an update, and when that read failed.
  let {
    error,
    mac,
    onretry,
    oncontinue,
  }: {
    error: string | null;
    mac: boolean;
    onretry: () => void;
    oncontinue: () => void;
  } = $props();

  const store = $derived(mac ? 'macOS' : 'The system');
</script>

<AuthPage>
  <Logo tint><KeyRound /></Logo>
  {#if error === null}
    <h1>Reading your saved settings</h1>
    <p class="note">
      {#if mac}
        macOS may ask whether telegram-mcp may use its keychain items. Choose
        <strong>Always Allow</strong>. It asks once after each update, and can ask for each saved
        item.
      {:else}
        The saved session is being read from the system credential store.
      {/if}
    </p>
    <div class="waiting"><Spinner /></div>
  {:else}
    <h1>The keychain was not read</h1>
    <p class="note">
      {store} did not let telegram-mcp read your saved session and API hash. Until it does, AI apps
      show your Telegram accounts as not connected.
      {#if mac}
        Choose Try again, then <strong>Always Allow</strong> when macOS asks.
      {/if}
    </p>
    <p class="reason">{error}</p>
    <div class="actions">
      <Button onclick={onretry}>Try again</Button>
      <Button variant="text" onclick={oncontinue}>Continue without them</Button>
    </div>
  {/if}
</AuthPage>

<style>
  .waiting {
    display: flex;
    justify-content: center;
  }

  .reason {
    margin: -2rem 0 2rem;
    color: var(--color-text-secondary);
    font-size: 0.875rem;
    overflow-wrap: anywhere;
  }
</style>
