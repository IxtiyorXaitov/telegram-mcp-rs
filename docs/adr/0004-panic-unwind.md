# ADR-0004: `panic = "unwind"` in release

Status: accepted (2026-12-11)

A panicking tool must not take down the server and every account with it. Panics are caught at the
tool boundary. The small cost versus `abort` is accepted for durability.
