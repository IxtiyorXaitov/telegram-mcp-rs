# Contributing

Design decisions are recorded in `docs/adr/`.

## Short version
- Toolchain is pinned in `rust-toolchain.toml` (edition 2024, stable only). Tokio stays on the LTS line (`~1.53`).
- Dependencies are declared once in `[workspace.dependencies]` with `default-features = false`.
- `unsafe` is forbidden. No `unwrap`/`expect`/`panic!` outside tests.
- Nothing may write to stdout: it is the MCP stdio channel. Log with `tracing`.
- Code that parses network bytes must not panic: use `get()` and `checked_*`.
- Protocol cores (`tl-*`, `tg-crypto`, `tg-mtproto`, `tg-updates`) are sans-IO: no tokio, clock and RNG are injected.
- Generated TL code is committed; regenerate with `cargo run -p tl-gen`.

## Before pushing
```
cargo fmt --all --check
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo nextest run --workspace --locked
cargo deny check
```

## Branches
git-flow: `main` (releases), `develop` (integration), `feature/*`, `release/*`, `hotfix/*`.

## CI
`ci-ok` is the check to require. It also builds every release target, so a tag never meets a
build that fails. When a macOS or Windows job fails only because GitHub never assigned it a
runner, rerun the failed jobs: `gh run rerun <run-id> --failed`.

## Web login in distributed builds

Set the GitHub Actions secrets `TGMCP_APP_ID` and `TGMCP_APP_HASH` to the Telegram app
registered for this project before building a release. These values are embedded in the
distributed login executable and can be extracted from it. With this pair, first-time
users can choose QR or phone login without entering developer credentials. Local settings
take precedence. Builds without the pair retain the manual credentials form.
