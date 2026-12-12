<script lang="ts">
  import CircleCheck from '@lucide/svelte/icons/circle-check';
  import AuthPage from '../components/AuthPage.svelte';
  import Logo from '../components/Logo.svelte';
</script>

<AuthPage>
  <Logo tint><CircleCheck /></Logo>
  <h1>All set</h1>
  <p class="note">
    Restart your AI app to load Telegram. You can close this tab. To change anything later, run
    <code>telegram-mcp-login --web</code> again.
  </p>
</AuthPage>

<style>
  code {
    padding: 0.125rem 0.375rem;
    border-radius: 0.375rem;
    background: var(--color-background-secondary);
    color: var(--color-text);
    font-family: var(--font-mono);
    font-size: 0.875rem;
  }
</style>
