//! Local persistence engine for Shelf: SQLite WAL + external-content FTS5 search index,
//! content-addressed Zstd blob store, bounded WebP thumbnail cache, and append-only `sync_ops`
//! journal for Phase 6 sovereign peer sync.

pub mod blobs;
pub mod db;
pub mod durable;
mod erase;
pub mod ingest;
mod landing;
mod remote;
mod schema;
mod search;
#[cfg(test)]
mod tests;
pub mod transfer;

use thiserror::Error;

pub use blobs::{BlobStore, MAX_THUMB_EDGE_PX, StagedFile};
pub use db::{
    DedupeMode, RemoteApplyOutcome, RemoteBatchOutcome, ShareState, ShelfStore, StoreConfig,
    StoreStats, SyncPeerRecord, default_data_dir,
};
pub use erase::{EraseReport, Unfinished};
pub use ingest::{
    IngestOptions, IngestOutcome, IngestSourceApp, RawRepresentation, ingest_clipboard_items,
};
pub use search::{SearchCursor, SearchPage};
pub use transfer::{
    ContentPart, ContentSource, Grant, MissingPart, Partial, PartialAccess, Received, Unavailable,
    UnreadPartial,
};

/// Errors produced by local SQLite, blob, or thumbnail operations.
#[derive(Debug, Error)]
pub enum StoreError {
    /// Another process held the database for longer than the busy timeout. Nothing was changed.
    #[error("Shelf's history is busy in another process, so nothing was changed")]
    Busy,
    /// The disk has no room left. Nothing was changed.
    #[error("the disk is full, so nothing was changed")]
    DiskFull,
    /// The database was written by a newer Shelf than this one.
    #[error(
        "Shelf's history was written by a newer version (schema {found}, this one knows {known})"
    )]
    NewerSchema {
        /// Schema revision found on disk.
        found: i64,
        /// Newest schema revision this build understands.
        known: i64,
    },
    /// A paired device's clock is so far ahead that its changes would outrank ours for days.
    /// Nothing was changed, and the same changes are welcome once the clocks agree.
    #[error(
        "the other machine's clock is {} hours ahead of this one. Set both to the right time and sync carries on",
        .by_ms / 3_600_000
    )]
    ClockAhead {
        /// How far ahead it is.
        by_ms: u64,
    },
    /// Filesystem I/O failure.
    #[error("store I/O error: {0}")]
    Io(#[source] std::io::Error),
    /// SQLite database error.
    #[error("sqlite error: {0}")]
    Sqlite(#[source] rusqlite::Error),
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

impl From<std::io::Error> for StoreError {
    fn from(err: std::io::Error) -> Self {
        match err.kind() {
            std::io::ErrorKind::StorageFull | std::io::ErrorKind::QuotaExceeded => Self::DiskFull,
            _ => Self::Io(err),
        }
    }
}

impl From<rusqlite::Error> for StoreError {
    fn from(err: rusqlite::Error) -> Self {
        match err.sqlite_error_code() {
            Some(rusqlite::ErrorCode::DatabaseBusy | rusqlite::ErrorCode::DatabaseLocked) => {
                Self::Busy
            }
            Some(rusqlite::ErrorCode::DiskFull) => Self::DiskFull,
            _ => Self::Sqlite(err),
        }
    }
}
