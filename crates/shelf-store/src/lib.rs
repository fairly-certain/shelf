//! Local persistence engine for Shelf: SQLite WAL + external-content FTS5 search index,
//! content-addressed Zstd blob store, bounded WebP thumbnail cache, and append-only `sync_ops`
//! journal for Phase 6 sovereign peer sync.

pub mod blobs;
pub mod db;
pub mod durable;
pub mod ingest;
pub mod transfer;

use thiserror::Error;

pub use blobs::{BlobStore, MAX_THUMB_EDGE_PX};
pub use db::{
    DedupeMode, RemoteApplyOutcome, RemoteBatchOutcome, SearchPage, ShareState, ShelfStore,
    StoreConfig, StoreStats, SyncPeerRecord, default_data_dir,
};
pub use ingest::{
    IngestOptions, IngestOutcome, IngestSourceApp, RawRepresentation, ingest_clipboard_items,
};
pub use transfer::{
    ContentPart, ContentSource, Grant, MissingPart, Partial, Received, Unavailable,
};

/// Errors produced by local SQLite, blob, or thumbnail operations.
#[derive(Debug, Error)]
pub enum StoreError {
    /// Filesystem I/O failure.
    #[error("store I/O error: {0}")]
    Io(#[from] std::io::Error),
    /// SQLite database error.
    #[error("sqlite error: {0}")]
    Sqlite(#[from] rusqlite::Error),
    /// JSON serialization/deserialization error.
    #[error("json error: {0}")]
    Json(#[from] serde_json::Error),
    /// Protocol identifier parse error.
    #[error("protocol error: {0}")]
    Protocol(#[from] shelf_protocol::ProtocolError),
    /// Zstd compression or decompression failure.
    #[error("compression error: {0}")]
    Compression(String),
    /// Image decoding or WebP thumbnail encoding failure.
    #[error("image error: {0}")]
    Image(String),
}
