<script lang="ts">
  import Eye from '@lucide/svelte/icons/eye';
  import EyeOff from '@lucide/svelte/icons/eye-off';
  import Lock from '@lucide/svelte/icons/lock';
  import AuthPage from '../components/AuthPage.svelte';
  import Logo from '../components/Logo.svelte';
  import Input from '../components/Input.svelte';
  import Button from '../components/Button.svelte';
  import { post, type Step } from '../lib/api';

  let { hint, onstep }: { hint: string | null; onstep: (s: Step) => void } = $props();

  let password = $state('');
  let visible = $state(false);
  let error = $state('');
  let busy = $state(false);

  async function submit(e: SubmitEvent) {
    e.preventDefault();
    if (!password || busy) return;
    busy = true;
    error = '';
    try {
      const step = await post<Step>('/login/password', { value: password });
      password = '';
      onstep(step);
    } catch (err) {
      error = (err as Error).message;
    } finally {
      busy = false;
    }
  }
</script>

<AuthPage>
  <Logo tint><Lock /></Logo>
  <h1>Enter your password</h1>
  <p class="note">Your account is protected with an additional password.</p>
  <form onsubmit={submit} novalidate>
    <Input
      label={hint ? `Hint: ${hint}` : 'Password'}
      bind:value={password}
      type={visible ? 'text' : 'password'}
      autocomplete="current-password"
      {error}
      autofocus
    >
      {#snippet suffix()}
        <Button
          variant="text"
          round
          onclick={() => (visible = !visible)}
          aria-label={visible ? 'Hide the password' : 'Show the password'}
        >
          {#if visible}<EyeOff size={22} />{:else}<Eye size={22} />{/if}
        </Button>
      {/snippet}
    </Input>
    <div class="actions">
      {#if password}
        <Button type="submit" loading={busy}>Next</Button>
      {/if}
    </div>
  </form>
</AuthPage>
