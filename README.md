# Shelf

Native, ultra-low-memory visual clipboard shelf and cross-device pasteboard engine for the Fairly Certain suite, built in Rust with [Anomaly Rune](https://github.com/fairly-certain/rune).

## Goals
- **Instant bottom-edge visual shelf**: open/close with a global hotkey (`⌘⇧B`), filter across 23,000+ items in `< 5 ms`, and paste directly into the previous app.
- **Super low resource footprint**: `< 20 MB` idle RSS, `< 45 MB` open RSS, compact Zstd content-addressed blobs, and lazy WebP thumbnails.
- **Rich content recognition**: colours (swatches + conversions), code (syntax-highlighted with `rune-highlights`), links, images, files (QuickLook thumbnails + live path status), and structured text.
- **Zero cloud lock-in, cross-device ready**: local-first today on macOS, architected from Day 1 for Linux desktop and sovereign E2EE peer-to-peer sync across macOS, Linux, iOS, and Android.

## Architecture & Plan
See [shelf-plan.md](shelf-plan.md) for the crate dependency graph, memory budget, Paste.app lossless migration pipeline, and phased roadmap.

## Development

```sh
# Fast local check loop via Ohm shared build cache
RUSTUP_TOOLCHAIN=ohm make check

# Run headless visual snapshot
RUSTUP_TOOLCHAIN=ohm make snap

# Install pre-commit hooks
make hooks
```
