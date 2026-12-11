# ADR-0002: Memory-first state persisted in redb

Status: accepted (2026-12-11)

All hot data lives in RAM; redb (pure Rust, ACID, MVCC, checksummed COW B+trees) provides durability.
Critical writes use `Durability::Immediate` with two-phase commit; cache writes are group-committed.
SQLite is used only by the one-shot `.session` importer.
