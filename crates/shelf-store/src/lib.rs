//! Local persistence engine for Shelf: SQLite WAL + external-content FTS5 search index,
//! content-addressed Zstd blob store, bounded WebP thumbnail cache, and append-only `sync_ops`
//! journal for Phase 6 sovereign peer sync.

mod address;
pub mod blobs;
pub mod db;
pub mod durable;
mod erase;
pub mod events;
pub mod inbox;
pub mod ingest;
mod landing;
pub mod listeners;
pub mod mem_index;
pub mod mirror;
pub mod ocr;
mod read_projection;
mod remote;
mod row_codec;
mod schema;
mod search;
mod site_icons;
mod sync_peers;
#[cfg(test)]
mod tests;
pub mod transfer;
pub mod vectors;

use thiserror::Error;

pub use address::{SOURCE_URL_UTI, copied_from};
pub use blobs::{BlobStore, INLINE_BLOB_MAX_BYTES, MAX_THUMB_EDGE_PX, StagedFile};
pub use db::{
    AgentClientApprovals, BackfillReport, DedupeMode, ItemDigests, RemoteApplyOutcome,
    RemoteBatchOutcome, ShareState, ShelfStore, StoreConfig, StoreStats, default_data_dir,
};
pub use erase::{EraseReport, HistoryRetention, SETTING_HISTORY_RETENTION, Unfinished};
pub use events::{
    AgentReadsSummary, BeforeImageRecord, DurableEvent, EVENT_KIND_BEFORE_IMAGE, EVENT_KIND_COPIED,
    EVENT_KIND_COPIED_AGAIN, EVENT_KIND_COPIED_OUT, EVENT_KIND_ERASED, EVENT_KIND_HANDOFF,
    EVENT_KIND_PASTED, EVENT_KIND_SEARCH_MISS, EVENT_KIND_STORED, EVENT_KIND_TRIGGER,
};
pub use inbox::{
    CreatedInboxToken, DEFAULT_HANDOFF_TTL_SECS, DEFAULT_INBOX_MAX_AGE_SECS, DEFAULT_INBOX_PORT,
    HandoffOfferRecord, HandoffStatus, INBOX_TOKEN_PREFIX, InboxAuditEntry, InboxCapability,
    InboxIdempotencyLookup, InboxIdempotencyRecord, InboxTokenRecord, InboxTokenScope,
    MAX_HANDOFF_TTL_SECS, MIN_HANDOFF_TTL_SECS, RevokeInboxOutcome, SETTING_INBOX_LISTEN_PORT,
    SETTING_INBOX_PUBLIC_URL, SETTING_INBOX_TOKENS, detect_tailscale_serve_url,
    discover_local_inbox_url, is_local_inbox_listening, local_inbox_port,
    parse_tailscale_serve_url, validate_inbox_public_url, validate_token_name,
};
pub use ingest::{
    AtomicInboxIngestOutcome, BatchEntryOutcome, BatchHandfulOutcome, BatchHandfulSpec,
    BatchIngestEntry, BatchIngestOutcome, InboxIdempotencySpec, IngestMeta, IngestOptions,
    IngestOutcome, IngestSourceApp, RawRepresentation, ingest_batch_with_idempotency,
    ingest_clipboard_items, ingest_clipboard_items_with_idempotency,
    ingest_clipboard_items_with_provenance,
};
pub use listeners::{
    AUTO_WAIT_LISTENER_TTL_SECS, AtomicInboxTriggerOutcome, DEFAULT_LISTENER_TTL_SECS,
    MAX_ACTIVE_LISTENERS, MAX_LISTENER_ACTION_CHARS, MAX_LISTENER_ACTIONS, MAX_LISTENER_ID_CHARS,
    MAX_LISTENER_NAME_CHARS, MAX_LISTENER_TTL_SECS, MAX_TRIGGER_REQUEST_ID_LEN,
    MIN_LISTENER_TTL_SECS, PublicTriggerListener, RegisterListenerOutcome, TriggerListenerRecord,
    UnregisterListenerOutcome, validate_listener_actions, validate_listener_id,
    validate_listener_name, validate_trigger_request_id,
};
pub use mem_index::{MemIndex, MemIndexStats, MemSearchResult, SearchOptions, highlight_ranges};
pub use mirror::{SETTING_MIRROR_LATEST_DIR, validate_mirror_dir};
pub use ocr::{MAX_IMAGE_BLOB_BYTES, MAX_OCR_TEXT_BYTES, OcrPendingImage, OcrRecord, OcrStats};
pub use read_projection::{
    ItemReadStatus, MAX_HANDFUL_MANIFEST_BYTES, ProjectedHandful, ProjectedHandfulMember,
};
pub use search::{SearchCursor, SearchPage, SearchWork, WallTime};
pub use site_icons::{MAX_SITE_ICON_BYTES, SiteIcon, Wait, clean_icon, dots_of};
pub use sync_peers::SyncPeerRecord;
pub use transfer::{
    ContentPart, ContentSource, Grant, MissingPart, Partial, PartialAccess, Received, Unavailable,
    UnreadPartial,
};
pub use vectors::{
    DEFAULT_MEANING_MIN_SCORE, DEFAULT_VECTOR_DIM, MAX_EMBED_INPUT_BYTES, MAX_VECTOR_DIM,
    MIN_VECTOR_DIM, SearchMissPair, VectorHit, VectorIndex, VectorPendingClip, VectorStats,
    embed_input_for_item, embed_text_hash, item_matches_query, quantise_int8,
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
