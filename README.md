<p align="center">
  <img src="site/img/logo.webp" alt="" width="120" height="120">
</p>

<h1 align="center">telegram-mcp</h1>

<p align="center">
  Plug your Telegram account into Claude, Cursor, Codex and any other MCP client.<br>
  One Rust binary, its own MTProto client, 206 tools.
</p>

<p align="center">
  <a href="https://github.com/IxtiyorXaitov/telegram-mcp-rs/releases/latest"><img alt="Latest release" src="https://img.shields.io/github/v/release/IxtiyorXaitov/telegram-mcp-rs?color=2aabee"></a>
  <a href="https://github.com/IxtiyorXaitov/telegram-mcp-rs/actions/workflows/ci.yml"><img alt="CI" src="https://github.com/IxtiyorXaitov/telegram-mcp-rs/actions/workflows/ci.yml/badge.svg?branch=main"></a>
  <a href="LICENSE"><img alt="License: Apache-2.0" src="https://img.shields.io/badge/license-Apache--2.0-2aabee"></a>
</p>

<p align="center">
  <a href="https://tgmcp.github.io/">Website</a> ·
  <a href="https://github.com/IxtiyorXaitov/telegram-mcp-rs/releases/latest">Download</a> ·
  <a href="docs/configuration.md">Configuration</a> ·
  <a href="CHANGELOG.md">Changelog</a>
</p>

<p align="center">
  <img src="site/img/screen-qr-light.webp" alt="Setup page: log in by QR code" width="250">
  <img src="site/img/screen-setup-light.webp" alt="Setup page: choose the chats the assistant can use" width="250">
  <img src="site/img/screen-picker-dark.webp" alt="Setup page at night: picking chats" width="250">
</p>

## What it does

telegram-mcp is a [Model Context Protocol](https://modelcontextprotocol.io) server. Once it is
connected, your assistant can work in Telegram the way you would:

- read, search, send, edit, forward, pin and schedule messages, leave drafts, react and vote;
- manage chats, folders, groups, channels, forum topics, admins and invite links;
- send and download photos, videos, voice notes, stickers and files, and transcribe voice;
- look up and manage contacts, your profile and privacy settings;
- follow new messages and events as they arrive.

You decide which chats it can see. Everything runs on your computer: the session stays in a
private file there, and nothing goes through a third-party service.

## Quick start

1. **Install** both programs, `telegram-mcp` (the server) and `telegram-mcp-login`:

   ```sh
   curl -fsSL https://tgmcp.github.io/install.sh | sh     # macOS and Linux
   irm https://tgmcp.github.io/install.ps1 | iex          # Windows (PowerShell)
   ```

2. **Run the setup page:**

   ```sh
   telegram-mcp-login --web
   ```

   It opens in your browser. Log in by scanning the QR code with Telegram on your phone, choose
   the chats the assistant may use, and press **Connect** next to your AI apps.
3. **Restart your AI app.** Telegram's tools appear in it.

Official releases use the project's Telegram application credentials. Choose **Log in by QR code**
or **Log in by phone number**. To use your own Telegram application, choose **Developer mode**,
enter the API ID and hash from [my.telegram.org](https://my.telegram.org/apps), then choose QR or phone.
Source builds without project credentials require developer mode or credentials in your local settings.

## Install

```sh
curl -fsSL https://tgmcp.github.io/install.sh | sh     # macOS and Linux
irm https://tgmcp.github.io/install.ps1 | iex          # Windows (PowerShell)
```

The scripts download the latest release for your system, check it against the release's
`SHA256SUMS`, and put both programs in `~/.local/bin` (`%LOCALAPPDATA%\Programs\telegram-mcp`
on Windows, added to your `PATH`). Set `TELEGRAM_MCP_INSTALL_DIR` to install elsewhere, or
`TELEGRAM_MCP_VERSION=v0.4.0` to pin a version; only the newest release stays published, so an
older version can no longer be installed this way. On Linux the script takes the glibc build when
the system has glibc 2.39 or newer, and the static musl build otherwise (Alpine, older
distributions). Running the script again updates in place, also while the server is running:
the running copy keeps its old file until it restarts.

Or take an archive yourself:

| System | Archive |
|---|---|
| macOS (Apple silicon) | [telegram-mcp-aarch64-apple-darwin.tar.gz](https://github.com/IxtiyorXaitov/telegram-mcp-rs/releases/latest/download/telegram-mcp-aarch64-apple-darwin.tar.gz) |
| macOS (Intel) | [telegram-mcp-x86_64-apple-darwin.tar.gz](https://github.com/IxtiyorXaitov/telegram-mcp-rs/releases/latest/download/telegram-mcp-x86_64-apple-darwin.tar.gz) |
| Linux x86_64 (glibc 2.39 or newer) | [telegram-mcp-x86_64-unknown-linux-gnu.tar.gz](https://github.com/IxtiyorXaitov/telegram-mcp-rs/releases/latest/download/telegram-mcp-x86_64-unknown-linux-gnu.tar.gz) |
| Linux ARM64 (glibc 2.39 or newer) | [telegram-mcp-aarch64-unknown-linux-gnu.tar.gz](https://github.com/IxtiyorXaitov/telegram-mcp-rs/releases/latest/download/telegram-mcp-aarch64-unknown-linux-gnu.tar.gz) |
| Linux x86_64, static (Alpine, older glibc) | [telegram-mcp-x86_64-unknown-linux-musl.tar.gz](https://github.com/IxtiyorXaitov/telegram-mcp-rs/releases/latest/download/telegram-mcp-x86_64-unknown-linux-musl.tar.gz) |
| Linux ARM64, static (Alpine, older glibc) | [telegram-mcp-aarch64-unknown-linux-musl.tar.gz](https://github.com/IxtiyorXaitov/telegram-mcp-rs/releases/latest/download/telegram-mcp-aarch64-unknown-linux-musl.tar.gz) |
| Windows x86_64 | [telegram-mcp-x86_64-pc-windows-msvc.zip](https://github.com/IxtiyorXaitov/telegram-mcp-rs/releases/latest/download/telegram-mcp-x86_64-pc-windows-msvc.zip) |
| Windows ARM64 | [telegram-mcp-aarch64-pc-windows-msvc.zip](https://github.com/IxtiyorXaitov/telegram-mcp-rs/releases/latest/download/telegram-mcp-aarch64-pc-windows-msvc.zip) |

or build from source:

```sh
cargo install --locked --git https://github.com/IxtiyorXaitov/telegram-mcp-rs telegram-mcp telegram-mcp-login
```

Keep both programs in the same folder: the setup page points your apps at the `telegram-mcp`
next to it. The video tool (`view_video`) also needs `ffmpeg` and `ffprobe` on the `PATH`;
nothing else does. `telegram-mcp --version` prints the installed version.

## The setup page

`telegram-mcp-login --web` serves a small page on `127.0.0.1`:

- **Log in** by QR code, or by phone number with the code Telegram sends and your two-step
  password. Several accounts can be added side by side, each under a short name (`default` is
  taken by the main account). A session that stopped working gets **Log in again**, and
  removing an account logs it out on Telegram too.
- **Choose the chats**: all of them, only the ones you pick, or all except the ones you pick.
  The list loads as you scroll, and the search box also finds older chats and people by name
  or username.
  The assistant cannot see or touch anything outside that choice.
- **Choose the folders** the assistant may read and save files in: Downloads, Desktop and
  Documents are a click away, any other folder can be typed (it must exist). An app that
  shares its own folders, such as an open project, uses those instead.
- **Connect your apps**: Claude Desktop, Claude Code, Cursor, Codex, VS Code and Windsurf are
  set up with one click, and **Disconnect** takes them off again. Only the `telegram` entry
  changes: comments, trailing commas and the other servers in the app's file stay as they are,
  and an entry named `telegram` that starts another program is never removed. Before the first
  change the file is copied to `<file>.bak`, and that first copy is kept. For any other app the
  page shows the snippet to paste.

Settings are saved to one file only you can read: `~/.config/telegram-mcp/.env`
(`%APPDATA%\telegram-mcp\.env` on Windows). On macOS and Windows the session strings and the
API hash go to the system keychain (Keychain, Credential Manager) instead, and the file holds
only a placeholder for them; on Linux they stay in the file. **Advanced**, at the bottom of the
page, shows the file and where the session is kept. After an update on macOS, open the page
once: it reads the saved items when it opens, and macOS asks whether the new `telegram-mcp` may
use them. Choose **Always Allow**. Until then the server starts without those accounts and
tells your AI app why (see [the keychain notes](docs/configuration.md#secrets-in-the-system-keychain)).
When a newer release exists, the page says so and shows the install command (it asks GitHub
once per page load; set `TELEGRAM_MCP_NO_UPDATE_CHECK=1` to turn that off, and the server
itself never checks). The page is reachable from this computer only,
through the address printed in the terminal, which carries a one-time token. It stops when you
press **Finish setup**, after an hour without use, or on Ctrl-C. Add `--no-open` to print the
address instead of opening a browser.

Prefer the terminal? `telegram-mcp-login --qr` or `--phone` prints a session string instead.

## Uninstall

```sh
telegram-mcp-login --uninstall
```

It lists what it will remove and asks first (`--yes` skips the question):

- the `telegram` entry in each AI app the setup page knows, when that entry starts
  `telegram-mcp` (an entry of that name that starts another program stays);
- the keychain items the settings file names (service `telegram-mcp`);
- the settings file, and its `telegram-mcp` folder when that is left empty.

Your Telegram sessions stay active until you end them in Telegram under Settings, Devices; to
log them out as well, remove the accounts on the setup page first. Then it prints what is left
to delete by hand, those that exist:

- the two programs, `telegram-mcp` and `telegram-mcp-login` (`~/.local/bin`, or
  `%LOCALAPPDATA%\Programs\telegram-mcp` on Windows);
- the state folder with the audit log, saved chat names, the incoming feed and lock files:
  `~/.local/state/telegram-mcp` (or under `$XDG_STATE_HOME`), `%LOCALAPPDATA%\telegram-mcp`
  on Windows;
- the transcript cache: `~/Library/Caches/telegram-mcp` on macOS, `~/.cache/telegram-mcp` (or
  under `$XDG_CACHE_HOME`) on Linux;
- session stores and the key file named by `TELEGRAM_SESSION_NAME*` and
  `TELEGRAM_STORE_KEY_FILE`, if you set them;
- the `.bak` copies of your apps' configuration files.

Files you pointed elsewhere with `TELEGRAM_ALIASES_FILE`, `TELEGRAM_AUDIT_LOG`,
`TELEGRAM_EVENT_FEED_FILE`, `TELEGRAM_TRANSCRIPT_CACHE_DIR` or
`TELEGRAM_RESOLVE_PHONE_STATE_FILE` are not listed (see [docs/configuration.md](docs/configuration.md)).
On macOS, a keychain item saved by an older build may refuse to be deleted; remove it with
Keychain Access (service `telegram-mcp`).

## Connecting an app by hand

The server is a command your app starts. With the settings file in place, the entry needs only
its path.

**Claude Desktop** (`claude_desktop_config.json`), **Cursor** (`~/.cursor/mcp.json`) and
**Windsurf** (`~/.codeium/windsurf/mcp_config.json`):

```json
{
  "mcpServers": {
    "telegram": {
      "command": "/path/to/telegram-mcp"
    }
  }
}
```

**VS Code** (`mcp.json` in your user settings):

```json
{
  "servers": {
    "telegram": { "type": "stdio", "command": "/path/to/telegram-mcp" }
  }
}
```

**Claude Code** and **Codex**:

```sh
claude mcp add --scope user telegram -- /path/to/telegram-mcp
codex mcp add telegram -- /path/to/telegram-mcp
```

Without the settings file, put `TELEGRAM_API_ID`, `TELEGRAM_API_HASH` and
`TELEGRAM_SESSION_STRING` in the entry's `env` instead.

### Over HTTP

For apps that connect to a URL, or to share one server between several apps:

```sh
MCP_TRANSPORT=http TELEGRAM_MCP_HTTP_TOKEN=$(openssl rand -hex 24) telegram-mcp --port 8765
```

```json
{
  "mcpServers": {
    "telegram": {
      "url": "http://127.0.0.1:8765/mcp",
      "headers": { "Authorization": "Bearer <the same token>" }
    }
  }
}
```

Always set the token: without it, anything that can reach the port can use your account. The
server refuses to bind to anything but a loopback address (`127.0.0.1`, `::1`, `localhost`)
unless the token is set. If you expose the port beyond this computer, put TLS in front of it.

## Tools

206 tools in seven areas: 94 only read, the other 112 change something.

| Area | Tools | For example |
|---|---|---|
| Messages | 55 | `get_messages`, `send_message`, `search_messages`, `translate_messages`, `get_post_comments`, `get_poll_results` |
| Chats | 43 | `list_chats`, `get_chat`, `archive_chat`, `create_folder`, `export_folder_invite`, `pin_chat` |
| Groups | 31 | `create_group`, `invite_to_group`, `promote_admin`, `list_join_requests`, `list_invite_links` |
| Media | 31 | `send_file`, `download_media`, `transcribe_voice`, `get_stories`, `post_story` |
| Contacts | 21 | `list_contacts`, `search_contacts`, `get_contact_birthdays`, `get_contacts_online` |
| Profile | 17 | `get_me`, `update_profile`, `get_privacy_settings`, `list_sessions`, `list_accounts` |
| Events | 8 | `wait_for_new_message`, `get_messages_after`, `enable_incoming_feed` |

The [website](https://tgmcp.github.io/#tools) lists every tool, with a search box.

## Configuration

Settings come from environment variables. Two files fill in the ones the environment leaves
unset: the settings file of the setup page (`~/.config/telegram-mcp/.env`, or the file named by
`TELEGRAM_MCP_ENV_FILE`), then `.env` in the working directory. While the settings file exists,
a `.env` in the working directory cannot change accounts, credentials, chat limits, exposed
tools, file roots or network exposure; see [docs/configuration.md](docs/configuration.md#how-values-are-loaded).
The most used:

| Variable | Meaning |
|---|---|
| `TELEGRAM_API_ID`, `TELEGRAM_API_HASH` | API credentials from [my.telegram.org](https://my.telegram.org/apps) |
| `TELEGRAM_SESSION_STRING`, `TELEGRAM_SESSION_STRING_<NAME>` | Session strings, one per account |
| `TELEGRAM_SESSION_NAME`, `TELEGRAM_SESSION_NAME_<NAME>` | Encrypted session files instead of strings (with `TELEGRAM_STORE_KEY_FILE` or `TELEGRAM_STORE_PASSPHRASE`) |
| `TELEGRAM_ALLOWED_CHAT_IDS`, `TELEGRAM_BLOCKED_CHAT_IDS` | Chats the assistant may use, or must not |
| `TELEGRAM_PROXY_TYPE`, `TELEGRAM_PROXY_HOST`, `TELEGRAM_PROXY_PORT`, ... | SOCKS4/5, HTTP or MTProxy (fake-TLS `ee` secrets included) |
| `MCP_TRANSPORT`, `MCP_HOST`, `MCP_PORT` | `stdio` (default) or `http` |
| `TELEGRAM_MCP_HTTP_TOKEN` | Bearer token for the HTTP transport (required to bind anything but localhost) |
| `TELEGRAM_EXPOSED_TOOLS` | Which tools are offered: `all` (default), `read-only`, or a list such as `none+get_me,list_chats` |
| `TELEGRAM_ALLOWED_ROOTS` | Folders the file tools may read and write |
| `TELEGRAM_TRANSCRIBE`, `TELEGRAM_TRANSCRIBE_ENGINE` | Voice transcription: off, on demand or automatic |
| `TELEGRAM_FLOODGATE` | Local pacing that keeps the account clear of Telegram's limits (on) |

[docs/configuration.md](docs/configuration.md) describes every variable with its default.

## Privacy and safety

- **Local only.** The server talks to Telegram's servers directly. There is no relay, no
  telemetry and no account with anyone else.
- **Your choice of chats.** The allow and block lists are enforced inside the server, before
  any request reaches Telegram, for reading as well as writing: a blocked chat cannot be read,
  written to, forwarded from or to, or invited into.
- **Your choice of tools.** `TELEGRAM_EXPOSED_TOOLS=read-only` offers only tools that change
  nothing.
- **Paced.** A local flood gate spaces out sends, admin actions and channel creation, so an
  eager assistant does not get the account rate-limited.
- **Private files.** The settings file, the session store and its key file are created readable
  by you only (on Windows through their access list), and on macOS and
  Windows the session strings live in the system keychain rather than in that file.
- **One server per session.** A lock stops two servers from using the same session at once,
  which Telegram would otherwise treat as a stolen key.

## Status

Version 0.3. Most tools are run against a real account before a release; the protocol stack,
every transport and the session store are also tested against Telegram's test servers.
Expect rough edges, and please [open an issue](https://github.com/IxtiyorXaitov/telegram-mcp-rs/issues)
when you find one.

The Telegram side is the project's own client:

- MTProto 2.0 with the TL layer 237 schema, generated from the `.tl` files;
- all four TCP transports, obfuscation, and MTProxy including fake-TLS;
- SOCKS and HTTP proxies;
- update gap handling, so nothing is missed after a reconnect;
- a session store on [redb](https://github.com/cberner/redb), with import of session strings
  and `.session` files.

## Building from source

```sh
cargo build --release -p telegram-mcp -p telegram-mcp-login
```

The toolchain is pinned in `rust-toolchain.toml`, and the programs land in `target/release/`.
The setup page's built files are committed, so Node.js is only needed to change the page
itself (see [crates/tg-login/ui](crates/tg-login/ui/README.md)).

### Testing

```sh
cargo test --workspace
```

Many tests compare against recorded output in `fixtures/` and in each crate's test data. Tests
that talk to Telegram are `#[ignore]`d and use the test servers only:

```sh
cargo test -p tg-client --test live_test_dc -- --ignored
```

### Layout

| Crate | What it does |
|---|---|
| `tl-parser`, `tl-gen`, `tl-api`, `tl-mtproto` | TL schema parser, code generator and the generated types |
| `tg-crypto` | AES-IGE/CTR, RSA, DH, SRP |
| `tg-mtproto` | MTProto state machine (sans-IO) |
| `tg-net` | Transports, obfuscation, MTProxy, proxies |
| `tg-mtsender` | Connection task: send, receive, acknowledge, reconnect |
| `tg-session` | redb session store, session string and `.session` import |
| `tg-perms` | Private files: access for the current user only, on Windows too |
| `tg-updates` | Update gap handling (pts/qts/seq) |
| `tg-client` | High-level client: entities, messages, dialogs, formatting |
| `tg-auth` | Login flows |
| `tg-core` | Policies, formatting, validation, flood gate, settings files |
| `tg-mcp` | MCP server: catalog, validation, transports |
| `tg-tools` | Tool handlers |
| `telegram-mcp` | The server program |
| `tg-login` | `telegram-mcp-login`: the setup page and the terminal login |

Design decisions are recorded in [docs/adr](docs/adr). Read [CONTRIBUTING.md](CONTRIBUTING.md)
before sending a change.

## License

Apache-2.0. See [LICENSE](LICENSE), and [NOTICE](NOTICE) for third-party notices.
telegram-mcp is an independent project and is not affiliated with Telegram.
