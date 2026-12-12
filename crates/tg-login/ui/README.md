# Setup page

The page served by `telegram-mcp-login --web`, written in Svelte. The built files in `dist/` are
committed and compiled into the binary, so building `telegram-mcp-login` needs no Node.js.

```sh
npm ci
npm run check     # types and accessibility
npm run build     # writes dist/; commit it with the sources
```

To work on it with live reload, start `telegram-mcp-login --web --no-open`, then run
`SETUP_API=http://127.0.0.1:<port> npm run dev` with the port it printed and open the dev
server's address followed by the same `#<token>`.
