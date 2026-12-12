<script lang="ts">
  import { onMount } from 'svelte';
  import AuthPage from '../components/AuthPage.svelte';
  import Logo from '../components/Logo.svelte';
  import Input from '../components/Input.svelte';
  import Button from '../components/Button.svelte';
  import CountrySelect from '../components/CountrySelect.svelte';
  import { get, post, type Country, type Step } from '../lib/api';
  import { findCountry, formatPhone } from '../lib/phone';

  let {
    initial = '',
    onstep,
    onqr,
  }: { initial?: string; onstep: (s: Step) => void; onqr: () => void } = $props();

  let countries = $state<Country[]>([]);
  let picked = $state<Country>();
  let digits = $state('');
  let error = $state('');
  let busy = $state(false);
  let field = $state<HTMLInputElement>();

  const match = $derived(findCountry(countries, digits));
  const shown = $derived(match?.country ?? picked);
  const display = $derived(formatPhone(digits, match));
  const ready = $derived(digits.length >= 7);

  onMount(async () => {
    digits = initial.replace(/\D/g, '');
    try {
      const res = await get<{ countries: Country[]; nearest: string | null }>('/countries');
      countries = res.countries.sort((a, b) => a.name.localeCompare(b.name));
      if (!digits && res.nearest) {
        const near = countries.find((c) => c.iso2 === res.nearest);
        if (near?.codes[0]) {
          picked = near;
          digits = near.codes[0].code;
        }
      }
    } catch {
      // The field still takes a full number with its calling code.
    }
    field?.focus();
  });

  function pick(c: Country) {
    picked = c;
    const code = c.codes[0]?.code ?? '';
    const old = match?.code.code ?? '';
    digits = code + digits.slice(old.length);
    queueMicrotask(() => field?.focus());
  }

  function input(e: Event & { currentTarget: HTMLInputElement }) {
    digits = e.currentTarget.value.replace(/\D/g, '').slice(0, 20);
    e.currentTarget.value = formatPhone(digits, findCountry(countries, digits));
    error = '';
  }

  async function submit(e: SubmitEvent) {
    e.preventDefault();
    if (!ready || busy) return;
    busy = true;
    error = '';
    try {
      onstep(await post<Step>('/login/phone', { value: `+${digits}` }));
    } catch (err) {
      error = (err as Error).message;
    } finally {
      busy = false;
    }
  }
</script>

<AuthPage>
  <Logo />
  <h1>telegram-mcp</h1>
  <p class="note">Please confirm your country code and enter your phone number.</p>
  <form onsubmit={submit} novalidate>
    <CountrySelect {countries} selected={shown} onpick={pick} />
    <Input
      label="Your phone number"
      value={display}
      bind:input={field}
      oninput={input}
      inputmode="tel"
      autocomplete="tel"
      error={error ? error : ''}
    />
    <div class="actions">
      {#if ready}
        <Button type="submit" loading={busy}>Next</Button>
      {/if}
      <Button variant="text" onclick={onqr}>Log in by QR code</Button>
    </div>
  </form>
</AuthPage>
