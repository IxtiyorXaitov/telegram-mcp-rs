# telegram-mcp-rs

lets an MCP client read and act on a Telegram account.

fix is listed in [CHANGELOG.md](CHANGELOG.md).


- MTProto 2.0;
- the TL layer 237 schema, generated from the `.tl` files;
- all four TCP transports, obfuscation, and MTProxy including fake-TLS (`ee` secrets);
- SOCKS and HTTP proxies;
- the update gap handling;
- a session store on [redb](https://github.com/cberner/redb).

## Status

Work in progress.

**Tested against Telegram's test DCs:**
- the protocol stack and every transport;
- the session store, including keeping the auth key across restarts.

**Working:**
- the update engine;
- login: code, 2FA, bot, QR;
- the MCP server layer, over stdio and streamable HTTP;
- account discovery from the environment;
- the policy layer: allow/block lists, aliases, forum-topic limits, flood gate;
  `ffprobe` on the PATH);
- signed media links over HTTP (`prepare_upload`, and `download_url` from `download_media`);
- voice transcription through Telegram, Groq or an OpenAI-compatible endpoint, sharing the

The tool handlers are unit tested but have not yet been run against a real account.

## Building

```sh
cargo build --release
```

The toolchain is pinned in `rust-toolchain.toml`. The binary is `target/release/telegram-mcp`.

## Configuration


| Variable | Meaning |
|---|---|
| `TELEGRAM_API_ID`, `TELEGRAM_API_HASH` | API credentials from https://my.telegram.org/apps |
| `TELEGRAM_ALLOWED_CHAT_IDS`, `TELEGRAM_BLOCKED_CHAT_IDS` | Chat allow and block lists |
| `TELEGRAM_PROXY_*` | Proxy settings, per account with a `_<LABEL>` suffix |
| `TELEGRAM_FLOODGATE` | Local rate limiting, on by default |
| `MCP_TRANSPORT`, `MCP_HOST`, `MCP_PORT` | `stdio` (default) or `http` |
| `TELEGRAM_MCP_HTTP_TOKEN` | Bearer token required on `/mcp` over HTTP (32+ printable characters) |
| `TELEGRAM_SESSION_LOCK`, `TELEGRAM_LOCK_GRACE_SECONDS` | One server per session: `exclusive` (default) or `shared`, and how long to wait for an exiting process |
| `TELEGRAM_ALLOWED_ROOTS` | Directories the file tools may read and write |
| `TELEGRAM_MEDIA_BASE_URL` | Public base URL for signed media download and upload links (HTTP transport) |
| `TELEGRAM_TRANSCRIBE`, `TELEGRAM_TRANSCRIBE_ENGINE` | Voice transcription mode (`off`, `on-demand`, `auto`) and engine |


```sh
telegram-mcp                                   # stdio
telegram-mcp --transport http --port 8000      # streamable HTTP on /mcp
```

### Creating a session

```sh
cargo run --release -p telegram-mcp-login
```

It asks for the API credentials and a login method, prints a session string that works with both

## Layout

| Crate | What it does |
|---|---|
| `tl-parser`, `tl-gen`, `tl-api`, `tl-mtproto` | TL schema parser, code generator, and the generated types |
| `tg-crypto` | AES-IGE/CTR, RSA, DH, SRP |
| `tg-mtproto` | MTProto state machine (sans-IO) |
| `tg-net` | Transports, obfuscation, MTProxy, proxies |
| `tg-mtsender` | Connection task: send, receive, ack, reconnect |
| `tg-updates` | Update gap handling (pts/qts/seq) |
| `tg-client` | High-level client: entities, messages, dialogs, formatting |
| `tg-auth` | Login flows |
| `tg-core` | Policies, formatting, validation, flood gate |
| `tg-mcp` | MCP server: catalog, validation, transports |
| `tg-tools` | Tool handlers |
| `telegram-mcp` | The server binary |
| `tg-login` | `telegram-mcp-login`: creates a session string (phone code, 2FA, bot token or QR) |

## Testing

```sh
cargo test --workspace
```

are `#[ignore]`d and use the test DCs only:

```sh
cargo test -p tg-client --test live_test_dc -- --ignored
```

## License

Apache-2.0. See [LICENSE](LICENSE), and [NOTICE](NOTICE) for third-party notices.
