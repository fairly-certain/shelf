# Agent Guidelines for `shelf`

## Shared Working Tree & Orientation
- Run `git rev-parse --show-toplevel && git status -sb` before editing. Stage only explicit paths you touched; never run `git add -A`, `git stash`, or revert another agent's dirty files.
- Follow the crate boundaries, performance ratchets, and architectural invariants below. Reference the phase in commits (`feat(phase-1): ...`, `perf(phase-1): ...`).
- Never commit personal clipboard history, Paste database backups, or private user payloads into Git.

## Crate Boundaries (Strict DAG)
- `shelf-protocol`: pure wire, storage, and sync-journal contract types. Zero OS, UI, SQLite, or async deps. `#![forbid(unsafe_code)]`.
- `shelf-core`: deterministic content recogniser, search query parser, dedup, secret filter, and op-log merge rules. Depends only on `shelf-protocol`. `#![forbid(unsafe_code)]`.
- `shelf-store`: SQLite WAL + FTS5 + content-addressed Zstd/inline blob store + streaming PNG thumbnailer + tiered hot/cold `MemIndex` + `sync_ops` journal. Depends on `shelf-protocol` and `shelf-core`. `#![forbid(unsafe_code)]`.
- `shelf-platform`: portable OS traits + deterministic `fake` backend + target-gated OS adapters (`macos`, `linux`) + OS heap trim (`memory.rs`). The only workspace crate permitted to contain `unsafe` FFI (`undocumented_unsafe_blocks = "deny"`).
- `shelf-cli`: agent-first `shelf` CLI + `shelf mcp serve` stdio MCP server + `shelf.sock` read/write RPC client. Zero Rune/GUI deps (enforced statically by `scripts/check-perf-guards.py`), `#![forbid(unsafe_code)]`, bounded inline outputs, and explicit `AgentPolicy` privacy boundaries.
- `shelf-migrate`: read-only importer for Setapp Paste backups/live stores. Never mutates source DBs.
- `shelf-desktop`: Anomaly Rune native UI binary. `#![forbid(unsafe_code)]`. Only `sync_bridge.rs` may name `tokio`; `iroh` stays behind `shelf-sync`.
- `shelf-climb`: made-up history, timing samplers, and deterministic work budgets (`perf/budget.json`). Never shipped, and nothing depends on it.

## Performance Ratchet & Static Guards
- **Deterministic work budgets (`perf/budget.json`):** `crates/shelf-climb/tests/budget.rs` runs on every `make check` and fails if SQLite search steps/sorts, `MemIndex` heap/search allocations, clipboard capture allocations/disk flushes, or WAL folds regress past budget. After making code faster or leaner, run `make climb-budget` and commit the tighter `perf/budget.json` in the same PR/commit.
- **Paired wall-clock hill-climbing:** use `make climb AREA=<area> OLD=<baseline_dir> NEW=target/release` (alternating rounds on the same machine) to prove real speedups before keeping them. Record kept/thrown attempts via `make climb-keep` / `make climb-log`.
- **Static compile-time guards (`clippy.toml`):** `std::thread::sleep`, `Instant::now`, `SystemTime::now`, raw `std::fs::{write,rename,copy,File::create,OpenOptions::open}`, raw `File::{sync_all,sync_data}`, raw `rusqlite::Connection::open*`, `Command::new`, `thread::spawn`, `tokio::runtime::Runtime::new`, and `image::load_from_memory` are disallowed outside explicit `#[expect(clippy::disallowed_methods, reason = "home(<class>): <why>")]` owners (`allow-unwrap/expect-in-tests = true`; `bash lint/planted/check.sh` proves every entry fires).
- **Static AST/config guards (`scripts/check-perf-guards.py`, `scripts/check-android-guards.py` & `scripts/check-rune-pins.py`):** run on `make check` and `.githooks/pre-commit`. They enforce Rune pin consistency, `opt-level >= 2` for dev deps, `lto = "thin"`, zero unannotated `.set_observer(`, zero GUI crates in `shelf-cli`, no `WITHOUT ROWID` on erasable clip tables, no filter-token stuffing into `search_edit.text`, bounded `.max_blocking_threads(...)` on Tokio builders, `<= 10 ms` `CARET_TOTAL_BUDGET` on macOS AX IPC, no `hard_link(` in `mirror.rs`, no `.preview` in `render_handful_plain_text`, and Android backup/cleartext/DataStore/reference-only/export/secret hygiene.

## Architectural Invariants (Do Not Regress)
- **Filter state machine (`crates/shelf-desktop/src/filters.rs`):** `kind`, `time`, `sources` (OR-union bitmask), `app`, `day`, and typed `text` are strictly orthogonal fields in `FilterState`. Never append filter tokens into `search_edit.text` when pills are clicked.
- **Zero-sort SQLite search & tiered `MemIndex`:** keep partial covering indexes (`WHERE deleted_at_ms IS NULL`) and `SELECT {order} AS recency` so SQLite search stays at `0` temp sorts. Keep `MemIndex` hot/cold Zstd compression, dense `Vec<u32>` facets, incremental prefix-narrowing cache, and `SearchOptions` (skip `day_histogram` outside River mode and skip facets on pagination).
- **Capture hot path:** parse image dimensions from `< 1 KiB` headers (`image_header.rs`) and downscale PNG thumbnails via the streaming inflater before falling back to `image::load_from_memory`. Keep regenerable thumbnails off `fsync` while keeping irreplaceable blobs on full `shelf_store::durable` atomic durability.
- **Privacy & erasure:** `inline_blobs`, `items`, `item_context`, and `clip_events` must stay standard rowid tables (never `WITHOUT ROWID`) so erased clip bytes never survive in SQLite B-tree page gaps. `item_context` and `clip_events` are local-only, never synced, and never returned under an `AgentPolicy`.
- **Open/close & idle memory:** never block panel open on unbounded AX IPC or icon helpers (`CARET_TOTAL_BUDGET = 3 ms`, icon-free `app_identity_for_pid`, caret skipped in Strip/River). Hide the panel before cleanup, evict decoded textures + caches on hide-idle (`evict_idle_caches`), shrink `Highlighter` after card builds/trims, and call `shelf_platform::memory::release_unused_heap()`. Route `ToggleShelf` straight from `shelf-ipc-events` to the UI outbox (never through `ShelfWorker.inbox`), and keep `SyncBridge::start` strictly non-blocking so keyboard shortcuts never stall behind sync or SQLite.
- **Sync & Agent RPC:** keep warm pooled QUIC sessions with 1-RTT pipelining and wire v3 compatibility in `shelf-sync`, lean `new_current_thread().max_blocking_threads(4)` in `sync_bridge.rs`, and route agent `shelf search`/`latest`/`get --meta`/`put`/`copy` through `shelf.sock` when available.
- **Reference-only secondary surfaces:** bundles (`Handful`), mirrors (`latest.*`), Android notifications, and WorkManager queues store `ItemId` references only, never duplicated clip bytes or shared CAS inodes (enforced by `scripts/check-perf-guards.py` and `scripts/check-android-guards.py`).
- **Two-handle store concurrency tests:** every new cross-process `shelf-store` feature requires a two-handle `ShelfStore` test (`crates/shelf-store/src/tests/concurrency.rs`).
- **Cross-language wire contracts:** `contracts/inbox-v2/*.json` is verified on both Rust (`inbox/tests.rs`) and Android JVM (`WireContractGoldenTest.kt`).

## Local & Remote Builds (Ohm + Linux Offload)
- Prefer offloading heavy compile/test/`make climb`/`make polish` loops to a remote Linux build box (`RUSTUP_TOOLCHAIN=ohm`, wrapped in `heavy` for release builds, full suites, and benchmarks when shared), then bring one unified build back to macOS for final platform verification and install.
- Run `RUSTUP_TOOLCHAIN=ohm make check` for local dev loops (`pins`, `path-deps`, `perf-guards`, `scripts-test`, `fmt`, `clippy`, `test`).
- `make fmt` is check-only; use `make fmt-fix` to rewrite formatting.
- Keep stock Rust (`1.100.0`) for release builds, app installs (`make install`), and CI.
- Run `make hooks` once to activate `.githooks/pre-commit`.
- Keep all `fairly-certain/rune` pins at one exact 40-char SHA matching `somewhere-desktop` so Ohm's shared build cache (`~/.cache/ohm-build-dir`) hits cleanly.
