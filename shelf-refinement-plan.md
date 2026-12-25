# Shelf Refinement Plan: Design, Context, Filters, and Delusional Performance

25 December 2026. Builds on F0 (`e7220ae`) and [frontier-plan.md](frontier-plan.md).

## Goals

1. **Top bar, search, and filters:** recessed search anchor, 5 core kind tabs (`All`, `Code`, `Links`, `Images`, `Files`, plus `Saved` only when > 0), live inline filter chips (`site:`, `app:`, `lang:`, `device:`, `from:agent`, `has:page`, `is:away`, `after:`, `before:`), dynamic contextual chips (`Today`, current-app opt-in scope, other-device scope), Tab-to-promote syntax hints, live match count and time span, icon Settings button.
2. **Contextual information:** macOS Accessibility source context (`AXTitle`, `AXDocument`, `AXURL`, `.git/HEAD` repo/branch with zero subprocesses), richer page slug/title display, deterministic micro-context (`TokenHint` timestamps, JWT expiry, Diff stats, JSON shape, rich-text cue), local append-only `clip_events` thread log, live file/doc staleness checks in preview, and vertical session time dividers.
3. **Design refinement:** search-match highlighting inside cards and preview, content-sized preview pane with context passport and format switcher, subtle "clip as light" selection elevation (works under Reduce Motion and Reduce Transparency), full-bleed image cards, plus interactive Caret Stack and River modes with time sparkline so all forms can be compared live on the real 23,270-clip history.
4. **Delusional performance:**
   - Zero-hop, same-frame SIMD columnar search index on the UI path (< 0.05 ms first 60, < 0.5 ms full count + facets + match offsets).
   - Zero-work open (< 2 ms median, < 10 ms p99) by skipping redundant re-query/status IPC when warm.
   - Speculative paste prefetch (< 3 ms Return to paste key) and fast focus check.
   - Two-stage async screenshot thumbnailing + inline SQLite storage for tiny blobs (<= 4 KiB) + skip Zstd on incompressible formats (< 1 ms text capture, < 3 ms screenshot searchable).
   - Hidden physical footprint cut from 75.9 MB toward < 35 MB (targeting the 41 MB `Malloc Small` heap).
   - Sub-2 ms read-only `shelf` CLI via `shelf.sock` query RPC to the warm running app.

## Phases

### Phase 1 (Wave 1): Protocol, Core Query/Context, Platform Context, and Memory Forensics
- `shelf-protocol`: backwards-compatible `SourceContext` and `ClipEvent` types.
- `shelf-core`: extended `ParsedQuery` (`lang:`, `device:`, `from:agent`, `has:page`, `is:away`, relative durations), chip tokenizer, highlight-term extraction, and deterministic micro-context decoders (Unix timestamps, JWT expiry, Diff stats, JSON shape).
- `shelf-platform`: bounded macOS `AXTitle`/`AXDocument`/`AXURL` + `.git/HEAD` repo/branch reader, caret bounds probe, cached layout-aware `⌘V` keycode.
- Memory & CLI forensic profile of the live `shelf-desktop` process (`PID 22182`) and `shelf` binary.
- **Testable outcome:** `cargo test -p shelf-protocol -p shelf-core -p shelf-platform` passes with full unit coverage.

### Phase 2 (Wave 2): Store Schema Step 7, SIMD Columnar Index, Fast Capture, and Socket-RPC CLI
- `shelf-store`: schema step 7 migration (local-only `SourceContext` columns, `lang` index column, `clip_events` table, inline storage for <= 4 KiB blobs, skip Zstd for compressed media, two-stage async thumbnailing, full SQL filter parity).
- `shelf-store::mem_index`: SIMD-accelerated flat-arena + packed SoA in-memory search index verified against SQLite full scan, returning hits, total count, date range, facet counts, and match highlight ranges.
- `shelf-cli`: fast read RPC over `shelf.sock` with SQLite fallback, plus `shelf events` / `shelf why`.
- **Testable outcome:** `cargo test -p shelf-store -p shelf-cli -p shelf-climb` passes, `perf/budget.json` drops significantly, and `make climb` shows verified gains.

### Phase 3 (Wave 3A): Desktop Performance Engine and Context Wiring
- `shelf-desktop` engine (`state.rs`, `worker.rs`, `list.rs`, `pictures.rs`, `main.rs`): UI-thread SIMD index integration, zero-work open, speculative paste prefetch + fast focus check, async screenshot thumbnailing, `SourceContext` + `clip_events` recording, `shelf.sock` query handler, and memory diet fixes from Phase 1 forensics.
- **Testable outcome:** `cargo test -p shelf-desktop` passes; live `shelf status --timings` and `vmmap` confirm lower latency and footprint.

### Phase 4 (Wave 3B): Top Bar, Filters, Context UI, Preview Polish, and Stack/River Modes
- `shelf-desktop` UI (`theme.rs`, `ui.rs`, `ui/card.rs`, `ui/preview.rs`, `ui/settings.rs`, `model.rs`, `fixtures.rs`): refined top bar, 5 tabs + dynamic chips + inline search tokens, match highlights, micro-context, session dividers, content-sized preview with context passport and format switcher, clip-as-light selection, and Caret Stack + River views.
- **Testable outcome:** `make tokens`, `make check`, and `make polish` pass with 0 failures across all scenes, themes, widths, and text scales.

### Phase 5 (Wave 4): Cross-Machine Verification, Benchmarks, and Install
- Run full `RUSTUP_TOOLCHAIN=ohm make check`, `make tokens`, `make polish`, `make climb` on Mac and Linux (`ssh maybe`), visually inspect rendered PNGs, commit atomically, push to `main`, and install on both machines.

## What's Next

Phases 1–4 are complete, verified across all 41 scenes (738 drawings, 0 polish failures), and ready for cross-machine verification and install on macOS and Linux.

Follow-ups once used daily:
- Measure real open, search, step, and paste timings (`shelf status --timings`) and hidden `vmmap`/`footprint` after an hour of use.
- Attribute the remaining `Malloc Small` slabs via `MallocStackLogging=lite` if hidden footprint sits above 35 MB.
- Wire full-display vertical caret placement for Stack mode in `shelf-platform` (`DisplayGeometryBackend`) so Stack anchors directly beneath the text caret line on macOS.

