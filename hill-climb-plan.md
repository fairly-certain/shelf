# Shelf Delusional Hill-Climb Plan

**Baseline commit:** `14ed0d0` (25 December 2026)  
**Baseline live measurements (Mac `PID 72904`, 23,291 clips, + `perf/budget.json`):**
- Idle physical footprint: `77.9 MB` (peak `208.0 MB`, `32%` malloc fragmentation, `18.4 MB` `MemIndex.arena`, `20.2 MB` graphics/IOSurface while hidden)
- Open panel latency: `9.6 ms` median, `115.4 ms` p99
- UI `MemIndex` search latency: `4.1 ms` median, `21.2 ms` p99
- Arrow-key card step latency: `3.0 ms` median, `4.6 ms` p99
- SQLite `search, filter: steps`: `44,707` steps, `1` temp sort
- Screenshot capture: `39,335 KiB` allocated, `6` disk flushes
- Text / web capture: `22-26 KiB` allocated, `0` disk flushes
- LAN cross-device sync: `~1,000 ms`

## Architecture & Orchestration

Four parallel **Gemini Neon (High)** sub-orchestrators each manage **Gemini Helium (High)** workers on disjoint file sets and dedicated git worktrees (`/Users/micheal/Development/fairly-certain/.shelf-climb-wt/<lane>`), offloading all Rust builds, tests, and `make climb` experiments to Linux (`ssh maybe` 16-core worktrees at `~/Development/fairly-certain/.shelf-climb-wt/<lane>` with `RUSTUP_TOOLCHAIN=ohm`, or `somewhere` / `boat` sandboxes when parallel compute is needed). Once all four lanes pass on Linux, the main orchestrator integrates them into `main`, runs full Linux checks + `make climb` comparisons, and then builds, benchmarks, and installs the unified build on Mac.

## Phase 1: Lane 1 (`climb/memory-search`) — Memory Footprint & Search Engine

**Owned files:** `crates/shelf-store/src/{mem_index,search,schema}.rs`, `crates/shelf-desktop/src/{highlight,main}.rs`, `Cargo.toml` (if testing allocator/deps within Rune pin rules).

**Testable outcomes:**
1. **`MemIndex` compact memory & zero-copy load:** Pre-size arenas from SQLite totals, call `shrink_to_fit`, eliminate redundant allocations on load, and add a flat file-backed `memindex.bin` (`mmap` read-only or compact cold storage) or equivalent verified dirty-RAM cut so `MemIndex` dirty RAM drops sharply without regressing correctness.
2. **Sub-millisecond `MemIndex::search`:** Add incremental prefix-narrowing cache for keystroke typing (`f -> fo -> foo`), replace per-search `HashMap` facet counters with dense `Vec<u32>` counters indexed by `app_id`/`site_id`, make `day_histogram` opt-in (only computed when River view needs it), and add fast prefiltering for 25k–100k clips. Target: `< 0.5 ms` median on 25k clips.
3. **SQLite `make climb` filter steps (`44,707 -> < 4,000`):** Add partial covering indexes (`WHERE deleted_at_ms IS NULL`) in `schema.rs` (`CREATE INDEX IF NOT EXISTS`, no breaking migration) so filtered SQLite queries walk an index with minimal VM steps and eliminate unnecessary temp sorts (`sorts: 1 -> 0` where possible).
4. **Idle heap trim & lazy syntax engine:** Add platform heap pressure relief hook (`malloc_zone_pressure_relief` on macOS, `malloc_trim` on Linux) invoked on hide-idle, unload `syntect` syntax sets after idle timeout, and measure `mimalloc` vs system allocator (keeping only if `make climb AREA=memory` and `check-rune-pins.py` stay clean).

## Phase 2: Lane 2 (`climb/open-close-ui`) — Open/Close, Paste & Render Latency

**Owned files:** `crates/shelf-desktop/src/{desktop,state,timings}.rs`, `crates/shelf-desktop/src/ui/`, `crates/shelf-platform/src/macos/{context,inject,workspace}.rs`, `crates/shelf-platform/src/linux/`.

**Testable outcomes:**
1. **Non-blocking open (`115.4 ms p99 -> < 8 ms p99`):** Remove synchronous AX `focused_caret_bounds(pid)` IPC from the open critical path (use cached/cursor monitor position or bounded non-blocking helper with `<= 3 ms` budget) so a busy frontmost app never stalls Shelf opening.
2. **Idle GPU/texture eviction (`20.2 MB -> < 4 MB`):** Drop decoded card/preview image textures and release transient render caches on a short post-hide idle timer (`5-10 s`), keeping panel hide itself `< 2 ms` (zero-work close: hide + focus return first, cleanup after).
3. **Sub-millisecond arrow stepping (`4.6 ms p99 -> < 1.0 ms p99`):** Add a small highlighted-preview LRU cache and avoid redundant preview re-highlighting/re-layout during rapid keyboard stepping.
4. **Adaptive paste handoff & timing:** Measure full `paste` handoff in `timings.rs`, pre-warm clipboard representations for the selected clip, and minimise the `activate_pid -> Cmd+V` wait without dropping pastes.
5. **Polish gate:** All 41 Rune scenes (`738` drawings) continue to pass `0` failures.

## Phase 3: Lane 3 (`climb/capture`) — Screenshot Capture & Context Pipeline

**Owned files:** `crates/shelf-store/src/{ingest,blobs,landing}.rs`, `crates/shelf-platform/src/git.rs`, `crates/shelf-platform/src/macos/snapshot.rs`, `crates/shelf-platform/src/linux/clipboard.rs`.

**Testable outcomes:**
1. **Header-only image dimensions (`39.3 MB -> < 8 MB` capture alloc):** Parse PNG/JPEG/WebP/TIFF/GIF dimensions directly from image header bytes (`< 1 KiB`) on the capture hot path instead of decoding the full RGBA bitmap.
2. **Low-memory async thumbnail generation:** Generate thumbnails off the hot path with minimal memory peak (ImageIO subsampling on macOS, lean decode on Linux).
3. **Coalesced disk flushes (`6 flushes -> <= 2`):** Eliminate redundant synchronous `fsync` calls on screenshot blob + metadata capture while keeping atomic rename + WAL crash safety and `0` flushes for text/web capture.
4. **Context & git caching + adaptive polling:** Cache `(pid, window_title, doc_path) -> (git_repo, branch)` with `.git/HEAD` mtime checks so repeated copies in the same editor/repo do `0` redundant walks; add adaptive idle backoff + app-activation wakeup for clipboard polling.

## Phase 4: Lane 4 (`climb/sync-ipc`) — Instant LAN Sync & Full Agent Socket RPC

**Owned files:** `crates/shelf-sync/src/`, `crates/shelf-cli/src/{ipc,ops,commands}.rs`, `crates/shelf-desktop/src/worker.rs` (RPC & sync bridge only).

**Testable outcomes:**
1. **Inline small payloads on the wire (`~1,000 ms -> < 30 ms` LAN):** Carry inline blobs (`<= 4 KiB`) directly inside the sync push envelope (backwards-compatible wire version/field) so text/code/link clips arrive in 1 QUIC round trip without a second blob-fetch request.
2. **Progressive thumbnail-first image sync:** Carry compact thumbnail bytes (`<= 16 KiB`) with synced image metadata so remote peers render image cards immediately before fetching the full original on demand.
3. **Zero-debounce local copy push & lean Tokio runtime:** Flush local copies immediately over warm peer streams and trim `shelf-sync`'s Tokio runtime to `1-2` worker threads (`current_thread` or `worker_threads(2)`) to cut idle threads and RAM.
4. **Full `shelf.sock` write RPC for agents:** Route `shelf put` and `shelf copy` over `shelf.sock` alongside reads so agent CLI calls run in `< 5 ms` without SQLite write-lock contention.

## Phase 5: Unified Integration, Linux Verification & Mac Install

**Testable outcomes:**
- All four lane branches merged cleanly into `main`, zero conflicts, `perf/budget.json` tightened to new wins.
- Full `make check`, `make climb` across all areas (`search`, `capture`, `sync`, `cli`, `memory`), and `make polish` (`0/738` failures) green on Linux (`maybe`).
- Single unified release build, `make check`, `make polish`, `make climb`, live `vmmap`/`heap`/`timings` measurement, and `make install` on Mac + Linux.

## What's Next

Launch the four Gemini Neon (High) sub-orchestrators in parallel across the four isolated worktrees, each dispatching Gemini Helium (High) workers and running all heavy builds and `make climb` experiments remotely on Linux (`ssh maybe` / `somewhere`).
