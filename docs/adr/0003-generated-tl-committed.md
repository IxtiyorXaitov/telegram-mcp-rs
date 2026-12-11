# ADR-0003: Generated TL code is committed

Status: accepted (2026-12-11)

`tl-gen` is a normal binary; its output is committed into `tl-api`/`tl-mtproto`. Builds do not run
the generator (faster, reproducible) and layer upgrades are reviewable as diffs. CI runs
`tl-gen --check`.
