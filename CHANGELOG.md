# Changelog

## Unreleased


Every entry here is an explicit exception in the parity test suite.

- Message ids stay monotonic when the clock offset is corrected backwards; a new session is
  started instead of reusing lower ids.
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
