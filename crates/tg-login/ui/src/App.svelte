<script lang="ts">
  import { onMount } from 'svelte';
  import Spinner from './components/Spinner.svelte';
  import Toast, { toast } from './components/Toast.svelte';
  import AuthPage from './components/AuthPage.svelte';
  import Logo from './components/Logo.svelte';
  import Button from './components/Button.svelte';
  import Credentials from './screens/Credentials.svelte';
  import LoginMethod from './screens/LoginMethod.svelte';
  import QrLogin from './screens/QrLogin.svelte';
  import PhoneLogin from './screens/PhoneLogin.svelte';
  import CodeLogin from './screens/CodeLogin.svelte';
  import PasswordLogin from './screens/PasswordLogin.svelte';
  import Setup from './screens/Setup.svelte';
  import Finished from './screens/Finished.svelte';
  import { get, hasToken, post, type State, type Step } from './lib/api';

  type Screen =
    | { name: 'loading' }
    | { name: 'broken'; message: string }
    | { name: 'credentials'; label: string; method: 'qr' | 'phone' }
    | { name: 'method'; label: string }
    | { name: 'login'; label: string }
    | { name: 'setup' }
    | { name: 'finished' };

  let screen = $state<Screen>({ name: 'loading' });
  let info = $state<State | null>(null);
  let step = $state<Step>({ step: 'connecting' });
  let editPhone = $state('');
  let polling = 0;

  async function refresh() {
    info = await get<State>('/state');
    return info;
  }

  async function boot() {
    if (!hasToken) {
      screen = {
        name: 'broken',
        message: 'Open the address printed in the terminal by telegram-mcp-login --web.',
      };
      return;
    }
    try {
      const s = await refresh();
      if (s.login && s.login.step !== 'failed' && s.login.step !== 'done') {
        screen = { name: 'login', label: '' };
        setStep(s.login);
      } else if (s.accounts.length) {
        screen = { name: 'setup' };
      } else {
        chooseMethod('');
      }
    } catch (err) {
      screen = { name: 'broken', message: (err as Error).message };
    }
  }

  onMount(() => {
    boot();
    return () => clearTimeout(polling);
  });

  function chooseMethod(label: string) {
    clearTimeout(polling);
    editPhone = '';
    screen = { name: 'method', label };
  }

  function selectMethod(label: string, method: 'qr' | 'phone') {
    if (info?.credentials) {
      startLogin(label, method);
    } else {
      screen = { name: 'credentials', label, method };
    }
  }

  async function startLogin(label: string, method: 'qr' | 'phone') {
    clearTimeout(polling);
    screen = { name: 'login', label };
    step = { step: 'connecting' };
    try {
      setStep(await post<Step>('/login/start', { label, method }));
    } catch (err) {
      setStep({ step: 'failed', message: (err as Error).message });
    }
  }

  function setStep(next: Step) {
    step = next;
    clearTimeout(polling);
    if (next.step === 'connecting' || next.step === 'qr') {
      polling = window.setTimeout(poll, 1000);
    } else if (next.step === 'done') {
      loggedIn(next.account.name);
    }
  }

  async function poll() {
    if (screen.name !== 'login') return;
    try {
      const next = await get<Step | null>('/login');
      if (next) setStep(next);
    } catch (err) {
      setStep({ step: 'failed', message: (err as Error).message });
    }
  }

  async function loggedIn(name: string) {
    toast(`Logged in as ${name || 'your account'}`);
    await refresh();
    screen = { name: 'setup' };
  }

  async function cancelLogin() {
    clearTimeout(polling);
    await post('/login/cancel').catch(() => undefined);
    await refresh();
    screen = info?.accounts.length ? { name: 'setup' } : { name: 'method', label: '' };
  }

  const label = $derived(screen.name === 'login' || screen.name === 'method' ? screen.label : '');
  const canCancel = $derived(!!info?.accounts.length);
</script>

{#if screen.name === 'loading'}
  <div class="center"><Spinner size={2.5} /></div>
{:else if screen.name === 'broken'}
  <AuthPage>
    <Logo />
    <h1>telegram-mcp</h1>
    <p class="note">{screen.message}</p>
    <div class="actions">
      <Button variant="text" onclick={() => location.reload()}>Reload</Button>
    </div>
  </AuthPage>
{:else if screen.name === 'credentials'}
  <Credentials
    ondone={() => {
      if (screen.name === 'credentials') startLogin(screen.label, screen.method);
    }}
    onback={() => {
      if (screen.name === 'credentials') chooseMethod(screen.label);
    }}
  />
{:else if screen.name === 'method'}
  <LoginMethod
    onchoose={(method) => selectMethod(label, method)}
    oncancel={canCancel ? cancelLogin : undefined}
  />
{:else if screen.name === 'login'}
  {#key step.step === 'qr' || step.step === 'connecting' ? 'qr' : step.step}
    {#if step.step === 'qr' || step.step === 'connecting'}
      <QrLogin
        {step}
        onphone={() => startLogin(label, 'phone')}
        onretry={() => startLogin(label, 'qr')}
        oncancel={canCancel ? cancelLogin : undefined}
      />
    {:else if step.step === 'phone'}
      <PhoneLogin initial={editPhone} onstep={setStep} onqr={() => startLogin(label, 'qr')} />
    {:else if step.step === 'code'}
      <CodeLogin
        phone={step.phone}
        delivery={step.delivery}
        onstep={setStep}
        onedit={() => {
          editPhone = step.step === 'code' ? step.phone : '';
          startLogin(label, 'phone');
        }}
      />
    {:else if step.step === 'password'}
      <PasswordLogin hint={step.hint} onstep={setStep} />
    {:else if step.step === 'failed'}
      <QrLogin
        {step}
        onphone={() => startLogin(label, 'phone')}
        onretry={() => startLogin(label, 'qr')}
        oncancel={canCancel ? cancelLogin : undefined}
      />
    {:else}
      <div class="center"><Spinner size={2.5} /></div>
    {/if}
  {/key}
{:else if screen.name === 'setup' && info}
  <Setup
    {info}
    onaddaccount={chooseMethod}
    onfinish={() => (screen = { name: 'finished' })}
    onchanged={refresh}
  />
{:else if screen.name === 'finished'}
  <Finished />
{/if}

<Toast />

<style>
  .center {
    display: flex;
    align-items: center;
    justify-content: center;
    min-height: 100vh;
  }
</style>
