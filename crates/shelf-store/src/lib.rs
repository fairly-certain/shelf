//! Local persistence engine for Shelf (Phase 1): SQLite WAL + FTS5 search index, content-addressed
//! Zstd blob store, compact WebP thumbnail cache, and append-only `sync_ops` journal.

use std::path::PathBuf;

/// Configuration for opening a local Shelf store directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoreConfig {
    /// Root data directory containing `history.sqlite`, `blobs/`, and `thumbs/`.
    pub root_dir: PathBuf,
    /// SQLite page cache ceiling in KiB (negative `PRAGMA cache_size` value).
    pub sqlite_cache_kib: u32,
}

impl StoreConfig {
    /// Constructs a store configuration with Shelf's default low-memory 4 MiB SQLite cache cap.
    #[must_use]
    pub const fn new(root_dir: PathBuf) -> Self {
        Self {
            root_dir,
            sqlite_cache_kib: 4_096,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_cache_cap_is_four_mebibytes() {
        let cfg = StoreConfig::new(PathBuf::from("/tmp/shelf-test"));
        assert_eq!(cfg.sqlite_cache_kib, 4_096);
    }
}
