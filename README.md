<p align="center">
  <img src="crates/shelf-cli/src/inbox_icon.svg" alt="Shelf icon" width="84" height="84">
</p>

<h1 align="center">Shelf</h1>

<p align="center">
  <strong>Native macOS and Linux clipboard shelf, peer-to-peer sync engine, and agent-first CLI &amp; MCP server.</strong><br>
  Built in Rust with <a href="https://github.com/fairly-certain/rune">Anomaly Rune</a> · Part of the <a href="https://fairlycertain.dev">Fairly Certain</a> suite.
</p>

<p align="center">
  <a href="https://github.com/fairly-certain/shelf/actions/workflows/ci.yml"><img src="https://github.com/fairly-certain/shelf/actions/workflows/ci.yml/badge.svg" alt="CI"></a>
  <a href="LICENSE"><img src="https://img.shields.io/badge/license-Apache--2.0-2B2E33.svg" alt="Licence: Apache-2.0"></a>
  <img src="https://img.shields.io/badge/platform-macOS%20%7C%20Linux%20%7C%20Android-2B2E33.svg" alt="Platform: macOS | Linux | Android">
  <img src="https://img.shields.io/badge/rust-1.100-2B2E33.svg" alt="Rust 1.100">
</p>

<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/screens/default-dark.png">
    <source media="(prefers-color-scheme: light)" srcset="docs/screens/default-light.png">
    <img src="docs/screens/default-dark.png" alt="Shelf native desktop strip showing syntax-highlighted code, colour swatches, images, links, and instant search across 23,000+ clips" width="900">
  </picture>
</p>

> [!NOTE]
> **Early alpha software.** Shelf is in active development and is currently tailored to the author's own workflows while being made more general. Expect rough edges and breaking changes. Feedback and issues are welcome.

Shelf keeps your clipboard history local, searchable, and fast across tens of thousands of clips, syncs directly between your own machines with end-to-end encryption and no cloud account, and gives local coding agents structured, permission-gated access through a compact CLI and stdio MCP server.

## Highlights

- **Strip and Stack layouts**: open or close Shelf globally with `⌘⇧B` on macOS (`Ctrl+Shift+B` on Linux), switch between the horizontal **Strip** and compact vertical **Stack** views with `⌘\` (`Ctrl+\` on Linux), and paste straight back into the previous app.
- **Instant search at scale**: filter 23,000+ clips with SQLite FTS5 paired with a tiered hot/cold in-memory SIMD index (`MemIndex`), orthogonal filter pills, and zero-sort covering indexes.
- **Rich content recognition**: colour swatches and conversions, syntax-highlighted code (`rune-highlights`), links, images, files (QuickLook thumbnails and live path status), and structured tokens (UUIDs, JWTs, Git SHAs, emails).
- **Agent-first CLI and MCP**: expose structured clipboard workflows to local coding agents via the `shelf` CLI and a 5-tool stdio MCP server (`shelf mcp serve`) with explicit privacy toggles, polymorphic representations, immutable `Handful` bundles, and an opt-in `latest.*` mirror.
- **Sovereign E2EE sync, phone inbox, and Android companion**: pair your own machines directly over [Iroh](https://www.iroh.computer/) with no account or central server, connect a native Android app (`mobile/android`) or mobile web PWA over Tailscale HTTPS, and stream live events without polling.
- **Optional local OCR & meaning search**: keep heavy ML and OCR out of the desktop app with `shelf-sense`, running Apple Vision (macOS) or PP-OCRv5 (Linux) and local ONNX embeddings over a Unix socket.

## Views & Settings

Toggle between the bottom **Strip** and vertical **Stack** with `⌘\` (`Ctrl+\` on Linux):

<p align="center">
  <img src="docs/screens/stack-dark.png" alt="Shelf vertical Stack layout showing a selected Rust code clip above recent clips" width="360">
</p>

<details>
<summary>More screenshots (Light theme, Full preview, Privacy &amp; Settings)</summary>

<p align="center">
  <img src="docs/screens/default-light.png" alt="Shelf Strip layout in light theme" width="900">
</p>
<p align="center">
  <img src="docs/screens/preview-dark.png" alt="Shelf full clip preview showing syntax-highlighted code and provenance metadata" width="900">
</p>
<p align="center">
  <img src="docs/screens/settings-dark.png" alt="Shelf Settings panel with explicit toggles for website icons, agent read/write access, and layout" width="900">
</p>

</details>

## Desktop shortcuts

| Shortcut (`⌘` on macOS, `Ctrl` on Linux) | Action |
| :--- | :--- |
| `⌘⇧B` | Open or close Shelf globally |
| `⌘\` | Toggle Strip and Stack layouts |
| `←` / `→` or `↑` / `↓`, `PageUp` / `PageDown` | Move selection across clips |
| `Enter` / `Shift+Enter` | Paste selected clip / paste as plain text |
| `⌘1` – `⌘9` | Paste clip 1–9 directly |
| `⌘C` | Copy selected clip to clipboard |
| `Space` | Open or close full preview |
| `⌘S` / `⌘O` | Save (star) clip / open source web page at the copied text |
| `Tab` / `Shift+Tab` | Step through content-kind filter pills |
| `⌘⌫` / `⌘⇧⌫` / `⌘Z` | Clear search (or delete clip when search is empty) / delete clip / undo delete |
| `⌘,` | Open Settings |
| `Esc` | Step back (close preview, settings, filters, then hide Shelf) |

## Agent CLI & MCP

`shelf` exposes a compact CLI and a 5-tool stdio MCP server (`shelf_find`, `shelf_get`, `shelf_put`, `shelf_wait`, `shelf_copy`). Large text and binary payloads spill cleanly to `<data-dir>/exports/` instead of flooding context windows, `shelf_put` never overwrites your live clipboard unless you explicitly call `shelf_copy`, and agent read/write permissions are controlled independently in Settings.

Register the stdio MCP server in any MCP-compatible client:

```json
{
  "mcpServers": {
    "shelf": {
      "command": "shelf",
      "args": ["mcp", "serve"]
    }
  }
}
```

Common CLI commands:

```sh
shelf find "from:me kind:code" --limit 10        # TSV search results + cursor
shelf find "release checklist" --meaning         # local semantic search via shelf-sense
shelf get <id> --meta                            # inspect metadata & representations
shelf put --stdin --title "build log"            # store a clip without touching clipboard
shelf put "hi" --also text/html=@page.html       # attach extra MIME/UTI representations
shelf put "# note" --also-html-from-md           # render Markdown to clean HTML automatically
shelf put --handful <id1>:log,<id2> --title pkg  # create an immutable multi-artefact Handful
shelf mirror ~/Shelf                             # opt-in 0o600 latest.* file mirror (--off to stop)
shelf copy <id> --as plain                       # place a specific clip on the live clipboard
shelf undo-copy                                  # restore previous clipboard if unchanged
shelf back <id>                                  # show source page, paste trail, and file staleness
shelf where <id>                                 # show where a clip was captured and pasted
shelf trigger --source app --item <id>           # emit a neutral event for agents waiting on shelf wait
shelf wait --after-seq 42 --timeout-sec 45       # wait for next event (exits 0 on timeout)
```

See [docs/agent-skill.md](docs/agent-skill.md) for the compact agent skill reference.

## Sync, Phone Inbox & Android App

- **Peer-to-peer sync (`shelf-sync`)**: end-to-end encrypted direct sync powered by Iroh, with no cloud account or central server. Pairing requires explicit human approval on both machines using a matching verification code. See [docs/sync.md](docs/sync.md) for details and threat model.
- **Phone inbox (`shelf inbox`)**: loopback HTTP server (`127.0.0.1:47832`) designed to sit behind `tailscale serve` HTTPS. Includes a PWA mobile web UI with Web Share Target support, per-device revocable tokens stored only as BLAKE3 hashes (`shelf inbox token create|list|revoke`), streaming SSE updates (`GET /events`), hybrid exact/meaning/OCR search (`GET /search?mode=hybrid`), multipart uploads, neutral `/trigger` events, and target-owned `/handoff` offers.
- **Native Android companion (`mobile/android`)**: Kotlin + Jetpack Compose app with `play` and `personal` flavours, QR pairing (`#token=` fragment only), live `Now` view, hybrid meaning/OCR search, `ACTION_PROCESS_TEXT` capture, Direct Share, Quick Settings Tile, CameraX Snap & Paste, and an optional Clipboard-Only IME (`personal` flavour). Static Android security guards run in `make check` and CI (`check (android)`).

## Optional OCR & Meaning Search (`shelf-sense`)

`shelf-sense` is an optional out-of-process helper that keeps heavy ML and OCR dependencies out of `shelf-desktop`:

- **Screenshot OCR**: uses Apple Vision on macOS and PP-OCRv5 mobile (`--features oar-ocr`) on Linux.
- **Semantic search**: optional EmbeddingGemma 2 ONNX embeddings (`--features embed-onnx`) for meaning-based queries over `sense.sock`.
- **Battery-aware background watch**: `shelf-sense watch --require-ac` pauses indexing on battery and exits automatically after an idle timeout.
- **Local-only**: OCR text and embeddings stay on disk under your local retention settings and never cross sync.

## Privacy, Provenance & Resource Footprint

### Where a clip came from

A browser says which page something was copied on. Shelf keeps that address beside the clip, shows the site and the path, and `⌘O` (`Ctrl+O` on Linux) opens the page at the copied words. The rest of the address can hold a token, so it is never shown, logged, or put on the clipboard. An agent gets it only by asking for that clip.

**Show website icons** in Settings is on to begin with. While it is:

- Shelf asks the site itself, over HTTPS, for its icon: `/favicon.ico`, or the one its front page names. It sends no cookies, no referrer, and no path, and asks no icon service.
- A site is asked when you copy something there, or when an older clip from it stays in view. What came back is kept. A site without an icon is left alone for a week.
- A site on a private network is asked only right after you copied something there on this machine. To find out that a name is private, Shelf has to look it up. So your name server hears the name of each older site once, and again after a week if it leads nowhere and you look at the clip again.
- Nothing is asked where the system or `HTTPS_PROXY` names a proxy. Shelf cannot see a proxy chosen by a script (PAC) or in GNOME's settings, or a VPN inside a browser. If you use one of those, switch the icons off.

### Resource footprint

Shelf keeps memory and disk usage modest with compact Zstd content-addressed blobs, lazy WebP thumbnails, idle texture/cache eviction, and OS heap trimming after the panel closes. In day-to-day desktop use, open RSS sits roughly around 30–45 MB with low idle RSS (measured per build with `make climb` rather than assumed fixed). Exact deterministic work budgets (SQLite steps, zero temp sorts, capture allocations, and `MemIndex` heap) live in [`perf/budget.json`](perf/budget.json) and are enforced by `make check`.

## Quick start

### Requirements

- **Rust**: `1.100.0` (selected automatically by [`rust-toolchain.toml`](rust-toolchain.toml)).
- **macOS**: Xcode Command Line Tools (`xcode-select --install`).
- **Linux**: `mold`, `pkg-config`, `libssl-dev`, `libxkbcommon-dev`, `libwayland-dev`, and `libx11-dev`.

### Build and install

```sh
git clone https://github.com/fairly-certain/shelf.git
cd shelf

# Install the desktop app and CLI (macOS: /Applications/Shelf.app; Linux: ~/.local/bin)
make install

# Or install only the CLI binary (~/.local/bin/shelf)
make install-cli

# Optionally build and install the local OCR / semantic search helper
make install-sense
```

### Development & verification

```sh
# Full check suite (pins, path deps, perf guards, public hygiene, Android guards, scripts, fmt, clippy, tests + work budgets)
make check

# Run paired wall-clock benchmarks
make climb AREA=search

# Run the Linux end-to-end smoke suite
make qa-linux

# Render a headless visual snapshot without touching live data
make snap SCENE=default THEME=dark

# Activate pre-commit hooks
make hooks
```

## Workspace layout

| Path | Role |
| :--- | :--- |
| `crates/shelf-protocol` | Pure wire, storage, and sync-journal contract types (`#![forbid(unsafe_code)]`, zero OS/SQLite/async deps) |
| `crates/shelf-core` | Deterministic content recogniser, search query parser, dedup, secret filter, and op-log merge rules |
| `crates/shelf-store` | SQLite WAL + FTS5, content-addressed Zstd/inline blob store, streaming PNG thumbnailer, tiered `MemIndex`, and `sync_ops` journal |
| `crates/shelf-platform` | Portable OS traits, deterministic fake backend, macOS/Linux adapters, and OS heap trim |
| `crates/shelf-sync` | Peer-to-peer Iroh E2EE sync engine, human-approved pairing, and pooled QUIC transport |
| `crates/shelf-cli` | Agent-first `shelf` CLI, `shelf mcp serve` stdio MCP server, `shelf inbox` phone HTTP server, and `shelf.sock` RPC client |
| `crates/shelf-desktop` | Native Anomaly Rune GPU desktop application (`Shelf.app` / `shelf-desktop`) |
| `crates/shelf-sense` | Optional out-of-process OCR (Apple Vision / PP-OCRv5) and local ONNX semantic search daemon |
| `crates/shelf-migrate` | Read-only importer for Setapp Paste backups and live stores (`make migrate`) |
| `crates/shelf-climb` | Synthetic history generator, wall-clock timing samplers, and deterministic work-budget tests (`perf/budget.json`) |
| `mobile/android` | Native Kotlin + Jetpack Compose Android companion app (`play` and `personal` flavours) |

See [AGENTS.md](AGENTS.md) for crate boundary rules, performance ratchets, and privacy invariants.

## Licence

Licensed under the [Apache License, Version 2.0](LICENSE). See [NOTICE](NOTICE).
