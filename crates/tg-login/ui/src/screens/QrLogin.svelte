<script lang="ts">
  import { fade } from 'svelte/transition';
  import AuthPage from '../components/AuthPage.svelte';
  import Button from '../components/Button.svelte';
  import Qr from '../components/Qr.svelte';
  import Spinner from '../components/Spinner.svelte';
  import type { Step } from '../lib/api';

  let {
    step,
    onphone,
    onretry,
    oncancel,
  }: {
    step: Step;
    onphone: () => void;
    onretry: () => void;
    oncancel?: () => void;
  } = $props();
</script>

<AuthPage>
  <div class="qr-box">
    {#if step.step === 'qr'}
      {#key step.modules}
        <div class="qr" in:fade={{ duration: 250 }}>
          <Qr size={step.size} modules={step.modules} />
        </div>
      {/key}
    {:else if step.step === 'failed'}
      <div class="qr-placeholder">
        <p class="failed">{step.message}</p>
        <Button variant="tint" size="small" onclick={onretry}>Try again</Button>
      </div>
    {:else}
      <div class="qr-placeholder"><Spinner size={2.5} /></div>
    {/if}
  </div>

  <h1 class="title">Log in to telegram-mcp by QR code</h1>
  <ol class="steps">
    <li><span>Open Telegram on your phone</span></li>
    <li><span>Go to <b>Settings</b> &gt; <b>Devices</b> &gt; <b>Link Desktop Device</b></span></li>
    <li><span>Point your phone at this screen to confirm login</span></li>
  </ol>

  <div class="actions">
    <Button variant="text" onclick={onphone}>Log in by phone number</Button>
    {#if oncancel}
      <Button variant="text" onclick={oncancel}>Cancel</Button>
    {/if}
  </div>
</AuthPage>

<style>
  .qr-box {
    position: relative;
    width: 17.5rem;
    height: 17.5rem;
    margin: 0 auto 2.5rem;
  }

  .qr {
    position: absolute;
    inset: 0;
    overflow: hidden;
    border-radius: 1.25rem;
  }

  .qr-placeholder {
    display: flex;
    flex-direction: column;
    align-items: center;
    justify-content: center;
    gap: 1rem;
    height: 100%;
    padding: 1.5rem;
    border-radius: 1.25rem;
    background: var(--color-background-secondary);
  }

  .failed {
    color: var(--color-text-secondary);
    font-size: 0.9375rem;
  }

  .title {
    font-size: 1.25rem !important;
    margin-bottom: 1.75rem !important;
  }

  .steps {
    margin: 0 0 2rem;
    padding: 0 0.5rem;
    list-style: none;
    counter-reset: step;
    text-align: start;
  }

  .steps li {
    display: flex;
    align-items: flex-start;
    gap: 0.75rem;
    margin-bottom: 0.875rem;
    counter-increment: step;
    line-height: 1.5rem;
  }

  .steps li::before {
    content: counter(step);
    display: inline-flex;
    flex-shrink: 0;
    align-items: center;
    justify-content: center;
    width: 1.375rem;
    height: 1.375rem;
    margin-top: 0.0625rem;
    border-radius: 50%;
    background: var(--color-primary);
    color: var(--color-white);
    font-size: 0.875rem;
    font-weight: 500;
    line-height: 1;
  }

  b {
    font-weight: 500;
  }
</style>
