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
- Updates of the chat whose difference is being applied (edits, deletes, reads) are delivered
  instead of being dropped.
