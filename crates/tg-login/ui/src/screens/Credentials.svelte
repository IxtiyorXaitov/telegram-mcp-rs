<script lang="ts">
  import AuthPage from '../components/AuthPage.svelte';
  import Logo from '../components/Logo.svelte';
  import Input from '../components/Input.svelte';
  import Button from '../components/Button.svelte';
  import { post } from '../lib/api';

  let { ondone, onback }: { ondone: () => void; onback: () => void } = $props();

  let apiId = $state('');
  let apiHash = $state('');
  let error = $state('');
  let busy = $state(false);

  const ready = $derived(/^\d+$/.test(apiId.trim()) && apiHash.trim().length === 32);

  async function submit(e: SubmitEvent) {
    e.preventDefault();
    if (!ready || busy) return;
    busy = true;
    error = '';
    try {
      await post('/credentials', { api_id: apiId, api_hash: apiHash });
      await ondone();
    } catch (err) {
      error = (err as Error).message;
    } finally {
      busy = false;
    }
  }
</script>

<AuthPage>
  <Logo />
  <h1>Developer mode</h1>
  <p class="note">
    Enter the API ID and hash of your Telegram app. Create them at
    <a href="https://my.telegram.org/apps" target="_blank" rel="noreferrer">my.telegram.org</a>
    under API development tools.
  </p>
  <form onsubmit={submit} novalidate>
    <Input label="API ID" bind:value={apiId} inputmode="numeric" autocomplete="off" autofocus />
    <Input
      label="API hash"
      bind:value={apiHash}
      autocomplete="off"
      spellcheck="false"
      maxlength={32}
    />
    {#if error}<p class="form-error" role="alert">{error}</p>{/if}
    <div class="actions">
      {#if ready}
        <Button type="submit" loading={busy}>Next</Button>
      {/if}
      <Button variant="text" disabled={busy} onclick={onback}>Back</Button>
    </div>
  </form>
</AuthPage>
