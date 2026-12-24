# Shelf Architecture & Implementation Plan

**Suite owner:** Fairly Certain (`fairly-certain/shelf`)
**First target:** macOS native bottom-edge clipboard shelf + agent-first CLI/MCP replacing Setapp Paste (`7.0.4`)
**Long-term scope:** Linux desktop shelf + sovereign E2EE cross-device clipboard sharing across macOS, Linux, iOS, and Android (no central cloud account required).

---

## 1. Baseline Audit & Verified Paste Migration

Paste (`com.wiheads.paste-setapp`, version `7.0.4`) was audited, backed up, uninstalled (`~2.4 GB` disk and `~252 MB` RAM reclaimed), and migrated into `~/Library/Application Support/dev.fairlycertain.shelf` on `2026-12-24`:

| Metric | Old Paste.app | Migrated Shelf (Measured) | Target |
|---|---|---|---|
| SQLite database size | `1,129 MB` | **`52.6 MB`** (`21.5×` smaller) | `< 80 MB` |
| Total disk footprint | `2.49 GB` | **`1.35 GB`** (`1.07 GB` lossless PNG originals kept) | Compact CAS |
| Open shelf / newest 50 | Core Data lag | **`0.029 ms` p50** (`0.035 ms` p99) | `< 1 ms` |
| FTS5 search (23k items) | Noticeable lag | **`0.18–3.59 ms` p50** (`4.18 ms` p99 on 3,965 hits) | `< 5 ms` |
| Live memory (`phys_footprint`) | `~252 MB` | **`28 MB` idle / `35 MB` open** (`0.0%` CPU) | `< 20 MB` idle / `< 45 MB` open |
| Release first frame (Metal) | — | **`13.75 ms`** (`965` instances, `0` over budget) | `< 16.67 ms` (60 fps) |
| Telemetry / CloudKit | PostHog, CloudKit, 65k `ACHANGE` rows | **Zero telemetry, zero third-party cloud** | Zero |

### Verified Backup (`~/Backups/paste-setapp-2026-12-24`) & Migrated Store
- **23,095 / 23,095** active items migrated with `0` decode errors, `PRAGMA integrity_check == ok`, `0` missing blobs across `37,792` deduplicated Zstd blobs, `113` source apps with compact `64×64` WebP icons, and `2,167 / 2,167` raster images with `<= 480 px` WebP thumbnails (`+ 1` inline SVG).
- **v1 UI scope decision:** Skip multi-folder pinboards in v1; ship a simple **Saved / Starred** toggle (`⌘S`) and `Saved` filter chip while keeping the schema extensible.

---

## 2. Suite-Aligned Layered Architecture

Shelf follows the exact crate-layering, pin-hygiene, agent-first CLI/MCP, and key-custody principles used across `somewhere`, `somewhere-desktop`, `plugged-in`, and `plugged-in-desktop`.

```mermaid
flowchart TD
    DESKTOP["shelf-desktop (Anomaly Rune UI: macOS Metal / Linux Vulkan)"] --> CORE["shelf-core (classifier, search parser, policy, CRDT merge)"]
    DESKTOP --> STORE["shelf-store (SQLite WAL + FTS5 + Zstd CAS blobs + WebP thumbs + sync_ops)"]
    DESKTOP --> PLAT["shelf-platform (OS traits + fake + macOS / Linux adapters)"]
    DESKTOP --> PROTO["shelf-protocol (ItemId, DeviceId, Hlc, ContentHash, SyncOp, BlobOffer)"]

    CLI["shelf-cli (`shelf` CLI + `shelf mcp serve` stdio MCP)"] --> STORE
    CLI --> PLAT
    CLI --> CORE
    CLI --> PROTO

    MIG["shelf-migrate (read-only Paste.app importer CLI)"] --> STORE
    MIG --> CORE
    MIG --> PROTO

    SYNC["shelf-sync (Phase 7: sovereign Iroh P2P E2EE sync, opt-in feature)"] --> STORE
    SYNC --> CORE
    SYNC --> PROTO

    MOBILE["mobile/ffi (Phase 8: UniFFI for iOS SwiftUI + Android Kotlin, separate workspace)"] --> SYNC
    MOBILE --> STORE
    MOBILE --> CORE
    MOBILE --> PROTO

    STORE --> CORE
    STORE --> PROTO
    CORE --> PROTO
    PLAT --> CORE
    PLAT --> PROTO
```

### Why These Boundaries Matter

1. **`shelf-protocol` (leaf crate, zero OS/UI/SQLite/async deps, `#![forbid(unsafe_code)]`)**
   - Every item gets a globally unique **UUIDv7 `ItemId`**, **`DeviceId`**, **Hybrid Logical Clock (`Hlc`)**, and **BLAKE3 `ContentHash`** from Day 1.
   - Defines `ContentKind`, `ItemDetails`, `RepresentationMeta`, `SourceAppMeta`, `SyncOp` (insert, tombstone, set saved, set title), and lazy bulk transfer frames (`BlobOffer` / `BlobRequest`).
2. **`shelf-core` (pure domain logic, `#![forbid(unsafe_code)]`)**
   - Deterministic content recogniser: colours (`#hex`, `0xhex`, `rgb()`, `hsl()`, `oklch()`), URLs, files, images/SVG, 16 code/structured languages, and plain-text token hints.
   - Search query parser (`app:`, `type:`, `is:saved`, `-term`, `"phrase"`, safe FTS5 compiler).
   - Privacy filter (ignored bundle IDs + `org.nspasteboard.ConcealedType` / `TransientType`) + agent access policy.
   - Deterministic HLC op-log merge rules for future multi-device sync.
3. **`shelf-store` (SQLite WAL + FTS5 + CAS blobs + WebP thumbs, `#![forbid(unsafe_code)]`)**
   - `history.sqlite` holds searchable metadata + external-content FTS5 (`cache_size = -4096`, `32 MiB` bounded mmap).
   - Heavy payloads live outside SQLite in a deduplicated Zstd content-addressed store (`blobs/ab/cdef...zst`).
   - Compact WebP thumbnails (`thumbs/<hash>.webp`, `<= 480 px`) prevent decoding 4K screenshots during scrolling.
   - Append-only `sync_ops` table records local mutations from Day 1 so enabling Phase 7 P2P sync requires zero DB rebuild.
   - Lightweight `agent_audit` table (Phase 4) records agent reads/writes for visibility and accountability.
4. **`shelf-platform` (OS traits + isolated `unsafe` leaf)**
   - Portable traits: `ClipboardObserver`, `ClipboardWriter`, `ActiveAppProvider`, `PasteInjector`, `DisplayGeometry`, `FilePreviewer`.
   - Ships a deterministic in-memory `fake` backend for unit and headless UI tests.
   - Loop-prevention marker UTI (`dev.fairlycertain.shelf.internal`) stamped on Shelf/agent clipboard writes so the live watcher never double-records its own writes.
   - **macOS (Phase 3)**: `NSPasteboard` change-count watcher (~200 ms, zero-alloc idle), multi-UTI capture & write-back, `NSWorkspace.frontmostApplication`, `CGEventPost` synthetic `⌘V` (with graceful copy-only fallback without Accessibility), active display bottom-edge geometry, QuickLook thumbnails.
   - **Linux (Phase 6)**: Wayland `ext_data_control_v1` / `zwlr_data_control_manager_v1` + X11 `XFixes`, `xdg-desktop-portal` GlobalShortcuts, `.desktop` icons.
5. **`shelf-cli` (`shelf` binary + `shelf mcp serve`, `#![forbid(unsafe_code)]`, Phase 4)**
   - Zero Rune/GUI dependencies so agents get `< 5 ms` CLI invocations and a tiny stdio MCP server with zero network ports.
   - Works directly over SQLite WAL even when `Shelf.app` is closed, AND pings a same-user `0600` Unix socket (`shelf.sock`) when `Shelf.app` is running so the visual shelf refreshes in `< 1 ms`.
   - Designed for every local coding/research agent (Claude Code, Codex, Antigravity, Amp, OpenCode, T3 Code) with strict authority and token-size guardrails (see Section 3).
6. **`shelf-desktop` (Anomaly Rune UI, `#![forbid(unsafe_code)]`, Phase 5)**
   - Exact `fairly-certain/rune` rev (`74553320438908d3983694841e008238b77042cc`) shared with `somewhere-desktop` and `plugged-in-desktop` for Ohm build-cache reuse.
   - Accessory process (`ActivationPolicy::Accessory` / `LSUIElement`), borderless bottom-edge translucent shelf (`WindowBackdrop::Blur`), global hotkey (`⌘⇧B`), virtualised horizontal card strip, `rune-highlights` code previews, agent provenance badges (`agent:claude`, `agent:codex`, etc.), drag-out, subtle haptics, `on_rest`/`on_active_trim`/`on_memory_warning` memory eviction, and headless `--snap`/`--tree` QA scenes.
7. **`shelf-sync` (Phase 7) & `mobile/` (Phase 8)**
   - Excluded from the default v1 desktop Cargo graph so macOS builds stay fast and tiny.
   - Sovereign E2EE P2P sync over `iroh` + `postcard` + hardware-bound `P-256` / `Ed25519` device custody (`somewhere` ADR-006 + `plugged-in` lazy `BlobOffer`/`BlobRequest` transfer).
   - `mobile/ffi` (UniFFI) + `mobile/ios` (SwiftUI + Share Extension / Pasteboard + Secure Enclave) + `mobile/android` (Kotlin + ClipboardManager + StrongBox/TEE).

---

## 3. Agent-First Pasteboard Design

Any local agent on the machine should be able to inspect recent copies, pull a copied screenshot or error trace into its workflow, or hand off generated text, code, links, images, or files back onto Shelf (and optionally straight onto the OS clipboard) without fighting the user or leaking secrets.

### CLI & MCP Surface (`crates/shelf-cli`)

| CLI command | MCP tool (`shelf mcp serve`) | Purpose |
|---|---|---|
| `shelf latest [--kind K] [--live] [--json]` | `shelf_latest` | Fetch newest item metadata (with `--live`, captures current OS pasteboard first even if `Shelf.app` is closed) |
| `shelf list [--limit N] [--kind K] [--app A] [--saved] [--json]` | `shelf_list` | Paginated metadata list (`preview_text` bounded, never dumps raw binary blobs) |
| `shelf search "<query>" [--limit N] [--json]` | `shelf_search` | Full FTS5 + inline filter search (`type:`, `app:`, `is:saved`, `-term`, `"phrase"`) |
| `shelf get [id\|latest] [--type T] [--raw\|--out <path> [--force]\|--meta]` | `shelf_get` | Read text (`<= 32 KiB` inline). Pictures and longer text are written to `<data dir>/exports/` for a day and the path returned; MCP can write nowhere else |
| `shelf put [--copy] [--save] [--title T] [--type T] [--file P] [--agent A]` | `shelf_put` | Capture stdin (any bytes) or `--file` into Shelf. MCP takes `text`, `base64` or a `path` outside private folders (and live OS pasteboard if `--copy`), auto-classified and tagged with agent provenance (`source_app = "agent:<name>"`) |
| `shelf copy <id\|latest> [--plain]` | `shelf_copy` | Promote an existing Shelf item onto the live OS pasteboard so the user can press `⌘V` immediately |
| `shelf save <id>` / `shelf unsave <id>` / `shelf delete <id>` | `shelf_save` / `shelf_delete` | Mark as saved, or erase |
| `shelf status --json` / `shelf audit [--limit N]` | `shelf_status` | Store health, watcher status, Accessibility permission state, and recent agent read/write audit trail |

### Agent Safety, Provenance & Wire Guardrails
- **Zero-secret exposure:** Concealed/transient pasteboard markers and password managers (`com.apple.Passwords`, `com.apple.keychainaccess`, 1Password, Bitwarden, KeePassXC) are never captured into Shelf. Items marked `is_local_only` or matching `agent_blocked_bundles` are hidden from agent CLI/MCP reads by default.
- **Explicit authority switches (`settings`):** Independently toggleable policy flags (`agent.allow_read`, `agent.allow_put`, `agent.allow_live_clipboard_write`, optional `agent.max_age_secs` read window).
- **Clear visual provenance:** Items created by an agent record `source_app.bundle_id = "agent.<name>"` (from `--agent` or `SHELF_AGENT`), rendering a distinct agent badge on the card in `Shelf.app` so you always know which items came from an agent vs your own copies.
- **No duplicate capture loops:** `shelf put --copy` and `shelf copy` stamp `dev.fairlycertain.shelf.internal` onto `NSPasteboard` and notify `Shelf.app` over `shelf.sock` (`0600`) so the watcher refreshes cleanly without re-ingesting the same payload twice.
- **Token-safe responses & stable error codes:** Inline MCP responses stay bounded (`<= 32 KiB`, matching `somewhere`'s workspace MCP discipline), binary/image payloads always export to a file path rather than giant base64 strings, and errors return stable `SHELF_*` reason codes (`SHELF_NOT_FOUND`, `SHELF_POLICY_DENIED`, `SHELF_CLIPBOARD_UNAVAILABLE`, `SHELF_BLOB_TOO_LARGE`).

---

## 4. Memory & Performance Budget

| Subsystem | Guardrail | Budget |
|---|---|---|
| Idle background shelf (hidden) | GPU textures & card caches evicted via `on_rest`/`on_active_trim`; zero-alloc clipboard poll | **12–20 MB RSS** |
| Shelf open (scrolling 23k items) | Virtualised strip mounts only ~8–12 visible cards; `ImageCache` capped at `16 MB` `GpuBudget`; WebP thumbs `<= 480 px` | **30–45 MB RSS** |
| SQLite WAL + FTS5 | Heavy payloads externalised to Zstd CAS; `PRAGMA cache_size = -4096` | **4–8 MB RSS** |
| Instant search (23k+ items) | Verified live at `0.18–3.59 ms` p50 on migrated DB | **< 5 ms p99** |
| `shelf` CLI invocation | Zero GUI/Tokio deps; direct SQLite WAL + `shelf.sock` | **< 5 ms startup** |

---

## 5. Implementation Phases & Testable Outcomes

### Phase 0: Suite Repo Scaffold, Ohm Cache & Hygiene Gates (Done — `cc88291`)
- Layered workspace, `rust-toolchain.toml` (`1.100.0`), Ohm-aware `Makefile`, `clippy.toml`, `.githooks/pre-commit`, `check-rune-pins.py`, headless Rune smoke snap.

### Phase 1: Protocol, Domain Recogniser & Storage Engine (Done — `6fe43da`)
- `shelf-protocol`, `shelf-core` (16-language code recogniser, Hex/RGB/HSL/OKLCH colours, links, files, image headers, token hints, FTS5 query parser, privacy policy, HLC merge), `shelf-store` (SQLite WAL + external-content FTS5 + Zstd CAS + WebP thumbs + `sync_ops`), 25k-item benchmark.

### Phase 2: Lossless Paste.app Migration & Cutover Audit (Done — `1da551b`, `9f71776`)
- Pure-Rust `shelf-migrate` (LZFSE + raw deflate + bplist + JSON), verified backup & uninstall of Paste, lossless migration of all `23,095` items + `113` apps + `2,167 / 2,167` raster thumbnails, independent Helium audit.

### Phase 3: macOS Platform Bridge (`crates/shelf-platform`) (Done — `d1a74e2`, `812bffc`)
- Portable OS traits (`ClipboardBackend`, `ActiveAppBackend`, `PasteInjectorBackend`, `DisplayGeometryBackend`, `FilePreviewBackend`), deterministic `FakePlatform`, and native macOS adapter via pinned `rune-objc` (isolated `unsafe_code = "deny"` + `undocumented_unsafe_blocks = "deny"`).
- `MacClipboard` (`general()` + `unique()` for isolated AppKit tests, O(1) `changeCount`, `64 MiB` cap, `dev.fairlycertain.shelf.internal` marker), `MacWorkspace` (frontmost app + cached PNG icons, cooperative `activate_pid`, Finder file icons), `MacPasteInjector` (`AXIsProcessTrusted` + `CGEventPost` `⌘V` with copy-only fallback), and `MacDisplayGeometry` (cursor-screen half-open bounds + `NSScreen.visibleFrame`).

### Phase 4: Agent-First CLI, Local IPC & Stdio MCP (`crates/shelf-cli`) (Done — `8941a0a`, `80bed31`)
- `AgentPolicy` + `agent_audit` (schema v2) with all three local permissions (`allow_read`, `allow_put`, `allow_live_clipboard_write`) enabled by default while keeping concealed pasteboard markers, password managers, `is_local_only`, and blocked bundles protected.
- Installed `~/.local/bin/shelf` (`5.0 MB` release binary, `12.5 ms` p50 cold wall time against the live 23,095-item store), supporting `latest`, `capture`, `list`, `search`, `get`, `put`, `copy`, `save`/`unsave`, `delete`, `status`, `audit`, `watch`, `mcp serve` (9 stdio JSON-RPC 2.0 tools), `0600` Unix socket notifications (`shelf.sock`), and `docs/agent-skill.md`.

### Phase 5: macOS Anomaly Rune Bottom Shelf UI & Packaging (`crates/shelf-desktop`) (Done)
- Built translucent macOS bottom-edge launcher (`WindowOptions::launcher_panel()`, `SystemMaterial::Popover`, `App::accessory().keep_running()`, `16 MiB` `GpuBudget`, `App::on_clipboard_change`, `OverlayPlacement::Rect` multi-monitor docking, global `⌘⇧B` toggle).
- Implemented instant search bar + 8 filter chips (`All`, `Saved`, `Code`, `Links`, `Images`, `Files`, `Colours`, `Text`), `virtual_cols` horizontal card strip with sRGB-calibrated dark/light palettes, `rune-highlights` Rust/SQL/multi-language code cards, Hex/RGB/HSL/OKLCH colour swatches, WebP image cards, wrapped link & file cards, token badges, `AGENT` provenance pills, bounded `Space` text/image quick preview (streaming `64 KiB` Zstd cap), Settings drawer (Launch at Login, Accessibility, IPC status, agent policy switches), non-blocking focus-verified `⌘V` paste handoff, `on_rest`/`on_active_trim`/`on_memory_warning` memory eviction, and 6 headless QA scenes.
- Built, signed (`Apple Development`), verified (`codesign --verify --deep --strict`), and installed `/Applications/Shelf.app` (`53 MB` bundle including embedded `shelf` CLI) and `~/.local/bin/shelf` (`5.0 MB`).
- **Measured live outcome**: `13.75 ms` release first frame (`0` over 60 fps budget), `28 MB` idle / `35 MB` open `phys_footprint` (`0.0%` CPU, `~7–9×` below Paste's `252 MB`), `0600` `shelf.sock` active, zero crash logs, and `44 / 44` workspace tests green.

### Phase 6: Linux Desktop Support (Done — `192d9a5`, `aea7691`)
- Implemented pure-safe `crates/shelf-platform/src/linux/` (`mime.rs`, `process.rs`, `clipboard.rs`, `workspace.rs`, `inject.rs`, `display.rs`): Wayland (`wl-paste`/`wl-copy`) and X11 (`xclip`) clipboard with MIME <-> canonical UTI mapping, concealed password-manager filtering (`x-kde-passwordManagerHint`), loop-free internal fingerprinting, bounded timeouts/reads, Hyprland/X11 active-app + PNG icon lookup, `wtype`/`xdotool`/`ydotool` auto-paste with copy-only fallback, and `xrandr` display geometry.
- Wired `LinuxClipboard`, `LinuxWorkspace`, `LinuxPasteInjector`, `LinuxDisplayGeometry`, Wayland `WindowBackdrop::Blur`, and `App::global_shortcut_named("ctrl+shift+b", "toggle-shelf", ...)` across `shelf-cli` and `shelf-desktop`.
- Added `scripts/install-linux.sh` (atomic `~/.local/bin/shelf-desktop`, `~/.local/bin/shelf`, desktop entry, `/opt/amdgpu` system-Mesa guard) and `scripts/qa-linux-smoke.py` + `make qa-linux` / `make qa-remote`.
- Created private remote `git@github.com:fairly-certain/shelf.git`, synced to `ssh maybe` (`~/Development/fairly-certain/shelf`), and verified `make check` (`0` clippy warnings, `46 / 46` tests), `7 / 7` headless Rune Vulkan scenes (`7.1–13.7 ms`), `shelf` CLI/MCP, and live `Xvfb + xclip` clipboard round-trips.

### Phase 7: Sovereign E2EE Cross-Device Sync (`crates/shelf-sync`) (Done — `39c491a`, `20e33a6`)
- Implemented pure-safe `crates/shelf-sync` (`#![forbid(unsafe_code)]`) over `iroh 1.7` + `postcard` strictly from `Builder::empty()`: zero public `n0` relays/DNS discovery, `PortmapperConfig::Disabled`, `max_tls_tickets(0)` + 0-RTT rejection, hybrid PQ TLS 1.3 (`X25519MLKEM768` preferred first via `aws-lc-rs`, zero `ring`), atomic `0600` Ed25519 identity custody (`sync-identity.key`), persistent unique `DeviceId`, fail-closed peer allowlist with per-stream/per-frame revocation checks, and `shelf://pair?...` LAN + Tailscale tickets.
- Added SQLite schema v4 (`sync_peers`, `item_sync_state`, HLC/content-hash indexes), single-transaction batch HLC reconciliation, strict `is_local_only` and tombstone isolation on egress/ingress/`FetchBlob`, eager compact blob (`<= 64 KiB`) + WebP thumbnail (`<= 128 KiB`) bundling with `4 MiB` batch budget, and lazy BLAKE3-verified on-demand full-res blob transfer (`<= 12 MiB`).
- Wired `shelf sync status|ticket|pair|unpair|peers|now|fetch|serve` into `shelf-cli` and an on-demand embedded `SyncBridge` into `shelf-desktop` (zero threads/RAM when local-only, hot-starts on `shelf.sock` `SyncUpdated`, lazy blob fetch on paste/preview, Settings drawer status line).
- **Measured live outcome (Mac ↔ Linux `ssh maybe`)**:
  - `make check` (`0` warnings, `49 / 49` tests on macOS and Linux) + `make qa-linux` (`7 / 7` Vulkan scenes + live Xvfb smoke) + independent Helium security audit (all findings fixed and re-verified).
  - Mutually paired `macbook` (`192.168.0.12:47831` / Tailscale `100.92.224.39:47831`) ↔ `maybe-linux` (`192.168.0.65:47831` / Tailscale `100.77.124.101:47831`) over live `shelf.sock` without restarting either app.
  - Verified automatic background Linux → Mac clip sync (`<= 2 s`) and Mac → Linux tombstone propagation (`<= 1 s`), `0600` key permissions on both hosts, idle `30 MB` `phys_footprint` (`0.0%` CPU) on macOS, and `14.0 MB` memory (`14.8 MB` peak) on Linux `shelf.service`.

### Phase 8: iOS & Android Companion Apps (`mobile/`) (Deferred, see [frontier-plan.md](frontier-plan.md) F7)
- Add excluded `mobile/ffi` workspace (`shelf-app-ffi` via UniFFI) wrapping `shelf-protocol`, `shelf-core`, `shelf-store`, and `shelf-sync`.
- Add `mobile/ios` (SwiftUI + Share Extension / Pasteboard bridge + Secure Enclave signer) and `mobile/android` (Kotlin + ClipboardManager / Quick Settings tile + Keystore StrongBox/TEE signer), mirroring `somewhere-desktop/mobile/`.
- **Testable outcome**: Paired iPhone / Android device exchanges text, links, and lazy images with macOS and Linux Shelf instances end-to-end encrypted.

---

## 6. What's Next

Work continues in [frontier-plan.md](frontier-plan.md):

1. **F0**: fix paste, delete, large-clip sync, Linux background capture and the slow open. Set MCP and the CLI up for every agent.
2. **Climb, polish and design checks** that every phase must pass, starting with a baseline in F0.
3. **Five crude trials** that decide what gets built after that, including the first phone experiment.

Phase 8 waits for that experiment. iOS and Android block background clipboard reads, so native apps come only if Shortcuts and a web page fall short.
