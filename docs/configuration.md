# Configuration

Every setting of `telegram-mcp` and `telegram-mcp-login` is an environment variable. The setup
page (`telegram-mcp-login --web`) writes the ones it needs, so most people never touch this list.

## How values are loaded

- At start-up, `telegram-mcp` reads the per-user settings file (see `TELEGRAM_MCP_ENV_FILE`) and `./.env` (the working directory). If either file sets a variable the environment does not, the server restarts itself once with those variables added. The order is: the real environment first, then the settings file, then `./.env`.
- MCP clients often start the server inside a project folder, so `./.env` may not be yours. While a per-user settings file exists, `./.env` cannot set (or clear) these variables: `TELEGRAM_SESSION_STRING*`, `TELEGRAM_SESSION_NAME*`, `TELEGRAM_SESSION_STRINGS`, `TELEGRAM_API_ID`, `TELEGRAM_API_HASH`, `TELEGRAM_ALLOWED_CHAT_IDS`, `TELEGRAM_BLOCKED_CHAT_IDS`, `TELEGRAM_READ_STATUS_CHAT_IDS`, `TELEGRAM_EXPOSED_TOOLS`, `TELEGRAM_ALLOWED_ROOTS`, `TELEGRAM_TRANSCRIBE_OPENAI_URL`, `TELEGRAM_TRANSCRIBE_OPENAI_API_KEY`, `GROQ_API_KEY`, `TELEGRAM_MCP_HTTP_TOKEN`, `MCP_HOST`, `MCP_ALLOWED_HOSTS`, `MCP_ALLOWED_ORIGINS`, `TELEGRAM_STORE_KEY_FILE`, `TELEGRAM_STORE_PASSPHRASE`. The server names the ones it ignored on stderr. Put them in the settings file (or the MCP client's `env` block) instead. When there is no settings file at all, `./.env` is read in full, as before.
- `telegram-mcp-login` uses the same order and the same rule for `./.env`.
- A file value of `@keychain` means the real value is in the system credential store; see [Secrets in the system keychain](#secrets-in-the-system-keychain). Both programs read it from there, so the rest of this page applies unchanged.
- In a double-quoted value, `\\`, `\"`, `\n` and `\r` stand for a backslash, a quote, a newline and a carriage return. Any other backslash is kept as written, so `"C:\Users\me"` reads as typed. Single-quoted and unquoted values are taken literally, and an unquoted value ends at ` #`.
- Boolean variables accept `1`, `true`, `yes`, `on`, in any case and with surrounding spaces. Anything else counts as false, unless a row below says otherwise.
- "Empty" means the variable is set to an empty string. Most variables treat empty the same as unset. The rows below note where they do not.
- `<LABEL>` is an account label. A label is the variable-name suffix, trimmed, lowercased, with `-` changed to `_`. For example, `TELEGRAM_SESSION_STRING_My-Work` defines the account `my_work`. Variables that take a per-account suffix use the label in upper case (`..._MY_WORK`). The unlabelled account is called `default`, so `..._DEFAULT` suffixes also work for it.

## Credentials and accounts

Each account connects on its own. If one cannot connect at start-up (no network, Telegram unreachable, the session lock held by another process), the server starts anyway with the accounts that work and keeps retrying the others in the background, waiting 5 s at first and up to 5 minutes between attempts. Tools for an account that is not connected answer with an error that names the account and says what to do. A session Telegram reports as logged out or revoked is not retried, except a file session (`TELEGRAM_SESSION_NAME*`), which is tried again every 10 minutes in case it was logged in again; run `telegram-mcp-login --web` to log in again. The MCP client can connect even while no account is connected yet; start-up waits at most 20 seconds for the first connection attempts.

| Variable | Values | Default | Meaning |
|---|---|---|---|
| `TELEGRAM_API_ID` | Integer (surrounding spaces allowed) | None (required) | Telegram application id from my.telegram.org. If it is missing, the server exits with an error, and a value that is not an integer also stops start-up. The login tool reads it too. Every account uses this one pair, so the setup page refuses to add an account with a different pair while other accounts are saved. |
| `TELEGRAM_API_HASH` | String | None (required) | Telegram application hash from my.telegram.org. The server exits with an error if it is missing, unless it is kept in the keychain and the keychain did not give it in time (see [Secrets in the system keychain](#secrets-in-the-system-keychain)). The login tool reads it too. |
| `TELEGRAM_SESSION_STRING` | Session string printed by `telegram-mcp-login` | Unset | Session for the `default` account. Ignored when `TELEGRAM_SESSION_STRING_DEFAULT` or `TELEGRAM_SESSION_STRINGS` is set. |
| `TELEGRAM_SESSION_STRING_<LABEL>` | Session string | Unset | Adds one account per label, each with its own session string. If two spellings map to the same label, the one that comes later in the environment wins. `_DEFAULT` sets the `default` account and makes the server ignore `TELEGRAM_SESSION_STRINGS`, `TELEGRAM_SESSION_STRING` and `TELEGRAM_SESSION_NAME`. |
| `TELEGRAM_SESSION_STRINGS` | Session strings separated by commas, semicolons or whitespace. Duplicates are removed. | Unset | A pool of sessions for the `default` account. Each server process takes the first entry that no other running process holds, using a lock file in `~/.local/state/telegram-mcp/session-locks/`. Start-up fails if every entry is taken. It overrides `TELEGRAM_SESSION_STRING` and `TELEGRAM_SESSION_NAME`. |
| `TELEGRAM_SESSION_NAME` | File path without extension, or `:memory:` | Unset | File-backed session for the `default` account. It is used only when no session string is configured for that account. The store is `<name>.redb`, created readable by you only (mode 0600; on Windows, access for the current user only). If that file does not exist yet and `<name>.session` does, the old file is imported once. A relative name resolves against the executable's directory when `<name>`, `<name>.redb` or `<name>.session` exists there (or the working directory is inside that directory), and otherwise against the working directory. `:memory:` keeps the session in memory only. If labelled accounts also exist and this session is not logged in, the account is skipped instead of failing start-up. Needs `TELEGRAM_STORE_KEY_FILE` or `TELEGRAM_STORE_PASSPHRASE`. |
| `TELEGRAM_SESSION_NAME_<LABEL>` | File path or `:memory:` | Unset | Like `TELEGRAM_SESSION_NAME`, but for a labelled account. |
| `TELEGRAM_STORE_KEY_FILE` | Path to a file holding a 32-byte key: 32 raw bytes, 64 hex characters, or base64 | Unset | Encryption key for file-backed session stores (`TELEGRAM_SESSION_NAME*`). When a new store is created and the file does not exist, a random key is generated and written there with mode 0600 (on Windows, with access for the current user only). For an existing store, a missing file is an error. On Unix, the file must not be readable by group or others. Without this variable or `TELEGRAM_STORE_PASSPHRASE`, opening a file-backed session fails with "no encryption key for the session store: set TELEGRAM_STORE_KEY_FILE ...". |
| `TELEGRAM_STORE_PASSPHRASE` | Any non-blank string, used exactly as given | Unset | Passphrase for file-backed session stores (`TELEGRAM_SESSION_NAME*`), as an alternative to `TELEGRAM_STORE_KEY_FILE`. The encryption key is derived from it with Argon2id (64 MiB, 3 passes, 4 lanes) and a random salt kept in each store, and is never written to disk. Without the right passphrase the store cannot be opened, and a forgotten one cannot be recovered: log in again. When both variables are set, the key file is used and a warning is logged. An existing store keeps the key it was created with. The passphrase only helps when it is not kept next to the store, so pass it in the environment of the process (from a password manager, for example) rather than in the settings file. It does not protect a running server from root or from programs that run as you. |
| `TELEGRAM_EXPECTED_USERNAME` | Username, with or without `@`, any case | Unset | If set, an account whose username (or one of its active usernames) is different is not used: its tools answer with an error. Applies to every account that has no per-label value. |
| `TELEGRAM_EXPECTED_USERNAME_<LABEL>` | Same as above | Unset | Per-account version of `TELEGRAM_EXPECTED_USERNAME`. It is checked first; an empty value counts as unset, so the global value applies. A mismatch keeps that account disconnected (its tools report it) without stopping the others. |
| `TELEGRAM_MCP_ENV_FILE` | File path | `$XDG_CONFIG_HOME/telegram-mcp/.env`, or `~/.config/telegram-mcp/.env` when `XDG_CONFIG_HOME` is unset. On Windows: `%APPDATA%\telegram-mcp\.env` | Path of the per-user settings file. The server and the login tool read it, and the login setup page writes it. It must be set in the real process environment, because the server reads it before it loads any `.env` file. Keychain items are named after this path, so a second settings file never shares secrets with the default one. |

## Secrets in the system keychain

The setup page keeps `TELEGRAM_API_HASH`, `TELEGRAM_SESSION_STRING` and every `TELEGRAM_SESSION_STRING_<LABEL>` out of the settings file when it can:

- **macOS**: in the login keychain. **Windows**: in Credential Manager. Each item has the service `telegram-mcp` and the account `<VARIABLE>@<settings file path>`.
- The settings file then holds `@keychain` for that variable, next to the settings that are not secret. Removing an account on the page deletes its item as well.
- **Linux**, and any system where the store cannot be used (locked, refused, or `telegram-mcp` missing next to `telegram-mcp-login`): the value stays in the settings file as before, readable by you only. The page shows which one is in use under **Advanced**.
- A settings file written before this keeps working. The next time the page saves anything, plain secrets in it move to the keychain.
- At start-up the server replaces each `@keychain` value with the stored one. When an item cannot be read, it prints a warning on stderr and leaves that variable unset. A variable set in the real environment wins and is never looked up.
- The server waits at most 5 seconds for the keychain, for all items together. What has not come by then is left unset, and the server says so in one line on stderr and starts anyway. The accounts that need those values are listed but not connected, and their tools answer with the reason and the fix. When the API hash is among them, every account waits.
- Only the `telegram-mcp` binary opens the keychain. The setup page asks it to store or read items (`telegram-mcp --keychain-helper`, a request on stdin), so macOS sees one program that writes and reads its own items and does not ask for permission at every start.
- **After an update on macOS**, the system asks whether the new `telegram-mcp` may use each stored item, because the new build is a different program to the keychain. An AI app that starts the server cannot show that question, so run `telegram-mcp-login --web` once after updating: the page reads every saved item when it opens, explains the question while macOS asks it, and lets you try again if it was denied. Choose **Always Allow**; **Allow** lets only that one read through, so the next start asks again. Then restart your AI app. The install script reminds you when it replaces a build on a Mac whose settings use the keychain.
- If you missed that step, the server prints `Warning: macOS is waiting for permission to let telegram-mcp read its keychain items (...)` and your AI app reports the accounts as not connected, pointing to `telegram-mcp-login --web`. Answering **Always Allow** in the dialog that came up during that start works as well; the next start then reads the items.
- A new build can read items an older one saved once you allow it, but it cannot replace or delete them: macOS keeps those changes for the build that created the item, without asking. Logging in again or removing an account on the page after an update may therefore ask again, or leave the old item in the keychain (remove it with Keychain Access, service `telegram-mcp`).
- For tests, `TELEGRAM_MCP_KEYCHAIN_SERVICE` set to a name that starts with `telegram-mcp-test-` makes both programs use that service instead of `telegram-mcp`, so a test never touches your items. Any other value is ignored.
- The keychain keeps the secrets out of the file, so they are not copied by backups, sync tools or a stray `cat`. It does not protect them from other programs that run as you: any of them can run `telegram-mcp` too.

## Chat access

| Variable | Values | Default | Meaning |
|---|---|---|---|
| `TELEGRAM_ALLOWED_CHAT_IDS` | Comma list. Each entry is a marked chat id (`-100123`, kept exactly as written), a username (a leading `@` is optional, case-insensitive), or `<chat>:<topic>` with a positive topic id | Unset (no allowlist) | When it has at least one entry, every tool works only on the listed chats. A `<chat>:<topic>` entry limits that chat to the listed forum topics. A `chat:topic` entry whose topic is not a positive integer matches nothing, and an error is logged at start-up. |
| `TELEGRAM_BLOCKED_CHAT_IDS` | Comma list of marked ids or usernames (`chat:topic` is not understood here) | Unset (no blocklist) | Every tool call that names one of the listed chats fails with an error before anything is sent to Telegram, whether the tool reads or writes. This covers every argument that names a chat or a person: `chat_id`, the source and target of the forward tools, `group_id`, `channel`, `contact_id`, `peer` (the story tools), `user_id` and `user_ids` (members, invitees), `chat_ids`, `send_as`, and saved aliases or usernames that resolve to a listed chat. Joining by an invite link is refused when Telegram shows which chat the link leads to before joining. |
| `TELEGRAM_READ_STATUS_CHAT_IDS` | Comma list of non-zero marked numeric chat ids | Unset (no limit) | Limits `mark_as_read`, `mark_messages_read`, `mark_topic_as_read` and `mark_stories_read` to the listed chats. If the variable is set but empty, or any entry is not a numeric id, those tools refuse every chat. |
| `TELEGRAM_CONTACT_FUZZY` | Boolean | On when unset | Turns on approximate matching of saved aliases and chat names when a chat is named in words. If the variable is set, only `1`/`true`/`yes`/`on` keep matching on. An empty value turns it off. |
| `TELEGRAM_ALIASES_FILE` | File path | `$XDG_STATE_HOME/telegram-mcp/aliases.json`, or `~/.local/state/telegram-mcp/aliases.json` | JSON file where saved chat aliases (name to chat id) are stored. |

## MCP transport

| Variable | Values | Default | Meaning |
|---|---|---|---|
| `MCP_TRANSPORT` | `stdio`, `http`, `sse` (any case) | `stdio` | How the MCP client connects. `http` serves Streamable HTTP on `/mcp`. `sse` (legacy HTTP+SSE) is not supported by this build and stops start-up with a message, before any account connects. Any other value stops start-up (exit status 1). The CLI flag `--transport http` or `--transport sse` overrides it. `--transport stdio` does not override a value set here. The flag itself is case-sensitive. |
| `MCP_HOST` | Host name or IP address | `127.0.0.1` (also when empty) | Address the HTTP transport binds to. The CLI flag `--host` overrides it. Anything other than a loopback address (`127.0.0.0/8`, `::1`, `localhost`) needs `TELEGRAM_MCP_HTTP_TOKEN`; without a token the server refuses to start, so the account is never reachable from the network unauthenticated. |
| `MCP_PORT` | Integer 0 to 65535 | `8765` | Port for the HTTP transport. It is read only when the transport is not `stdio`. An invalid value stops start-up (exit status 1). The CLI flag `--port` overrides it. |
| `MCP_ALLOWED_HOSTS` | Comma list of `Host` header values. `host:*` matches any port. | `127.0.0.1:*`, `localhost:*`, `[::1]:*` | Accepted `Host` headers on `/mcp`. Other hosts get HTTP 421. Protects against DNS rebinding. |
| `MCP_ALLOWED_ORIGINS` | Comma list of origins. `scheme://host:*` matches any port. | `http://127.0.0.1:*`, `http://localhost:*`, `http://[::1]:*`. If `MCP_ALLOWED_HOSTS` is set and this is not, the list is empty. | Accepted browser `Origin` headers on every HTTP route. Others get HTTP 403. With an empty list, every request that carries an `Origin` header is refused. |
| `TELEGRAM_MCP_HTTP_TOKEN` | At least 32 printable ASCII characters, no spaces | Unset (no authentication) | Bearer token required on `/mcp`. Requests without it get HTTP 401. It is read only for the HTTP transports, and an empty value counts as unset. If it is set but too short or contains other characters, start-up fails (exit status 1). Required when `MCP_HOST` is not a loopback address. |
| `TELEGRAM_EXPOSED_TOOLS` | `all`, `read-only` or `none` (any case), optionally followed by `+tool,tool` (expose these too; with `read-only` or `none` only) and then `-tool,tool` (hide these; not with `none`). Examples: `read-only`, `read-only+send_message`, `none+get_me,list_chats`, `all-delete_message,delete_chat_history`. | `all` (also when empty) | Which tools the server offers. `read-only` keeps only the tools marked read-only (`readOnlyHint`), so nothing can be sent, changed or deleted. Hidden tools are left out of `tools/list` and calling one gives "Unknown tool". A malformed value or an unknown tool name stops start-up; the hidden and excluded tools are logged at start-up. |
| `TELEGRAM_TOOL_TIMEOUT_SECONDS` | Number of seconds (decimals allowed) | `55` | Time limit for each tool call. A value of 0 or below removes the limit, and a value that does not parse falls back to 55. It also caps how long the wait tools block (at most 100 s, and 5 s under this limit) and the time budget of `view_video` (3 s under this limit). |
| `TELEGRAM_ALLOWED_ROOTS` | Directory list separated by `;`, `,` or `:`. A Windows drive colon such as `C:\` is not treated as a separator. Quotes are removed and `~` expands to the home directory (`HOME`, else `USERPROFILE`; on Windows `~\Documents` works too). | Unset | Server-side directories the file tools may use, added after any roots given as positional command-line arguments. Missing directories are created. If any root cannot be created or resolved, no server roots are used at all. The setup page writes this list (joined with `;`) from its **Folders** section, and with it `TELEGRAM_ALLOW_SERVER_ROOTS_FALLBACK=1`. Without any roots, the file tools answer that no folders are shared and point to the setup page. |

## Files and media

| Variable | Values | Default | Meaning |
|---|---|---|---|
| `TELEGRAM_SERVER_ROOTS_ONLY` | Boolean | Off | When server roots exist, use only them and never ask the MCP client for its roots. |
| `TELEGRAM_ALLOW_SERVER_ROOTS_FALLBACK` | Boolean | Off | Use the server roots when the client's roots list is empty, fails or times out. Without it, file tools are disabled in those cases. (A client that does not support roots at all always falls back to the server roots.) |
| `TELEGRAM_ROOTS_TIMEOUT_SECONDS` | Number of seconds | `10` | How long to wait for the client's answer to the roots request. A value of 0 or below, or `inf`, waits indefinitely. Empty or unparsable values give 10. |
| `TELEGRAM_DOWNLOAD_SUBDIR` | Directory name | `downloads` | Subdirectory of the first allowed root where files are saved when a tool is given no path. An empty value or `.` saves in the root itself. If the root already has this name, no extra level is added. `download_media` never replaces an existing file: without a path it picks a free name such as `name (1).ext`, and an explicit `file_path` that exists is refused unless the call passes `overwrite=true`. |
| `TELEGRAM_FILE_EXTENSIONS` | `tool:.ext,.ext;tool2:.ext`. A missing leading dot is added. Case-insensitive. | Built-in lists: `send_voice` `.ogg .opus`; `send_sticker` `.webp`; `set_profile_photo` and `edit_chat_photo` `.jpg .jpeg .png .webp`; `preview_custom_emoji` `.webp .png .jpg .jpeg .tgs .webm`. Other tools accept any extension. | Replaces the allowed file extensions for the named tools. A malformed value is ignored without a message, and the built-in lists are used. |
| `TELEGRAM_MEDIA_BASE_URL` | Public base URL of this server, e.g. `https://host:8765` (a trailing `/` is removed) | Unset | When set, `download_media` also returns a signed download URL, and `prepare_upload` returns a signed upload URL (up to 200 MB). The URLs are valid for 1 hour and stop working when the server restarts. They are served by the HTTP transport and use the first server root. |
| `TELEGRAM_VIDEO_MAX_MB` | Number of MiB | `200` | Largest video that `view_video` will download. Empty or unparsable values give 200. |
| `TELEGRAM_LINK_DOMAIN` | Domain name | `t.me` | Domain used to build `https://<domain>/<channel>/<post>` links for forwarded channel posts. An empty value is used as is, which gives an empty domain. |

## Voice transcription

| Variable | Values | Default | Meaning |
|---|---|---|---|
| `TELEGRAM_TRANSCRIBE` | `off`, `on-demand`, `auto` (any case) | `on-demand` | `off` disables `transcribe_voice` and transcription in `view_video`. `on-demand` transcribes only when asked. `auto` also makes the read tools transcribe the voice and video notes they show, within the limits below. Any other value stops start-up. |
| `TELEGRAM_TRANSCRIBE_ENGINE` | `groq`, `openai`, `telegram`, `whisper` (any case) | `groq` | Default transcription engine. `transcribe_voice` can pick another one per call. `telegram` uses Telegram's own transcription, which needs a Premium account. `whisper` is not available in this build: as the default engine it stops start-up (unless `TELEGRAM_TRANSCRIBE=off`), and asking for it in a call returns an error. Any other value stops start-up. |
| `GROQ_API_KEY` | API key | Unset | Key for the `groq` engine. Without it, that engine reports that it is not configured. |
| `TELEGRAM_TRANSCRIBE_GROQ_MAX_MB` | Number of MiB greater than 0 | `25` | Largest audio upload sent to the `groq` engine. A value of 0 or below, or one that does not parse, gives 25. |
| `TELEGRAM_TRANSCRIBE_OPENAI_URL` | Base URL (e.g. `https://api.openai.com/v1`) or the full `.../audio/transcriptions` URL | Unset | Endpoint for the `openai` engine, which works with any server offering the same transcription API. The engine reports that it is not configured until this is set. |
| `TELEGRAM_TRANSCRIBE_OPENAI_API_KEY` | API key | Unset | Key sent to the `openai` engine endpoint. |
| `TELEGRAM_TRANSCRIBE_OPENAI_MODEL` | Model name | `whisper-1` | Model requested from the `openai` engine endpoint. |
| `TELEGRAM_TRANSCRIBE_OPENAI_MAX_MB` | Number of MiB greater than 0 | `25` | Largest audio upload sent to the `openai` engine. Invalid or non-positive values give 25. |
| `TELEGRAM_TRANSCRIBE_LANGUAGE` | Language code, e.g. `en` (lowercased) | Unset (the engine detects it) | Language hint sent to the `groq` and `openai` engines. |
| `TELEGRAM_TRANSCRIBE_TIMEOUT` | Number of seconds greater than 0 | `120` | HTTP timeout for one request to the `groq` or `openai` engine. Invalid or non-positive values give 120. |
| `TELEGRAM_TRANSCRIBE_MAX_VOICES` | Integer | `5` | In `auto` mode, the most notes one read-tool call will transcribe. |
| `TELEGRAM_TRANSCRIBE_MAX_SECONDS` | Integer seconds | `300` | In `auto` mode, the most total audio length one read-tool call will transcribe. |
| `TELEGRAM_TRANSCRIPT_CACHE_DIR` | Directory path | The per-user cache folder: `~/Library/Caches/telegram-mcp/transcripts` on macOS, `$XDG_CACHE_HOME/telegram-mcp/transcripts` or `~/.cache/telegram-mcp/transcripts` on Linux, `%LOCALAPPDATA%\telegram-mcp\transcripts` on Windows | Where the transcript cache file `transcripts.db` is kept. When set, the cache goes into a `telegram-mcp-transcripts` folder inside the given directory; the given directory itself is created if missing but its permissions are left alone. The cache folder is set to mode 0700 and the file to 0600. |

## Rate limits and timeouts

| Variable | Values | Default | Meaning |
|---|---|---|---|
| `TELEGRAM_FLOOD_SLEEP_THRESHOLD` | Integer seconds | `60` | When Telegram asks the client to wait (flood wait) for up to this many seconds, the client waits and retries without reporting it. Longer waits are returned as errors. A negative value is treated as 0, so every flood wait is returned. A value that is not an integer (including decimals) gives 60, with a warning. |
| `TELEGRAM_FLOODGATE` | Boolean. `0`/`false`/`no`/`off` turn it off. | On | Local rate limiter and circuit breaker that holds back tool calls before Telegram has to limit them. Unrecognised values keep it on and log a warning. |
| `TELEGRAM_RESOLVE_PHONE_MAX_PER_DAY` | Integer 0 to 10000 | `0` (no limit) | Most `resolve_phone` lookups allowed in any 24-hour window. If the value is outside the range, `resolve_phone` refuses to run until it is fixed. |
| `TELEGRAM_RESOLVE_PHONE_MIN_INTERVAL_SECONDS` | Number of seconds, 0 to 86400 | `0` (no limit) | Shortest gap allowed between two `resolve_phone` lookups. If the value is outside the range, `resolve_phone` refuses to run until it is fixed. |
| `TELEGRAM_RESOLVE_PHONE_STATE_FILE` | File path | Unset (the count is kept in memory for this process only) | File where `resolve_phone` lookup times are stored, so the limits above hold across restarts and between processes. It is locked through `<path>.lock`. If the file is damaged or cannot be written, lookups are refused. |
| `TELEGRAM_CONNECTION_CHECK_INTERVAL` | Number of seconds | Unset (off) | If set to a positive number, every account makes a round trip to Telegram at this interval and reports failures and recoveries. Values under 30 are raised to 30 and values over a week are lowered to a week. While checks keep failing, the delay doubles, up to 300 s or the interval itself if that is larger. |
| `TELEGRAM_CATCH_UP_INTERVAL` | Number | Unset | Has no effect. Missed updates are fetched after every reconnect and gap anyway. Setting it logs one warning at start-up saying it is ignored. |
| `TELEGRAM_SESSION_LOCK` | `exclusive`, `shared` (any case) | `exclusive` | How the per-session lock file is taken. `exclusive` lets only one process on the host connect a given session. `shared` lets several processes share it, but never alongside an exclusive holder. Any other value stops start-up. |
| `TELEGRAM_LOCK_GRACE_SECONDS` | Number of seconds | `20` | How long a new process waits for another process to release a session lock before it gives up. A value of 0 or below makes one attempt only. `inf` or `nan` waits indefinitely. Unparsable values give 20. |

`TELEGRAM_TOOL_TIMEOUT_SECONDS` and `TELEGRAM_ROOTS_TIMEOUT_SECONDS` are listed under MCP transport and Files and media.

## Proxies

Each proxy variable is looked up first as `TELEGRAM_PROXY_<NAME>_<LABEL>` (label in upper case), then as `TELEGRAM_PROXY_<NAME>`. That gives each account its own proxy, with a shared fallback. Empty values count as unset. A broken proxy configuration stops start-up; the program never silently falls back to a direct connection. `telegram-mcp-login` reads the same variables.

| Variable | Values | Default | Meaning |
|---|---|---|---|
| `TELEGRAM_PROXY_TYPE` (`_<LABEL>`) | `socks5`, `socks4`, `http`, `mtproxy` (any case) | Unset (direct connection) | Turns on a proxy of this type. Any other value is an error. |
| `TELEGRAM_PROXY_HOST` (`_<LABEL>`) | Host name or IP address | None | Proxy host. Required when a type is set. |
| `TELEGRAM_PROXY_PORT` (`_<LABEL>`) | Integer 1 to 65535 | None | Proxy port. Required when a type is set. Values that are not integers, or are outside the range, are errors. |
| `TELEGRAM_PROXY_USERNAME` (`_<LABEL>`) | String | Unset | Username for `socks5` or `http` (used only together with a password). For `socks4` it is sent as the user id. |
| `TELEGRAM_PROXY_PASSWORD` (`_<LABEL>`) | String | Unset | Password for `socks5` or `http`. Used only when a username is also set. |
| `TELEGRAM_PROXY_RDNS` (`_<LABEL>`) | Boolean | True | For `socks5` and `socks4`, whether the proxy resolves host names. |
| `TELEGRAM_PROXY_SECRET` (`_<LABEL>`) | MTProxy secret in hex or base64. A `dd` prefix means secure mode and an `ee` prefix means fake-TLS with a domain. | None | Secret for `mtproxy`. Required for that type. A malformed secret is reported at start-up. |

## Events and logs

| Variable | Values | Default | Meaning |
|---|---|---|---|
| `TELEGRAM_EVENT_FEED` | Boolean | Off | Starts the incoming-message feed on its own when the first incoming private message from a person (not a bot) arrives. The feed can also be turned on and off with tools. |
| `TELEGRAM_EVENT_FEED_FILE` | File path | `$XDG_STATE_HOME/telegram-mcp/incoming_feed.jsonl`, or `~/.local/state/telegram-mcp/incoming_feed.jsonl` | File the incoming feed appends to, one JSON line for each chat that has gone quiet. It is created with mode 0600. Parent directories are created only for the default path. |
| `TELEGRAM_EVENT_LOG_SIZE` | Integer, 0 or more | `2000` | Number of recent message events kept in memory for `wait_for_events`. `0` turns the log off. Invalid values give 2000, with a warning. |
| `TELEGRAM_AUDIT_LOG` | File path (a relative path is resolved against the working directory) | `telegram_audit.log` in the per-user state folder: `$XDG_STATE_HOME/telegram-mcp` or `~/.local/state/telegram-mcp` on Linux and macOS, `%LOCALAPPDATA%\telegram-mcp` on Windows | File that gets one JSON line, with no message text, for each `delete_message`, `delete_chat_history` and `delete_messages_bulk` call. On Unix it is created with mode 0600 (and folders the server creates for it with 0700). A failure to write it never fails the tool; the first failure is logged as a warning. |
| `TELEGRAM_LOG_FORMAT` | `json`, `pretty` (any case) | `pretty` | Format of log lines on stderr. Any value other than `json` gives `pretty`. |
| `RUST_LOG` | Log filter directive, e.g. `info`, `debug`, `warn` | `info` | Which log levels are written to stderr. |

## Client identity and misc

| Variable | Values | Default | Meaning |
|---|---|---|---|
| `TELEGRAM_DEVICE_MODEL` | String | `PC 64bit` (`PC 32bit` on 32-bit builds) | Device model reported to Telegram when connecting. It shows in the account's list of active sessions. Empty values are ignored. The login tool reads it too. |
| `TELEGRAM_SYSTEM_VERSION` | String | OS name (`macos`, `linux`, `windows`, ...) | Operating system version reported to Telegram. Empty values are ignored. The login tool reads it too. |
| `TELEGRAM_APP_VERSION` | String | The program's version | Application version reported to Telegram. Empty values are ignored. The login tool reads it too. |
| `TELEGRAM_LANG_CODE` | Language code | `en` | Client language reported to Telegram. Empty values are ignored. The login tool reads it too. |
| `TELEGRAM_SYSTEM_LANG_CODE` | Language code | `en` | System language reported to Telegram. Empty values are ignored. The login tool reads it too. |
| `TELEGRAM_MCP_NO_UPDATE_CHECK` | Boolean | Off | When on, the setup page does not ask GitHub for the latest release. Otherwise it asks once each time the page loads (3-second limit, any failure is ignored) and shows the install command when a newer version exists. Only the setup page checks; the server never does. The login tool reads it from the environment or the settings file. |
| `TELEGRAM_TEST_DC` | Boolean | Off | Connects to Telegram's test servers instead of production. The login tool reads it too. |
| `HOME` | Directory | From the OS | Home directory. It is used for `~` in allowed roots, the lock directory `~/.local/state/telegram-mcp/locks`, the default alias, feed and audit files, the transcript cache, and the default settings file. |
| `USERPROFILE` | Directory | From the OS | Used as the home directory when `HOME` is unset (mainly on Windows): for the lock directory, the default alias, feed and audit files, the transcript cache and the login setup page. |
| `LOCALAPPDATA` | Directory | From the OS | On Windows, base of the transcript cache and the default audit log (`%LOCALAPPDATA%\telegram-mcp`). Also used for the default alias and feed files when neither `HOME` nor `USERPROFILE` is set. |
| `XDG_STATE_HOME` | Directory | `~/.local/state` | Base directory for the default alias file, incoming-feed file and (outside Windows) audit log. (The lock directory always uses `~/.local/state`.) |
| `XDG_CACHE_HOME` | Absolute directory | `~/.cache` | On Linux and other Unix systems except macOS, base directory of the transcript cache. |
| `XDG_CONFIG_HOME` | Directory | `~/.config` | Base directory for the default settings file on non-Windows systems. The login setup page also uses it on Linux to find MCP client configuration files. |
| `APPDATA` | Directory | From the OS | On Windows, base directory for the default settings file and for MCP client configuration files on the login setup page. |
| `PATH` | Search path | From the OS | Searched for the `ffmpeg` and `ffprobe` programs that `view_video` needs. The login setup page also uses it to detect installed MCP client programs. |
| `TMPDIR` | Directory | System temp directory | Where `view_video` creates its temporary working directory (mode 0700, deleted afterwards). |

Not listed: `TELEGRAM_MCP_DOTENV_APPLIED`, which the program sets internally when it restarts itself to apply `.env`.
