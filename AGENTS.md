# Agent Guidelines for `shelf`

## Shared Working Tree & Orientation
- Run `git rev-parse --show-toplevel && git status -sb` before editing. Stage only explicit paths you touched; never run `git add -A`, `git stash`, or revert another agent's dirty files.
- Read [shelf-plan.md](shelf-plan.md) for the active architecture, crate dependency rules, and phase checklist. Reference the phase in commits (`feat(phase-1): ...`).
- Never commit personal clipboard history, Paste database backups, or private user payloads into Git.

## Crate Boundaries (Strict DAG)
- `shelf-protocol`: pure wire, storage, and sync-journal contract types. Zero OS, UI, SQLite, or async deps. `#![forbid(unsafe_code)]`.
- `shelf-core`: deterministic content recogniser, search query parser, dedup, secret filter, and op-log merge rules. Depends only on `shelf-protocol`. `#![forbid(unsafe_code)]`.
- `shelf-store`: SQLite WAL + FTS5 + content-addressed Zstd blob store + WebP thumbnail cache + `sync_ops` journal. Depends on `shelf-protocol` and `shelf-core`. `#![forbid(unsafe_code)]`.
- `shelf-platform`: portable OS traits + deterministic `fake` backend + target-gated OS adapters (`macos`, future `linux`). The only workspace crate permitted to contain `unsafe` FFI (`undocumented_unsafe_blocks = "deny"`).
- `shelf-cli`: agent-first `shelf` CLI + `shelf mcp serve` stdio MCP server (Phase 4). Zero Rune/GUI deps, `#![forbid(unsafe_code)]`, bounded inline outputs, and explicit `AgentPolicy` privacy boundaries.
- `shelf-migrate`: read-only importer for Setapp Paste backups/live stores. Never mutates source DBs.
- `shelf-desktop`: Anomaly Rune native UI binary. `#![forbid(unsafe_code)]`. Only `sync_bridge.rs` may name `tokio`; `iroh` stays behind `shelf-sync`.
- `shelf-climb`: made-up history, timing samplers and work budgets. Never shipped, and nothing depends on it.

## Local Builds & Quality Gates (Ohm)
- Run `RUSTUP_TOOLCHAIN=ohm make check` for local dev loops (`pins`, `path-deps`, `fmt`, `clippy`, `test`).
- `make fmt` is check-only; use `make fmt-fix` to rewrite formatting.
- Keep stock Rust (`1.100.0`) for release builds, app installs (`make install`), and CI.
- `make climb AREA=search` times one area against the baseline. `make check` fails if a change does more work than `perf/budget.json` allows.
- Run `make hooks` once to activate `.githooks/pre-commit`.
- Keep all `fairly-certain/rune` pins at one exact 40-char SHA matching `somewhere-desktop` so Ohm's shared build cache (`~/.cache/ohm-build-dir`) hits cleanly.
