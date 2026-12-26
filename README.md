# Shelf

Native macOS and Linux clipboard shelf and cross-device pasteboard engine, built in Rust with [Anomaly Rune](https://github.com/fairly-certain/rune).

## Highlights
- **Strip and Stack layouts**: open or close Shelf with a global hotkey (`⌘⇧B` on macOS, `Ctrl+Shift+B` on Linux), toggle between horizontal **Strip** and vertical **Stack** views with `⌘\` (`Ctrl+\` on Linux), and paste straight back into the previous app.
- **Instant search**: filter across 23,000+ clips using SQLite FTS5 paired with a tiered hot/cold in-memory SIMD index (`MemIndex`), orthogonal filter pills, and zero-sort covering indexes.
- **Rich content recognition**: colours (swatches and conversions), code (syntax-highlighted with `rune-highlights`), links, images, files (QuickLook thumbnails and live path status), and structured tokens (UUIDs, JWTs, Git SHAs, emails).
- **Agent-first CLI and MCP**: ship structured clipboard workflows to local coding agents through the `shelf` CLI and a 5-tool stdio MCP server (`shelf mcp serve`) with explicit privacy boundaries, polymorphic representations, immutable bundles (`Handful`), and an opt-in `latest.*` mirror.
- **Sovereign E2EE sync, phone inbox, and Android companion**: pair your own machines directly over Iroh with no cloud account, connect a native Android app (`mobile/android`) or mobile web UI over Tailscale HTTPS, and receive live events without polling.

## Agent CLI & MCP

`shelf` exposes a compact, bounded CLI and a 5-tool stdio MCP server (`shelf_find`, `shelf_get`, `shelf_put`, `shelf_wait`, `shelf_copy`). Large text and binary payloads spill cleanly to `<data-dir>/exports/` instead of flooding context windows, and `shelf_put` never overwrites your clipboard unless you explicitly call `shelf_copy`.

Day-to-day commands include:
- `shelf put --also TYPE=VAL|@PATH` — attach extra representations (such as `text/html=@page.html`) alongside the primary payload; `--also-html-from-md` renders Markdown text to clean HTML automatically.
- `shelf put --handful ID[:ROLE]` — group existing clips into an immutable multi-artefact **Handful** bundle (repeatable or comma-separated); reading the bundle expands its members in a single call.
- `shelf mirror [DIR | --off]` — opt-in mirror writing the latest clip to `<dir>/latest.*` (for example `~/Shelf/latest.*`) as independent `0o600` files, unlinked automatically when erased or hidden.
- `shelf back` — show where a clip came from, where it was pasted, and whether its files changed.
- `shelf where` — show where a clip landed (pastes and copies out) and where it was captured.
- `shelf trigger` — emit a neutral event (for example from PopClip or a launcher) that agents can wait on.
- `shelf undo-copy` — restore the previous clipboard contents if they have not changed since.

See [docs/agent-skill.md](docs/agent-skill.md) for the agent skill reference.

## Sync, Phone Inbox & Android App

- **Peer-to-peer sync (`shelf-sync`)**: end-to-end encrypted direct sync powered by Iroh, with no cloud account or central server. Pairing requires explicit human approval on both machines using a matching verification code. See [docs/sync.md](docs/sync.md) for full details.
- **Phone inbox (`shelf inbox`)**: loopback HTTP server (`127.0.0.1:47832`) designed to sit behind `tailscale serve` HTTPS. Includes a PWA mobile web UI with Web Share Target support, per-device revocable tokens stored only as BLAKE3 hashes (`shelf inbox token create|list|revoke`), streaming SSE updates (`GET /events`), hybrid exact/meaning/OCR search (`GET /search?mode=hybrid`), multipart uploads, neutral `/trigger` events, and target-owned `/handoff` offers.
- **Native Android companion (`mobile/android`)**: Kotlin + Jetpack Compose app with `play` and `personal` flavours, QR pairing (`#token=` fragment only), live `Now` view, hybrid meaning/OCR search, `ACTION_PROCESS_TEXT` capture, Direct Share, Quick Settings Tile, CameraX Snap & Paste, and an optional Clipboard-Only IME (`personal` flavour). Static Android security guards run in `make check` and CI (`check (android)`).

## Optional OCR & Meaning Search (`shelf-sense`)

`shelf-sense` is an optional out-of-process helper that keeps heavy ML and OCR dependencies out of `shelf-desktop`:
- **Screenshot OCR**: uses Apple Vision on macOS and PP-OCRv5 mobile (`--features oar-ocr`) on Linux.
- **Semantic search**: optional EmbeddingGemma 2 ONNX embeddings (`--features embed-onnx`) for meaning-based queries over `sense.sock`.
- **Battery-aware background watch**: `shelf-sense watch --require-ac` pauses indexing when on battery and exits automatically after an idle timeout.
- **Local-only**: OCR text and embeddings stay on disk under your local retention settings and never cross sync.

## Resource Footprint

Shelf keeps memory and disk usage modest with compact Zstd content-addressed blobs, lazy WebP thumbnails, idle texture/cache eviction, and OS heap trimming after the panel closes. In day-to-day desktop use, open RSS sits roughly around 30–45 MB with low idle RSS (measured per build with `make climb` rather than assumed fixed). Exact deterministic work budgets (SQLite steps, zero temp sorts, capture allocations, and `MemIndex` heap) live in `perf/budget.json` and are enforced by `make check`.

## Where a clip came from

A browser says which page something was copied on. Shelf keeps that address beside the clip, shows the site and the path, and `⌘O` (`Ctrl+O` on Linux) opens the page at the copied words. The rest of the address can hold a token, so it is never shown, logged or put on the clipboard. An agent gets it only by asking for that clip.

**Show website icons** in Settings is on to begin with. While it is:

- Shelf asks the site itself, over https, for its icon: `/favicon.ico`, or the one its front page names. It sends no cookies, no referrer and no path, and asks no icon service.
- A site is asked when you copy something there, or when an older clip from it stays in view. What came back is kept. A site without an icon is left alone for a week.
- A site on a private network is asked only right after you copied something there on this machine. To find out that a name is private, Shelf has to look it up. So your name server hears the name of each older site once, and again after a week if it leads nowhere and you look at the clip again.
- Nothing is asked where the system or `HTTPS_PROXY` names a proxy. Shelf cannot see a proxy chosen by a script (PAC) or in GNOME's settings, or a VPN inside a browser. If you use one of those, switch the icons off.

## Architecture & Documentation
- **Crate layout & invariants:** see [AGENTS.md](AGENTS.md) for the crate DAG (`shelf-protocol`, `shelf-core`, `shelf-store`, `shelf-platform`, `shelf-sync`, `shelf-cli`, `shelf-migrate`, `shelf-desktop`, `shelf-climb`, `shelf-sense`), performance ratchets, and privacy guarantees.
- **Sync:** [docs/sync.md](docs/sync.md)
- **Agent CLI skill:** [docs/agent-skill.md](docs/agent-skill.md)

## Development

Stock Rust `1.100.0` (pinned in `rust-toolchain.toml`) is used for CI, releases, and installs. On Linux, install `mold`, `pkg-config`, `libxkbcommon-dev`, `libwayland-dev`, and `libx11-dev` first.

```sh
# Full check suite (pins, path deps, perf guards, public hygiene, Android guards, scripts, fmt, clippy, tests + budget)
make check

# Run paired wall-clock benchmarks
make climb AREA=search

# Run the Linux end-to-end smoke suite
make qa-linux

# Render a headless visual snapshot
make snap SCENE=default THEME=dark

# Install pre-commit hooks
make hooks
```

Install the desktop app and CLI with `make install` (or build just the optional helper with `make install-sense`).
