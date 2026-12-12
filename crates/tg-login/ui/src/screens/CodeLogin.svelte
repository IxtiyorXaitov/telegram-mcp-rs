<script lang="ts">
  import Pencil from '@lucide/svelte/icons/pencil';
  import MessageSquareMore from '@lucide/svelte/icons/message-square-more';
  import AuthPage from '../components/AuthPage.svelte';
  import Logo from '../components/Logo.svelte';
  import Input from '../components/Input.svelte';
  import Button from '../components/Button.svelte';
  import { post, type Step } from '../lib/api';

  let {
    phone,
    delivery,
    onstep,
    onedit,
  }: {
    phone: string;
    delivery: string;
    onstep: (s: Step) => void;
    onedit: () => void;
  } = $props();

  let code = $state('');
  let error = $state('');
  let busy = $state(false);

  const note = $derived(
    {
      app: 'We have sent you a message in Telegram with the code.',
      sms: 'We have sent you an SMS with the code.',
      call: 'We are calling you to dictate the code.',
      email: 'We have sent the code to your email address.',
    }[delivery] ?? 'Telegram has sent you a code.',
  );

  async function send() {
    if (busy || code.length < 5) return;
    busy = true;
    error = '';
    try {
      onstep(await post<Step>('/login/code', { value: code }));
    } catch (err) {
      error = (err as Error).message;
      busy = false;
    }
  }

  function input(e: Event & { currentTarget: HTMLInputElement }) {
    code = e.currentTarget.value.replace(/\D/g, '').slice(0, 6);
    e.currentTarget.value = code;
    error = '';
    if (code.length === 5 && (delivery === 'app' || delivery === 'sms')) send();
  }
</script>

<AuthPage>
  <Logo tint><MessageSquareMore /></Logo>
  <h1 class="phone">
    {phone}
    <button type="button" class="edit" onclick={onedit} aria-label="Change the phone number">
      <Pencil size={20} />
    </button>
  </h1>
  <p class="note">{note}</p>
  <form
    onsubmit={(e) => {
      e.preventDefault();
      send();
    }}
    novalidate
  >
    <Input
      label="Code"
      value={code}
      oninput={input}
      inputmode="numeric"
      autocomplete="one-time-code"
      maxlength={6}
      error={error}
      disabled={busy}
      autofocus
    />
    <div class="actions">
      {#if code.length >= 5}
        <Button type="submit" loading={busy}>Next</Button>
      {/if}
    </div>
  </form>
</AuthPage>

<style>
  .phone {
    display: inline-flex;
    align-items: center;
    gap: 0.5rem;
  }

  .edit {
    display: inline-flex;
    padding: 0.5rem;
    border: 0;
    border-radius: 50%;
    background: transparent;
    color: var(--color-text-secondary);
    cursor: pointer;
    transition: background-color 0.15s var(--ease), color 0.15s var(--ease);
  }

  .edit:hover {
    background: var(--color-chat-hover);
    color: var(--color-primary);
  }
</style>
