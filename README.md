# Shelf

Native, ultra-low-memory visual clipboard shelf and cross-device pasteboard engine for the Fairly Certain suite, built in Rust with [Anomaly Rune](https://github.com/fairly-certain/rune).

## Goals
- **Instant bottom-edge visual shelf**: open/close with a global hotkey (`⌘⇧B`), filter across 23,000+ items in `< 5 ms`, and paste directly into the previous app.
- **Super low resource footprint**: `< 20 MB` idle RSS, `< 45 MB` open RSS, compact Zstd content-addressed blobs, and lazy WebP thumbnails.
- **Rich content recognition**: colours (swatches + conversions), code (syntax-highlighted with `rune-highlights`), links, images, files (QuickLook thumbnails + live path status), and structured text.
- **Zero cloud lock-in, cross-device ready**: local-first today on macOS, architected from Day 1 for Linux desktop and sovereign E2EE peer-to-peer sync across macOS, Linux, iOS, and Android.

## Where a clip came from

A browser says which page something was copied on. Shelf keeps that address beside the clip, shows the site and the path, and `⌘O` (`Ctrl+O` on Linux) opens the page at the copied words. The rest of the address can hold a token, so it is never shown, logged or put on the clipboard. An agent gets it only by asking for that clip.

**Show website icons** in Settings is on to begin with. While it is:

- Shelf asks the site itself, over https, for its icon: `/favicon.ico`, or the one its front page names. It sends no cookies, no referrer and no path, and asks no icon service.
- A site is asked when you copy something there, or when an older clip from it stays in view. What came back is kept. A site without an icon is left alone for a week.
- A site on a private network is asked only right after you copied something there on this machine. To find out that a name is private, Shelf has to look it up. So your name server hears the name of each older site once, and again after a week if it leads nowhere and you look at the clip again.
- Nothing is asked where the system or `HTTPS_PROXY` names a proxy. Shelf cannot see a proxy chosen by a script (PAC) or in GNOME's settings, or a VPN inside a browser. If you use one of those, switch the icons off.

## Architecture & Documentation
- **Crate layout & invariants:** see [AGENTS.md](AGENTS.md) for the crate DAG (`shelf-protocol`, `shelf-core`, `shelf-store`, `shelf-platform`, `shelf-sync`, `shelf-cli`, `shelf-migrate`, `shelf-desktop`), performance ratchets, and privacy guarantees.
- **Sync & Agent CLI:** see [docs/sync.md](docs/sync.md) for peer-to-peer sync details and [docs/agent-skill.md](docs/agent-skill.md) for the agent CLI skill.

## Development

```sh
# Fast local check loop via Ohm shared build cache
RUSTUP_TOOLCHAIN=ohm make check

# Run headless visual snapshot
RUSTUP_TOOLCHAIN=ohm make snap

# Install pre-commit hooks
make hooks
```
