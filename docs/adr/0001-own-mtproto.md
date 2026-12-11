# ADR-0001: Own MTProto client in Rust

Status: accepted (2026-12-11)

The server talks to Telegram through its own MTProto client written in Rust. Owning the protocol
layer gives full control over message ids, session state and import of existing session strings
and `.session` files, allows per-request `send_as`, and keeps int64 document ids intact. There is no
C++ FFI: the whole stack is memory safe and the workspace can `forbid(unsafe_code)`.
