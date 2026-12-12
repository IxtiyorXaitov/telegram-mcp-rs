<p align="center"><img src="site/img/logo.webp" alt="" width="128" height="128"></p>

# telegram-mcp-rs

An MCP server for Telegram, written in Rust. It lets an MCP client read and act on a Telegram
account. Notable changes are listed in [CHANGELOG.md](CHANGELOG.md).

Website: https://ixtiyorxaitov.github.io/telegram-mcp-rs/ · Downloads: [latest release](https://github.com/IxtiyorXaitov/telegram-mcp-rs/releases/latest)

The Telegram side is the project's own MTProto client. It covers:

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
- import of existing session strings and `.session` files;
- login: code, 2FA, bot, QR;
- the MCP server layer, over stdio and streamable HTTP;
- account discovery from the environment;
- the policy layer: allow/block lists, aliases, forum-topic limits, flood gate;
- the tool handlers: all 161 tools of the catalog (`view_video` needs `ffmpeg` and
  `ffprobe` on the PATH);
- signed media links over HTTP (`prepare_upload`, and `download_url` from `download_media`);
- voice transcription through Telegram, Groq or an OpenAI-compatible endpoint, with a SQLite
  transcript cache.

The tool handlers are unit tested but have not yet been run against a real account.

## Building

```sh
cargo build --release
```

The toolchain is pinned in `rust-toolchain.toml`. The binary is `target/release/telegram-mcp`.

## Configuration

All settings come from environment variables. Two `.env` files fill in the ones the
environment leaves unset: `.env` in the working directory, then the settings file that
`telegram-mcp-login --web` writes (`~/.config/telegram-mcp/.env`, `%APPDATA%\telegram-mcp\.env`
on Windows, or the file named by `TELEGRAM_MCP_ENV_FILE`):

| Variable | Meaning |
|---|---|
| `TELEGRAM_API_ID`, `TELEGRAM_API_HASH` | API credentials from https://my.telegram.org/apps |
| `TELEGRAM_SESSION_STRING` / `TELEGRAM_SESSION_STRING_<LABEL>` | Session strings (one per account) |
| `TELEGRAM_SESSION_NAME` / `TELEGRAM_SESSION_NAME_<LABEL>` | File sessions. `<name>.redb` is created next to `<name>.session`, and an existing `.session` file is imported on first start. |
| `TELEGRAM_ALLOWED_CHAT_IDS`, `TELEGRAM_BLOCKED_CHAT_IDS` | Chat allow and block lists |
| `TELEGRAM_PROXY_*` | Proxy settings, per account with a `_<LABEL>` suffix |
| `TELEGRAM_FLOODGATE` | Local rate limiting, on by default |
| `MCP_TRANSPORT`, `MCP_HOST`, `MCP_PORT` | `stdio` (default) or `http` |
| `TELEGRAM_MCP_HTTP_TOKEN` | Bearer token required on `/mcp` over HTTP (32+ printable characters) |
| `TELEGRAM_SESSION_LOCK`, `TELEGRAM_LOCK_GRACE_SECONDS` | One server per session: `exclusive` (default) or `shared`, and how long to wait for an exiting process |
| `TELEGRAM_ALLOWED_ROOTS` | Directories the file tools may read and write |
| `TELEGRAM_MEDIA_BASE_URL` | Public base URL for signed media download and upload links (HTTP transport) |
| `TELEGRAM_TEST_DC` | `1` connects to Telegram's test servers, for both the server and `telegram-mcp-login`. Test sessions only work with it set. |
| `TELEGRAM_TRANSCRIBE`, `TELEGRAM_TRANSCRIBE_ENGINE` | Voice transcription mode (`off`, `on-demand`, `auto`) and engine |

The table lists the common ones.

```sh
telegram-mcp                                   # stdio
telegram-mcp --transport http --port 8000      # streamable HTTP on /mcp
```

### Setting up in the browser

```sh
telegram-mcp-login --web
```

It opens a setup page on `127.0.0.1` where you log in (QR code, or phone number with code and
two-step password), choose the chats the assistant may use, and add `telegram-mcp` to Claude
Desktop, Claude Code, Cursor, Codex, VS Code or Windsurf. Everything is saved to the settings
file above with owner-only permissions, so the client entry needs only the command. The page is
reachable from this machine only, and only through the address printed in the terminal, which
carries a one-time token. `--no-open` prints the address without opening a browser.

### Creating a session in the terminal

```sh
cargo run --release -p telegram-mcp-login
```

It asks for the API credentials and a login method, prints a session string, and can write it to
`.env`.

## Layout

| Crate | What it does |
|---|---|
| `tl-parser`, `tl-gen`, `tl-api`, `tl-mtproto` | TL schema parser, code generator, and the generated types |
| `tg-crypto` | AES-IGE/CTR, RSA, DH, SRP |
| `tg-mtproto` | MTProto state machine (sans-IO) |
| `tg-net` | Transports, obfuscation, MTProxy, proxies |
| `tg-mtsender` | Connection task: send, receive, ack, reconnect |
| `tg-session` | redb session store, session string and `.session` import |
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

Many tests compare against recorded golden output in `fixtures/` and in each crate's test data.
Tests that talk to Telegram are `#[ignore]`d and use the test DCs only:

```sh
cargo test -p tg-client --test live_test_dc -- --ignored
```

## License

Apache-2.0. See [LICENSE](LICENSE), and [NOTICE](NOTICE) for third-party notices.
