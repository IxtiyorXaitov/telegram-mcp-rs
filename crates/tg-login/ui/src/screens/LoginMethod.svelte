<script lang="ts">
  import AuthPage from '../components/AuthPage.svelte';
  import Logo from '../components/Logo.svelte';
  import Button from '../components/Button.svelte';

  let {
    onchoose,
    oncancel,
  }: {
    onchoose: (method: 'qr' | 'phone') => void;
    oncancel?: () => void;
  } = $props();
</script>

<AuthPage>
  <Logo />
  <h1>Choose login method</h1>
  <p class="note">How would you like to log in to Telegram?</p>
  <div class="methods">
    <div>
      <Button onclick={() => onchoose('qr')}>Log in by QR code</Button>
      <p>Scan with the Telegram app on your phone.</p>
    </div>
    <div>
      <Button variant="tint" onclick={() => onchoose('phone')}>Log in by phone number</Button>
      <p>Enter your number and the verification code Telegram sends you.</p>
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
