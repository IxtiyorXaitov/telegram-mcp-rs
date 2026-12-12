import { defineConfig } from 'vite';
import { svelte } from '@sveltejs/vite-plugin-svelte';

// `npm run dev` talks to a running `telegram-mcp-login --web`: set SETUP_API to the address it
// printed (without the #token part), then open the dev page with the same #token.
const api = process.env.SETUP_API ?? 'http://127.0.0.1:8899';

export default defineConfig({
  plugins: [svelte()],
  build: {
    outDir: 'dist',
    emptyOutDir: true,
    target: 'es2022',
    cssCodeSplit: false,
    modulePreload: { polyfill: false },
    reportCompressedSize: false,
  },
  server: {
    proxy: {
      '/api': {
        target: api,
        changeOrigin: true,
        headers: { origin: new URL(api).origin },
      },
    },
  },
});
