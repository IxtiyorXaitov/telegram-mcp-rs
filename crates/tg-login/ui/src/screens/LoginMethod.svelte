<script lang="ts">
  import AuthPage from '../components/AuthPage.svelte';
  import Logo from '../components/Logo.svelte';
  import Button from '../components/Button.svelte';

  let {
    available,
    again = false,
    ondeveloper,
    onchoose,
    oncancel,
  }: {
    available: boolean;
    again?: boolean;
    ondeveloper: () => void;
    onchoose: (method: 'qr' | 'phone') => void;
    oncancel?: () => void;
  } = $props();
</script>

<AuthPage>
  <Logo />
  <h1>{again ? 'Log in again' : 'Choose login method'}</h1>
  <p class="note">
    {again
      ? 'The new session replaces the saved one. How would you like to log in to Telegram?'
      : 'How would you like to log in to Telegram?'}
  </p>
  <div class="methods">
    <div>
      <Button disabled={!available} onclick={() => onchoose('qr')}>Log in by QR code</Button>
      <p>Scan with the Telegram app on your phone.</p>
    </div>
    <div>
      <Button disabled={!available} variant="tint" onclick={() => onchoose('phone')}>Log in by phone number</Button>
      <p>Enter your number and the verification code Telegram sends you.</p>
    </div>
    <div>
      <Button variant="text" onclick={ondeveloper}>Developer mode</Button>
      <p>{available ? 'Use your own Telegram API ID and hash.' : 'This build needs an API ID and hash. Enter them here to enable login.'}</p>
    </div>
  </div>
  {#if oncancel}
    <div class="actions">
      <Button variant="text" onclick={oncancel}>Cancel</Button>
    </div>
  {/if}
</AuthPage>

<style>
  .methods {
    display: flex;
    flex-direction: column;
    gap: 1.5rem;
    margin-bottom: 1.5rem;
  }

  .methods p {
    margin-top: 0.625rem;
    color: var(--color-text-secondary);
    font-size: 0.9375rem;
    line-height: 1.4;
  }
</style>
