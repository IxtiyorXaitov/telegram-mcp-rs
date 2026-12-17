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

## Tests against a scripted Telegram
- `tg-client` has a `testkit` feature (enable it only from `[dev-dependencies]`): `MockTelegram`
  answers requests by schema name with JSON (`tg.on("messages.deleteMessages", &json!({...}))`),
  records what was sent (`tg.sent_once("messages.deleteMessages")`), and `testkit::client`
  builds a logged-in client over it. Nothing touches the network.
- `crates/tg-tools/tests/e2e` calls tools by name through the real registry with one mocked
  account. The `sandbox` test runs them in a child process whose home, state, cache and
  allowed roots are temporary folders; the tests themselves are marked ignored so they never
  run outside it. `E2E_FILTER=messages:: cargo test -p tg-tools --test e2e` runs a subset and
  prints its output.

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
