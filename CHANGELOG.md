# Changelog

## Unreleased

### Added

- `TELEGRAM_STORE_PASSPHRASE` encrypts file-backed session stores with a key derived from a
  passphrase (Argon2id), so no key has to be kept on disk. It was refused at start-up before.

## 0.4.0 - 2026-12-17

More systems, a setup page that does more, and fixes found by a new set of tests that run every
tool against a scripted Telegram server.

### Added

- Downloads for macOS on Intel, static Linux builds (x86_64 and ARM64) for Alpine and for
  systems with glibc older than 2.39, and Windows on ARM64.
- Setup page:
  - A "Disconnect" button for each connected app.
  - A "Folders" section to choose the folders the assistant may read and save files in.
  - The chat picker loads every chat, 100 at a time, and searches older chats by name or
    username.
  - A notice when a newer release exists. `TELEGRAM_MCP_NO_UPDATE_CHECK=1` turns it off.
- `telegram-mcp-login --uninstall` removes the app entries, keychain items and settings file
  that telegram-mcp created, and lists what is left to delete by hand.

### Changed

- The install script picks the Intel Mac build, and on Linux the static build when the glibc
  build cannot run.
- The Windows installer supports ARM64 and can update while telegram-mcp or the setup page is
  running.
- Both install scripts say clearly when `TELEGRAM_MCP_VERSION` names a release that is no longer
  published or that has no build for the system. `0.4.0` works as well as `v0.4.0`.
- App config files keep their comments and trailing commas, the first `.bak` copy is kept, and
  files are written in one step.
- Tool refusals and failures are marked as errors, and most start with "Error: ".
- On Windows, the settings file, session store and store key file are limited to the current
  user.
- The setup page refuses to add an account with a different API ID or hash than the accounts
  already saved, because the server uses one pair for all of them.
- The file tools' refusal when no folders are shared explains what to do in plain words.

### Fixed

- `add_contact` by username adds the user the username belongs to.
- `download_media` refuses an existing `file_path` without `overwrite` before downloading.
- Dates after 2038-01-19 (`schedule_date`, a poll's `close_date`, `until_date`) are refused
  instead of being changed without a word.
- `delete_chat_history` keeps deleting until Telegram reports nothing left and says how many
  messages it deleted. It now works in supergroups; broadcast channels are refused with a pointer
  to `delete_messages_bulk`.
- `create_group` explains Telegram's PEER_FLOOD limit.
- `transcribe_voice` with the Telegram engine on an account without Premium returns a clear error.
- `get_poll_results` returns the error, or marks older counts as stale, when it cannot refresh
  them.
- `get_folder_snapshot` says why a snapshot cannot be taken.
- `edit_chat_photo` refuses a target that is not a group before uploading the photo.
- Windows:
  - File tools accept paths with short names such as `C:\PROGRA~1\...`.
  - Allowed roots and client roots match paths written with other letter case, `/`, or short
    names, and paths are shown as `C:\...`.
  - Client roots sent as `file:///c%3A/...` work, and `file:///C:` means the drive root.
  - `~` in `TELEGRAM_ALLOWED_ROOTS` expands from `USERPROFILE` when `HOME` is not set.
  - Opening a session store from an older version no longer fails with "Access is denied".
  - A refused second start names the process holding the session again.

## 0.3.1 - 2026-12-17

### Fixed

- After an update on macOS, the server no longer hangs at start-up while macOS asks whether the
  new build may read its keychain items. It waits at most 5 seconds; accounts that are still
  waiting show as not connected, and their tools say to run `telegram-mcp-login --web` once and
  choose "Always Allow".
- The setup page reads the saved keychain items when it opens, so the macOS question comes up
  while you are at the page. It explains the question and can try again if access was denied.
- `install.sh` reminds macOS users whose secrets are in the keychain to open
  `telegram-mcp-login --web` once after an update.
- The message for missing API credentials points to `telegram-mcp-login --web`.

## 0.3.0 - 2026-12-16

45 new tools, for 206 in all, and more options on the existing ones.

### Added

- Stories: `get_stories`, `get_story`, `download_story_media`, `post_story`, `edit_story`,
  `delete_stories`, `pin_stories`, `get_story_viewers`, `react_to_story`, `mark_stories_read`.
- Messages: `translate_messages`, `get_unread_mentions`, `get_unread_reactions`,
  `get_post_comments`, `get_poll_results`, `get_message_read_time`, `get_media_counts`,
  `get_message_views`, `send_scheduled_now`, `reschedule_message`, `send_location`, `send_dice`.
- Saved Messages: `list_saved_dialogs`, `get_saved_history`, `list_saved_tags`.
- Groups and invite links: `list_join_requests`, `handle_join_requests`, `list_invite_links`,
  `edit_invite_link`, `delete_invite_link`.
- Chats: `pin_chat`, `mark_chat_unread`, `set_auto_delete`, `report_spam`,
  `get_notify_settings`, `get_similar_channels`.
- Shared folders: `export_folder_invite`, `join_folder_invite`, `leave_shared_folder`.
- Account and contacts: `list_sessions`, `terminate_session` (it will not end the session the
  server uses), `set_username`, `get_contact_birthdays`, `get_top_peers`, `get_contacts_online`.
- New options:
  - `search_messages` and `list_messages`: media type, sender and date filters.
  - `search_global`: media type, date and chat type filters.
  - `get_history` and `get_messages`: `offset_date`.
  - `send_message`: `no_link_preview`, `protect_content`, `schedule_date` and `send_as`.
  - Forwards: `drop_captions`, `protect_content` and `schedule_date`.
  - `edit_message`: `no_link_preview`.
  - `get_participants`: member filters and name search.
  - `get_message_reactions`: a reaction filter and paging.
  - Invite links: expiry, usage limit, join requests and a title.
  - `mute_chat`: a duration and message previews.
  - `get_privacy_settings` and `set_privacy_settings`: every privacy setting, including its
    main rule.
  - `update_profile`: birthday and personal channel.

### Fixed

- `create_poll` quizzes: the correct answer and explanation are sent, and Telegram accepts the
  quiz.
- A search with a media filter and a start date but no text found nothing.

## 0.2.0 - 2026-12-16

This release tightens privacy and safety. Some defaults change; read "Changed" before you
update.

### Added

- On macOS and Windows the setup page keeps the session and the API hash in the system keychain
  (Keychain or Credential Manager). The settings file holds only `@keychain` for them. Older
  files move over the next time the page saves anything. On Linux, or when the keychain cannot
  be used, they stay in the private settings file as before.
- "Log in again" on the setup page for an account whose session no longer works. The account
  keeps its name.
- `TELEGRAM_EXPOSED_TOOLS` works: `read-only` exposes only the tools that read, `none+a,b` only
  the ones listed, and `-x,y` hides the ones listed.
- `telegram-mcp --version`.
- `download_media` takes `overwrite`.

### Changed

- Blocked chats (`TELEGRAM_BLOCKED_CHAT_IDS`) now refuse every tool, writes included, before
  anything is sent to Telegram. Before, writes ran and only their reply was hidden.
- While the per-user settings file exists, a `.env` in the folder the server starts in can no
  longer set accounts, API credentials, chat limits, exposed tools, file folders, transcription
  endpoints and keys, or HTTP settings. The server names the values it ignored. A setup that
  uses only a project `.env` works as before. `telegram-mcp-login` follows the same rule.
- The HTTP transport refuses to listen on an address other than localhost without
  `TELEGRAM_MCP_HTTP_TOKEN`.
- One account that cannot connect no longer stops the server. The others start, the failed one
  is retried in the background, and its tools say what is wrong and how to fix it. A logged-out
  session now says to run `telegram-mcp-login --web`.
- Removing an account on the setup page logs it out on Telegram first. If Telegram cannot be
  reached, the page offers to remove it from this computer only.
- `download_media` no longer replaces an existing file: a given `file_path` that exists is
  refused unless `overwrite` is true, and a generated name becomes `name (1).ext`.
- Voice transcripts are cached in the per-user cache folder instead of `./data/transcripts`, so
  they never land in a project folder. Old cached transcripts are not moved.
- The delete audit log moved to the per-user state folder and is readable by you only.
- `wait_for_new_message` and `wait_for_settled_message` share the time limit of
  `wait_for_events`.
- `MCP_TRANSPORT=sse`, `TELEGRAM_STORE_PASSPHRASE` and `TELEGRAM_TRANSCRIBE_ENGINE=whisper`, which
  this build cannot honour, now stop start-up with a clear message.
- The server reports its real version to clients.
- The account name `default` is reserved for the main account on the setup page.
- The settings file path moved to a collapsed "Advanced" section of the setup page.

### Fixed

- Saving chat access on the setup page no longer drops `@username` and `chat:topic` entries
  written by hand.
- Settings values with backslashes or quotes read back exactly as written.
- File tools that refuse a path now report it as an error.
- Very large timeouts and intervals no longer overflow.
- A relative `TELEGRAM_SESSION_NAME` is found by its `.redb` file.
- An empty `TELEGRAM_EXPECTED_USERNAME_<LABEL>`, `MCP_HOST` or `TELEGRAM_MCP_HTTP_TOKEN` counts
  as unset.
- On Windows, aliases, the event feed and the cache work without `HOME`.

## 0.1.5 - 2026-12-16

### Changed

- Every tool now states all four MCP hints (`readOnlyHint`, `destructiveHint`,
  `idempotentHint`, `openWorldHint`) instead of leaving some to their defaults, so clients and
  tool directories that read them literally see what each tool does. No tool changed whether it
  counts as read-only.

## 0.1.4 - 2026-12-12

- Official builds use project credentials for QR and phone login. Developer mode accepts a custom Telegram application.

## 0.1.3 - 2026-12-12

### Fixed

- Fresh web setup shows the login method chooser before asking for API credentials, and
  continues with the chosen method after credentials are entered. Users can go back to change
  their choice.

## 0.1.2 - 2026-12-12

### Changed

- The web setup asks users to choose QR code or phone number login before starting a login,
  including when adding another account.

## 0.1.1 - 2026-12-12

### Added

- One-line installers: `curl -fsSL https://tgmcp.github.io/install.sh | sh` on macOS and
  Linux, `irm https://tgmcp.github.io/install.ps1 | iex` on Windows. Both check the download
  against the release's checksums.

### Changed

- The Linux release archives are much smaller: debug line tables are no longer kept inside the
  shipped binaries. Panic backtraces still name the functions.
- Release notes start with download links for each system and the setup command.
- The README covers installing, the setup page, connecting each app by hand, the tools and
  privacy; `docs/configuration.md` lists every setting with its default.
- The site moved to https://tgmcp.github.io/ and was redesigned around a working example of
  the assistant in a chat; the old address redirects there. Shared links show a preview card.

### Fixed

- `TELEGRAM_ROOTS_TIMEOUT_SECONDS=inf` (or any value too large for a timer) no longer crashes
  the server on the first file tool; it waits for the client's answer without a limit.

## 0.1.0 - 2026-12-12

### Added

- A new app icon, used by the setup page, the site and the README, and a redesigned site.
- `telegram-mcp-login --web` serves a setup page on `127.0.0.1`: log in by QR code or phone
  number, choose the chats the assistant may use, and connect Claude Desktop, Claude Code,
  Cursor, Codex, VS Code or Windsurf. The page is built into the binary and makes no outside
  requests.
- Settings can live in one per-user file, `~/.config/telegram-mcp/.env` (or the file in
  `TELEGRAM_MCP_ENV_FILE`), which the server and `telegram-mcp-login` read after `./.env`.
- `telegram-mcp-login --qr` draws the QR code in the terminal. Telegram only accepts the login
  link scanned from Settings > Devices, so printing the link alone was not enough.
- The server reads `.env` from its working directory, like `telegram-mcp-login`; variables
  already in the environment take precedence.
- `TELEGRAM_TEST_DC=1` points the server and `telegram-mcp-login` at Telegram's test servers.

### Fixed

- The client opens its connection again on the next call after a network outage that outlasted
  the reconnect attempts; before, the server stayed offline until it was restarted. While
  Telegram cannot be reached, tools say so instead of returning a bare error code.
- `get_contact_ids` works again: Telegram now sends contact ids as 64-bit numbers although the
  schema still declares 32-bit ones, and both are read.
- `get_privacy_settings`, `get_user_status` and `get_media_info` return JSON instead of a raw
  dump of the Telegram object (which also exposed access hashes and file references).
- Refusals written by the tools themselves (`Error: ...`) and the local flood gate's
  `Rate limit exceeded` reply are flagged with `isError: true` as well.
- Error messages meant for the caller (for example from file and transcription checks) are
  shown instead of a bare `An error occurred (code: ...)`.
- `get_full_chat` on a person says to use `get_full_user`; `get_send_as` explains that the chat
  has no send-as identities instead of `PEER_ID_INVALID`.
- `edit_forum_topic` can rename and close (or hide) a topic in one call; Telegram needs those
  as separate requests and refused the combined one with `TOPIC_CLOSE_SEPARATELY`.
- `create_group` names the users Telegram did not add because of their privacy settings.
- `get_chat` and `press_inline_button` no longer add an empty `results` list to their object.
- Stopping the server no longer logs the entity cache warm-up and update fetch as failed when
  they were only cut short by the shutdown.
- `import_contacts` and `set_bot_commands` declare their list items as objects; anything else
  is rejected with a clear message instead of reaching the tool.
- Telegram errors are reported by their Telegram name and meaning (`PREMIUM_ACCOUNT_REQUIRED: A
  premium account is required to execute this action`) instead of an internal class name, and
  login errors name the TL method that failed (`auth.signIn`).
- Tool replies that report a failure (a Telegram error, a privacy refusal, a rejected value)
  are returned with `isError: true`, so clients can tell them from results. The text is
  unchanged.
- Argument errors read as one line per argument, e.g. `chat_id: Input should be a valid integer
  or a valid string (got a boolean)`, instead of listing every union member with internal type
  labels and a literal dump of the input.
- Message ids stay monotonic when the clock offset is corrected backwards; a new session is
  started instead of reusing lower ids.
- Containers hold at most 100 messages, never 101.
- When the server reports an answer we never received (`msg_detailed_info`), it is requested
  again with `msg_resend_req` instead of being acknowledged and lost.
- `bad_msg_notification` 32/33 start a new session and resend everything in flight.
- Acknowledgements are flushed on their own after a few seconds instead of waiting for the next
  outgoing request.
- `initConnection` is sent before anything else on every new connection, including after a
  reconnect.
- The per-call flood threshold is honoured when a fresh `FLOOD_WAIT` arrives, not only for
  remembered waits.
- Update deadlines are reset for every entry that receives updates, so idle checks no longer
  run every 15 minutes while updates are flowing.
- Session strings with missing base64 padding, the standard alphabet or stray whitespace are
  accepted; an empty `TELEGRAM_SESSION_STRING` is reported as an error instead of silently
  starting a logged-out session.
- Markdown and HTML unparsing no longer fails when an entity boundary splits a UTF-16
  surrogate pair (an emoji); the broken halves become U+FFFD.
- A custom emoji id or `tg://user?id=` id that does not fit in 64 bits is rejected or dropped
  while parsing instead of failing later when the message is sent.
- An allowlist or blocklist entry of more than 4,300 digits is treated as a chat name instead of
  making the server fail on an integer string length limit.
- Reading a file whose path cannot be resolved for a reason other than "not found" (a component
  that is a file, a symlink loop, missing permission) returns `File not found: <path>` instead of an
  unhandled exception; a failing `mkdir -p` when writing returns `Directory not writable: <dir>`.
- A message entity that splits an emoji no longer fails the whole tool when its text is extracted.
- A malformed MTProxy secret in `TELEGRAM_PROXY_*` is rejected at startup instead of on the
  first connection attempt.
- The full TCP transport fails the connection on a bad CRC or sequence number, and the
  obfuscation header avoids every reserved prefix, not only some of them.
- Updates of the chat whose difference is being applied (edits, deletes, reads) are delivered
  instead of being dropped.
- `get_contact_chats` lists the groups shared with the contact; before, it called a client
  method that does not exist and so never listed any.
- `get_full_user` reports a user's personal channel as `https://t.me/<username>` when it has
  one, instead of looking the channel id up as a user and always falling back to the bare id.
- `export_chat_history` no longer writes `None` into `chat_title` for a user without a first
  or last name.
- A channel block inside a rich message no longer reports the channel's avatar as a `photo`.
- `import_chat_invite` and `join_chat_by_link` read the joined chat from the layer 237 answer
  and reply `Successfully joined chat: <title>` instead of always falling back to
  `Joined chat via invite hash.`.
- `get_invite_link` skips two fallbacks that could never succeed (one called a
  missing method, the other read a missing field); the reply is unchanged, one request less.
- `update_folder` refuses a title entity whose fields have the wrong type with
  `Error: invalid title entity fields.` instead of failing later while building the request.
- `invite_to_group` never reports a negative "already a participant" count.
- `resolve_phone` turns off flood sleeping for its own request only instead of lowering the
  limit for the whole client while the lookup runs.
- `inspect_document` keeps going when one PDF page cannot be read (that page gives no text)
  instead of answering `Error reading PDF.` for the whole document.
- A malformed `TELEGRAM_MCP_HTTP_TOKEN` stops the server before it connects to Telegram, with
  the same message, instead of failing later with a traceback while the HTTP app is built.
- Start-up stops at the first account that fails, and on shutdown each client gets at most ten
  seconds to disconnect before its session lock is released.
- In-memory sessions (`:memory:` and string sessions without an auth key) take no session lock;
  before, a lock file was created for them that nothing else could ever contend for.
