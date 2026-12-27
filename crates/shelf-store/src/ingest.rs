//! Reusable live clipboard and agent-put ingestion pipeline shared by `shelf-cli`, headless
//! `shelf watch`, and `shelf-desktop`.

use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;

use rusqlite::{Connection, OptionalExtension, params};
use shelf_core::{
    CaptureDecision, ClassificationInput, Clock, PrivacyPolicy, classify, hash_bytes,
};
use shelf_protocol::formats::{
    HANDFUL_UTI, PASTEBOARD_SOURCE_UTI, canonical_rep_rank, is_internal_format, uti_to_mime,
};
use shelf_protocol::{
    ActorMeta, ClipItem, ClipProvenance, ContentHash, ContentKind, DeviceId, FileEntry,
    HandfulManifest, HandfulMember, HandfulPlainSummary, ItemDetails, ItemId, RepresentationMeta,
    SourceAppMeta, render_handful_plain_text,
};

use crate::address::{SOURCE_URL_UTI, copied_from};
use crate::blobs::{BlobStore, StagedBorrow};
use crate::db::{
    CaptureMeta, insert_prepared_capture_in_tx, item_representations_byte_size, read_item,
};
use crate::erase::is_referenced;
use crate::inbox::{
    InboxIdempotencyLookup, InboxIdempotencyRecord, lookup_inbox_idempotency_in_tx,
    record_inbox_idempotency_in_tx,
};
use crate::landing::{self, Landing};
use crate::schema::{self, ROLE_BLOB};
use crate::{ShelfStore, StoreError};

/// Plain-text UTI used for Handful structural summaries.
const PLAIN_TEXT_UTI: &str = "public.utf8-plain-text";
/// Number of leading characters included in Handful plain-text member short IDs (matches CLI/UI).
const SHORT_ID_DIGITS: usize = 12;

/// Borrowed pasteboard representation slice supplied by a platform capture or agent put.
#[derive(Debug, Clone)]
pub struct RawRepresentation {
    pub uti: String,
    pub bytes: Vec<u8>,
}

/// Optional source application context accompanying an ingested clipboard payload.
#[derive(Debug, Clone)]
pub struct IngestSourceApp {
    pub bundle_id: String,
    pub name: String,
    pub accent_argb: Option<u32>,
    pub icon_png: Option<Vec<u8>>,
}

/// Options controlling how an ingested payload is stored.
#[derive(Debug, Default, Clone)]
pub struct IngestOptions {
    pub title_override: Option<String>,
    pub mark_saved: bool,
    pub force_local_only: bool,
    /// When `true`, skips `PrivacyPolicy` (used for explicit user/agent `shelf put` calls).
    pub bypass_privacy_policy: bool,
    /// When `true`, skips generating WebP image thumbnails during ingest so the row commits
    /// immediately; call [`ShelfStore::attach_thumbnail`] on a background worker afterwards.
    pub defer_thumbnail: bool,
}

/// Optional honest actor and sync-safe provenance bundled with [`IngestOptions`] so existing
/// `IngestOptions` struct literals keep compiling untouched.
#[derive(Debug, Clone)]
pub struct IngestMeta<'a> {
    pub options: &'a IngestOptions,
    pub actor: Option<&'a ActorMeta>,
    pub provenance: Option<&'a ClipProvenance>,
}

/// Optional idempotency guard checked and recorded atomically inside the ingest transaction.
#[derive(Debug, Clone, Copy)]
pub struct InboxIdempotencySpec<'a> {
    pub token_id: &'a str,
    pub key: &'a str,
    pub payload_hash: &'a str,
}

/// Outcome of [`ingest_clipboard_items_with_idempotency`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AtomicInboxIngestOutcome {
    Stored {
        item: Box<ClipItem>,
        deduplicated: bool,
        unreadable: Vec<String>,
    },
    IdempotencyHit(InboxIdempotencyRecord),
    IdempotencyConflict,
    Empty,
    Unreadable {
        utis: Vec<String>,
    },
    SkippedByPrivacy,
}

/// One entry in an atomic multi-clip batch submitted to [`ingest_batch_with_idempotency`].
#[derive(Debug, Clone)]
pub struct BatchIngestEntry<'a> {
    pub pasteboard_items: &'a [Vec<RawRepresentation>],
    pub source_app: Option<&'a IngestSourceApp>,
    pub options: &'a IngestOptions,
    pub actor: Option<&'a ActorMeta>,
    pub provenance: Option<&'a ClipProvenance>,
    pub idempotency: Option<InboxIdempotencySpec<'a>>,
    pub role: Option<&'a str>,
}

/// Optional Handful bundle created inside the same transaction as its batch members.
#[derive(Debug, Clone)]
pub struct BatchHandfulSpec<'a> {
    pub title: Option<&'a str>,
    pub mark_saved: bool,
    pub source_app: Option<&'a IngestSourceApp>,
    pub actor: Option<&'a ActorMeta>,
    pub provenance: Option<&'a ClipProvenance>,
    pub idempotency_token_id: Option<&'a str>,
    pub idempotency_key: Option<&'a str>,
}

/// Per-entry outcome reported by [`ingest_batch_with_idempotency`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BatchEntryOutcome {
    Stored {
        item: Box<ClipItem>,
        deduplicated: bool,
        unreadable: Vec<String>,
    },
    IdempotencyHit(InboxIdempotencyRecord),
    Empty,
    Unreadable {
        utis: Vec<String>,
    },
    SkippedByPrivacy,
}

/// Handful bundle outcome reported alongside its validated member list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BatchHandfulOutcome {
    pub entry: BatchEntryOutcome,
    pub members: Vec<HandfulMember>,
}

/// Outcome of [`ingest_batch_with_idempotency`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BatchIngestOutcome {
    Committed {
        entries: Vec<BatchEntryOutcome>,
        handful: Option<BatchHandfulOutcome>,
        all_deduplicated: bool,
    },
    BatchIdempotencyHit(InboxIdempotencyRecord),
    IdempotencyConflict,
}

/// What became of a capture. Anything that went wrong instead is a [`StoreError`], and then nothing
/// was stored.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IngestOutcome {
    /// Stored as a new item or bumped an existing identical item.
    Stored {
        item: Box<ClipItem>,
        deduplicated: bool,
        /// Formats the source app offered but gave no bytes for. The rest was stored.
        unreadable: Vec<String>,
    },
    /// The clipboard held nothing, or only markers that carry no content.
    Empty,
    /// The clipboard offered these formats and gave no bytes for any of them, so there was nothing
    /// to store. The source app may have been too slow, or may have quit.
    Unreadable { utis: Vec<String> },
    /// Skipped by [`PrivacyPolicy`] (concealed UTI or ignored password manager).
    SkippedByPrivacy,
}

/// Classifies, deduplicates, thumbnails, and persists a multi-item clipboard capture (or explicit
/// agent `put`) into `store`.
pub fn ingest_clipboard_items(
    store: &mut ShelfStore,
    pasteboard_items: &[Vec<RawRepresentation>],
    source_app: Option<&IngestSourceApp>,
    privacy: &PrivacyPolicy,
    device_id: &DeviceId,
    clock: &dyn Clock,
    options: &IngestOptions,
) -> Result<IngestOutcome, StoreError> {
    ingest_clipboard_items_with_provenance(
        store,
        pasteboard_items,
        source_app,
        privacy,
        device_id,
        clock,
        &IngestMeta {
            options,
            actor: None,
            provenance: None,
        },
    )
}

/// Like [`ingest_clipboard_items`], plus optional honest actor and sync-safe provenance persisted
/// on new rows and append-only `item_occurrences` (never overwriting the first actor on dedup).
pub fn ingest_clipboard_items_with_provenance(
    store: &mut ShelfStore,
    pasteboard_items: &[Vec<RawRepresentation>],
    source_app: Option<&IngestSourceApp>,
    privacy: &PrivacyPolicy,
    device_id: &DeviceId,
    clock: &dyn Clock,
    meta: &IngestMeta<'_>,
) -> Result<IngestOutcome, StoreError> {
    match ingest_clipboard_items_with_idempotency(
        store,
        pasteboard_items,
        source_app,
        privacy,
        device_id,
        clock,
        meta,
        None,
    )? {
        AtomicInboxIngestOutcome::Stored {
            item,
            deduplicated,
            unreadable,
        } => Ok(IngestOutcome::Stored {
            item,
            deduplicated,
            unreadable,
        }),
        AtomicInboxIngestOutcome::Empty => Ok(IngestOutcome::Empty),
        AtomicInboxIngestOutcome::Unreadable { utis } => Ok(IngestOutcome::Unreadable { utis }),
        AtomicInboxIngestOutcome::SkippedByPrivacy => Ok(IngestOutcome::SkippedByPrivacy),
        AtomicInboxIngestOutcome::IdempotencyHit(_)
        | AtomicInboxIngestOutcome::IdempotencyConflict => Err(StoreError::Io(
            std::io::Error::other("unexpected idempotency outcome without spec"),
        )),
    }
}

struct StagedCapture<'a> {
    candidate: ClipItem,
    files: Vec<StagedBorrow<'a>>,
    unreadable: Vec<String>,
    primary_digest: String,
    rep_set_hash: String,
}

enum StagedEntry<'a> {
    Ready(Box<StagedCapture<'a>>),
    Empty,
    Unreadable { utis: Vec<String> },
    SkippedByPrivacy,
}

fn stage_capture_entry<'a>(
    blobs: &BlobStore,
    pasteboard_items: &'a [Vec<RawRepresentation>],
    source_app: Option<&IngestSourceApp>,
    options: &IngestOptions,
    privacy: &PrivacyPolicy,
    device_id: &DeviceId,
    now_ms: u64,
) -> Result<StagedEntry<'a>, StoreError> {
    let total_reps: usize = pasteboard_items.iter().map(Vec::len).sum();
    if total_reps == 0 {
        return Ok(StagedEntry::Empty);
    }
    let mut utis: Vec<&str> = Vec::with_capacity(total_reps);
    for pb_item in pasteboard_items {
        for r in pb_item {
            utis.push(r.uti.as_str());
        }
    }

    // Always honour concealed/transient pasteboard UTIs even when bundle checks are bypassed.
    let decision = if options.bypass_privacy_policy {
        PrivacyPolicy::empty().evaluate(None, &utis)
    } else {
        privacy.evaluate(source_app.map(|a| a.bundle_id.as_str()), &utis)
    };
    if decision == CaptureDecision::Skip {
        return Ok(StagedEntry::SkippedByPrivacy);
    }
    let is_local_only = options.force_local_only || decision == CaptureDecision::RecordLocalOnly;

    let mut plain_text: Option<Cow<'_, str>> = None;
    let mut explicit_url: Option<String> = None;
    let mut file_paths: Vec<String> = Vec::new();
    let mut image_bytes: Option<&[u8]> = None;
    let mut image_hint: Option<&str> = None;
    let mut image_prio: u8 = 0;
    let mut html_bytes: Option<&[u8]> = None;
    let mut representations: Vec<RepresentationMeta> = Vec::with_capacity(total_reps);
    let mut files: Vec<StagedBorrow<'a>> = Vec::with_capacity(total_reps);
    let mut unreadable: Vec<String> = Vec::new();
    let mut hash_inputs: Vec<u8> = Vec::with_capacity(total_reps * 32 + 32);

    for (item_index, pb_item) in (0u32..).zip(pasteboard_items) {
        for rep in pb_item {
            // Where a clip came from says nothing about what it is, so it is kept beside the formats
            // and not as one of them.
            if should_skip_live_uti(&rep.uti) || rep.uti == SOURCE_URL_UTI {
                continue;
            }
            if rep.bytes.is_empty() {
                unreadable.push(rep.uti.clone());
                continue;
            }
            if plain_text.is_none()
                && matches!(
                    rep.uti.as_str(),
                    "public.utf8-plain-text"
                        | "public.plain-text"
                        | "public.text"
                        | "public.utf16-plain-text"
                        | "public.utf16-external-plain-text"
                )
            {
                let decoded = decode_text_cow(&rep.uti, &rep.bytes);
                if !decoded.is_empty() {
                    plain_text = Some(decoded);
                }
            }
            if html_bytes.is_none() && rep.uti == "public.html" {
                html_bytes = Some(&rep.bytes);
            }
            if explicit_url.is_none() && rep.uti == "public.url" {
                let u = String::from_utf8_lossy(&rep.bytes).trim().to_owned();
                if !u.is_empty() {
                    explicit_url = Some(u);
                }
            }
            if rep.uti == "public.file-url" {
                let raw_url = String::from_utf8_lossy(&rep.bytes);
                let decoded = decode_file_url(&raw_url);
                if !decoded.is_empty() && !file_paths.contains(&decoded) {
                    file_paths.push(decoded);
                }
            }
            let prio = image_uti_priority(&rep.uti);
            if prio > image_prio {
                image_bytes = Some(&rep.bytes);
                image_hint = Some(rep.uti.as_str());
                image_prio = prio;
            }

            let staged = blobs.stage_blob_for_ingest(&rep.bytes)?;
            let blob_hash = staged.hash;
            files.push(staged);
            hash_inputs.extend_from_slice(&blob_hash.0);
            representations.push(RepresentationMeta {
                uti: rep.uti.clone(),
                mime: uti_to_mime(&rep.uti).to_owned(),
                blob_hash,
                byte_size: u64::try_from(rep.bytes.len()).unwrap_or(u64::MAX),
                item_index,
            });
        }
    }

    if representations.is_empty() {
        return Ok(if unreadable.is_empty() {
            StagedEntry::Empty
        } else {
            StagedEntry::Unreadable { utis: unreadable }
        });
    }
    if representations.len() > 1 {
        representations.sort_by(|a, b| {
            a.item_index
                .cmp(&b.item_index)
                .then_with(|| canonical_rep_rank(&a.uti).cmp(&canonical_rep_rank(&b.uti)))
                .then_with(|| a.uti.cmp(&b.uti))
        });
    }
    if plain_text.as_deref().is_none_or(|t| t.trim().is_empty())
        && let Some(bytes) = html_bytes
    {
        let html = String::from_utf8_lossy(bytes);
        plain_text = Some(Cow::Owned(html_to_text(&html)));
    }

    let mut cls = classify(&ClassificationInput {
        plain_text: plain_text.as_deref(),
        explicit_url: explicit_url.as_deref(),
        url_title: None,
        file_paths: &file_paths,
        image_bytes,
        image_hint,
    });

    if !options.defer_thumbnail
        && cls.kind == ContentKind::Image
        && let Some(raw_img) = image_bytes
        && let Ok((thumb, orig_w, orig_h)) = blobs.stage_image_thumb(raw_img)
        && let ItemDetails::Image(meta) = &mut cls.details
    {
        meta.thumb_hash = Some(thumb.hash);
        files.push(thumb.into());
        if meta.width == 0 {
            meta.width = orig_w;
        }
        if meta.height == 0 {
            meta.height = orig_h;
        }
        if meta.width > 0 && meta.height > 0 {
            let label = format!("{} · {}×{}", meta.format.label(), meta.width, meta.height);
            cls.title = Some(label.clone());
            cls.preview_text = label;
        }
    } else if cls.kind == ContentKind::Image
        && let Some(raw_img) = image_bytes
        && let ItemDetails::Image(meta) = &mut cls.details
        && (meta.width == 0 || meta.height == 0)
        && let Some((w, h)) = crate::blobs::image_header::parse_image_dimensions(raw_img)
    {
        if meta.width == 0 {
            meta.width = w;
        }
        if meta.height == 0 {
            meta.height = h;
        }
        if meta.width > 0 && meta.height > 0 {
            let label = format!("{} · {}×{}", meta.format.label(), meta.width, meta.height);
            cls.title = Some(label.clone());
            cls.preview_text = label;
        }
    }

    // What each file looked like when it was copied, so a later fetch can tell an edited one.
    if let ItemDetails::File(meta) = &mut cls.details {
        for entry in &mut meta.entries {
            record_file_version(entry);
            // The same path with new contents is a new thing to have copied.
            if let Some(modified) = entry.modified_at_ms {
                hash_inputs.extend_from_slice(&entry.byte_size.unwrap_or(0).to_be_bytes());
                hash_inputs.extend_from_slice(&modified.to_be_bytes());
            }
        }
    }

    let app_meta = source_app.map(|app| {
        let icon_hash = app
            .icon_png
            .as_deref()
            .filter(|b| !b.is_empty())
            .and_then(|png| blobs.stage_app_icon(png).ok())
            .map(|icon| {
                let hash = icon.hash;
                files.push(icon.into());
                hash
            });
        SourceAppMeta {
            bundle_id: app.bundle_id.clone(),
            name: app.name.clone(),
            accent_argb: app.accent_argb,
            icon_hash,
        }
    });

    let source_url = copied_from(pasteboard_items);
    let search_text = cls.search_text;

    let content_hash = if representations.len() == 1 || matches!(&cls.details, ItemDetails::File(_))
    {
        hash_bytes(&hash_inputs)
    } else {
        let mut h = blake3::Hasher::new();
        for rep in &representations {
            if rep.uti != PASTEBOARD_SOURCE_UTI && !is_internal_format(&rep.uti) {
                h.update(&rep.blob_hash.0);
            }
        }
        ContentHash(*h.finalize().as_bytes())
    };
    let primary_digest = compute_primary_digest(
        plain_text.as_deref(),
        image_bytes,
        &cls.details,
        &representations,
    );
    let rep_set_hash = compute_rep_set_hash(&representations);

    let candidate = ClipItem {
        id: capture_id(content_hash, now_ms),
        created_at_ms: now_ms,
        updated_at_ms: now_ms,
        origin_device: device_id.clone(),
        kind: cls.kind,
        details: cls.details,
        title: options.title_override.clone().or(cls.title),
        preview_text: cls.preview_text,
        search_text,
        content_hash,
        source_app: app_meta,
        source_url,
        representations,
        is_saved: options.mark_saved,
        is_local_only,
        deleted_at_ms: None,
    };

    Ok(StagedEntry::Ready(Box::new(StagedCapture {
        candidate,
        files,
        unreadable,
        primary_digest,
        rep_set_hash,
    })))
}

fn hydrate_stored_item(
    conn: &Connection,
    mut candidate: ClipItem,
    stored_id: ItemId,
    deduplicated: bool,
) -> Result<ClipItem, StoreError> {
    if !deduplicated && stored_id == candidate.id {
        let id_str = candidate.id.to_string();
        if let Some(app) = &mut candidate.source_app {
            struct StoredAppRow {
                updated_at_ms: i64,
                is_saved: i64,
                name: Option<String>,
                accent: Option<i64>,
                icon_hash: Option<String>,
            }
            let row = conn
                .prepare_cached(
                    "SELECT i.updated_at_ms, i.is_saved, a.name, a.accent_argb, a.icon_hash \
                     FROM items i LEFT JOIN apps a ON a.bundle_id = i.source_bundle_id \
                     WHERE i.id = ?1",
                )?
                .query_row(params![id_str], |r| {
                    Ok(StoredAppRow {
                        updated_at_ms: r.get(0)?,
                        is_saved: r.get(1)?,
                        name: r.get(2)?,
                        accent: r.get(3)?,
                        icon_hash: r.get(4)?,
                    })
                })
                .optional()?;
            if let Some(row) = row {
                candidate.updated_at_ms = u64::try_from(row.updated_at_ms).unwrap_or(0);
                candidate.is_saved = row.is_saved != 0;
                if let Some(name) = row.name {
                    app.name = name;
                    app.accent_argb = row.accent.and_then(|v| u32::try_from(v).ok());
                    app.icon_hash = row.icon_hash.and_then(|h| h.parse().ok());
                }
                Ok(candidate)
            } else {
                Ok(read_item(conn, &id_str)?.unwrap_or(candidate))
            }
        } else {
            let row: Option<(i64, i64)> = conn
                .prepare_cached("SELECT updated_at_ms, is_saved FROM items WHERE id = ?1")?
                .query_row(params![id_str], |r| Ok((r.get(0)?, r.get(1)?)))
                .optional()?;
            if let Some((updated_at_ms, is_saved)) = row {
                candidate.updated_at_ms = u64::try_from(updated_at_ms).unwrap_or(0);
                candidate.is_saved = is_saved != 0;
                Ok(candidate)
            } else {
                Ok(read_item(conn, &id_str)?.unwrap_or(candidate))
            }
        }
    } else {
        Ok(read_item(conn, &stored_id.to_string())?.unwrap_or(candidate))
    }
}

/// Like [`ingest_clipboard_items_with_provenance`], with optional `inbox_idempotency` lookup and
/// recording performed inside the **same** `BEGIN IMMEDIATE` transaction as item insertion and
/// blob landing.
///
/// Runs a cheap read-only idempotency check before blob compression and WebP thumbnailing so
/// retries avoid wasted CPU and allocations, while keeping the in-transaction check authoritative.
/// On an idempotency hit or conflict, the transaction rolls back without writing any clips,
/// blobs, or mirror files. Mirror updates happen only after commit succeeds.
#[expect(clippy::too_many_arguments)]
pub fn ingest_clipboard_items_with_idempotency(
    store: &mut ShelfStore,
    pasteboard_items: &[Vec<RawRepresentation>],
    source_app: Option<&IngestSourceApp>,
    privacy: &PrivacyPolicy,
    device_id: &DeviceId,
    clock: &dyn Clock,
    meta: &IngestMeta<'_>,
    idempotency: Option<InboxIdempotencySpec<'_>>,
) -> Result<AtomicInboxIngestOutcome, StoreError> {
    if let Some(spec) = idempotency {
        match store.lookup_inbox_idempotency(spec.token_id, spec.key, spec.payload_hash)? {
            InboxIdempotencyLookup::Match(rec) => {
                return Ok(AtomicInboxIngestOutcome::IdempotencyHit(rec));
            }
            InboxIdempotencyLookup::Conflict => {
                return Ok(AtomicInboxIngestOutcome::IdempotencyConflict);
            }
            InboxIdempotencyLookup::Miss => {}
        }
    }

    let now_ms = clock.now_unix_ms();
    let staged = match stage_capture_entry(
        store.blobs(),
        pasteboard_items,
        source_app,
        meta.options,
        privacy,
        device_id,
        now_ms,
    )? {
        StagedEntry::Ready(cap) => *cap,
        StagedEntry::Empty => return Ok(AtomicInboxIngestOutcome::Empty),
        StagedEntry::Unreadable { utis } => {
            return Ok(AtomicInboxIngestOutcome::Unreadable { utis });
        }
        StagedEntry::SkippedByPrivacy => return Ok(AtomicInboxIngestOutcome::SkippedByPrivacy),
    };

    // Keep the hot capture + search statements resident instead of thrashing rusqlite's 16-slot
    // default LRU statement cache across back-to-back captures.
    store.conn.set_prepared_statement_cache_capacity(32);
    let (stored_id, deduplicated) = match store.insert_capture_with_idempotency(
        &staged.candidate,
        &staged.files,
        clock,
        &CaptureMeta {
            actor: meta.actor,
            provenance: meta.provenance,
            primary_digest: Some(&staged.primary_digest),
            rep_set_hash: Some(&staged.rep_set_hash),
        },
        idempotency,
    )? {
        crate::db::CaptureInsertOutcome::Stored {
            item_id,
            deduplicated,
        } => (item_id, deduplicated),
        crate::db::CaptureInsertOutcome::IdempotencyHit(rec) => {
            return Ok(AtomicInboxIngestOutcome::IdempotencyHit(rec));
        }
        crate::db::CaptureInsertOutcome::IdempotencyConflict => {
            return Ok(AtomicInboxIngestOutcome::IdempotencyConflict);
        }
    };
    let stored = hydrate_stored_item(&store.conn, staged.candidate, stored_id, deduplicated)?;

    if stored.deleted_at_ms.is_none() && !stored.is_local_only {
        store.mirror_item_best_effort(&stored);
    }

    Ok(AtomicInboxIngestOutcome::Stored {
        item: Box::new(stored),
        deduplicated,
        unreadable: staged.unreadable,
    })
}

/// Atomically ingests a batch of clips, optional per-item/batch idempotency receipts, and an
/// optional Handful bundle inside a single SQLite `BEGIN IMMEDIATE` transaction.
///
/// Any idempotency conflict or Handful validation/write error rolls back every row and unlinks
/// every newly staged blob while holding the write lock. Mirror updates run strictly after commit.
pub fn ingest_batch_with_idempotency(
    store: &mut ShelfStore,
    entries: &[BatchIngestEntry<'_>],
    handful: Option<&BatchHandfulSpec<'_>>,
    batch_idempotency: Option<InboxIdempotencySpec<'_>>,
    privacy: &PrivacyPolicy,
    device_id: &DeviceId,
    clock: &dyn Clock,
) -> Result<BatchIngestOutcome, StoreError> {
    if let Some(bspec) = batch_idempotency {
        match store.lookup_inbox_idempotency(bspec.token_id, bspec.key, bspec.payload_hash)? {
            InboxIdempotencyLookup::Match(rec) => {
                return Ok(BatchIngestOutcome::BatchIdempotencyHit(rec));
            }
            InboxIdempotencyLookup::Conflict => {
                return Ok(BatchIngestOutcome::IdempotencyConflict);
            }
            InboxIdempotencyLookup::Miss => {}
        }
    }

    // Stage and classify every entry outside the SQLite write lock.
    let now_ms = clock.now_unix_ms();
    let mut staged_entries: Vec<StagedEntry<'_>> = Vec::with_capacity(entries.len());
    let mut all_member_files: Vec<StagedBorrow<'_>> = Vec::new();
    for entry in entries {
        let mut staged = stage_capture_entry(
            store.blobs(),
            entry.pasteboard_items,
            entry.source_app,
            entry.options,
            privacy,
            device_id,
            now_ms,
        )?;
        if let StagedEntry::Ready(ref mut cap) = staged {
            all_member_files.append(&mut cap.files);
        }
        staged_entries.push(staged);
    }

    store.conn.set_prepared_statement_cache_capacity(32);
    let tx = schema::begin_capture(&store.conn, store.busy_wait)?;
    let mut member_landing = Landing::plan(&tx, &all_member_files)?;
    let mut handful_guard = HandfulFileGuard::default();

    // 1. Authoritative batch idempotency check inside BEGIN IMMEDIATE.
    if let Some(bspec) = batch_idempotency {
        match lookup_inbox_idempotency_in_tx(&tx, bspec.token_id, bspec.key, bspec.payload_hash)? {
            InboxIdempotencyLookup::Match(rec) => {
                return Ok(BatchIngestOutcome::BatchIdempotencyHit(rec));
            }
            InboxIdempotencyLookup::Conflict => {
                return Ok(BatchIngestOutcome::IdempotencyConflict);
            }
            InboxIdempotencyLookup::Miss => {}
        }
    }

    // 2. Authoritative per-entry idempotency check + intra-batch conflict check BEFORE any insert.
    let mut entry_hits: Vec<Option<InboxIdempotencyRecord>> = Vec::with_capacity(entries.len());
    let mut seen_keys: HashMap<(&str, &str), &str> = HashMap::new();
    for entry in entries {
        let Some(spec) = entry.idempotency else {
            entry_hits.push(None);
            continue;
        };
        if let Some(prev_hash) = seen_keys.insert((spec.token_id, spec.key), spec.payload_hash)
            && prev_hash != spec.payload_hash
        {
            return Ok(BatchIngestOutcome::IdempotencyConflict);
        }
        match lookup_inbox_idempotency_in_tx(&tx, spec.token_id, spec.key, spec.payload_hash)? {
            InboxIdempotencyLookup::Match(rec) => entry_hits.push(Some(rec)),
            InboxIdempotencyLookup::Conflict => {
                return Ok(BatchIngestOutcome::IdempotencyConflict);
            }
            InboxIdempotencyLookup::Miss => entry_hits.push(None),
        }
    }

    // 3. Insert every non-replayed entry inside this single transaction.
    struct CollectedMember {
        item_id: ItemId,
        role: Option<String>,
        short_id: String,
        kind: &'static str,
    }
    let mut outcomes: Vec<BatchEntryOutcome> = Vec::with_capacity(entries.len());
    let mut in_batch_records: HashMap<(&str, &str), InboxIdempotencyRecord> = HashMap::new();
    let mut first_meta: Option<(ItemId, ContentKind, u64, u64)> = None;
    let mut last_stored_item: Option<ClipItem> = None;
    let mut last_event_seq: Option<i64> = None;
    let mut all_deduplicated = !entries.is_empty();
    let mut had_incomplete = false;
    let mut seen_member_ids: HashSet<ItemId> = HashSet::with_capacity(entries.len());
    let mut collected_members: Vec<CollectedMember> = if handful.is_some() {
        Vec::with_capacity(entries.len())
    } else {
        Vec::new()
    };

    for ((entry, staged), pre_hit) in entries.iter().zip(staged_entries).zip(entry_hits) {
        if let Some(rec) = pre_hit.or_else(|| {
            entry
                .idempotency
                .and_then(|s| in_batch_records.get(&(s.token_id, s.key)).cloned())
        }) {
            if first_meta.is_none() {
                first_meta = Some((rec.item_id, rec.kind, rec.byte_size, rec.created_at_ms));
            }
            if handful.is_some() && seen_member_ids.insert(rec.item_id) {
                collected_members.push(CollectedMember {
                    item_id: rec.item_id,
                    role: entry.role.map(str::to_owned),
                    short_id: short_item_id(rec.item_id),
                    kind: rec.kind.as_str(),
                });
            }
            outcomes.push(BatchEntryOutcome::IdempotencyHit(rec));
            continue;
        }

        let cap = match staged {
            StagedEntry::Ready(cap) => *cap,
            StagedEntry::Empty => {
                all_deduplicated = false;
                had_incomplete = true;
                outcomes.push(BatchEntryOutcome::Empty);
                continue;
            }
            StagedEntry::Unreadable { utis } => {
                all_deduplicated = false;
                had_incomplete = true;
                outcomes.push(BatchEntryOutcome::Unreadable { utis });
                continue;
            }
            StagedEntry::SkippedByPrivacy => {
                all_deduplicated = false;
                had_incomplete = true;
                outcomes.push(BatchEntryOutcome::SkippedByPrivacy);
                continue;
            }
        };

        let (stored_id, deduplicated, event_seq) = insert_prepared_capture_in_tx(
            &tx,
            device_id,
            &cap.candidate,
            &member_landing,
            clock,
            &CaptureMeta {
                actor: entry.actor,
                provenance: entry.provenance,
                primary_digest: Some(&cap.primary_digest),
                rep_set_hash: Some(&cap.rep_set_hash),
            },
            store.emit_stored_events,
        )?;
        if event_seq.is_some() {
            last_event_seq = event_seq;
        }
        let stored = hydrate_stored_item(&tx, cap.candidate, stored_id, deduplicated)?;
        let byte_size = item_representations_byte_size(&stored);
        if let Some(spec) = entry.idempotency {
            record_inbox_idempotency_in_tx(
                &tx,
                spec.token_id,
                spec.key,
                spec.payload_hash,
                stored.id,
                stored.kind,
                byte_size,
                stored.updated_at_ms,
            )?;
            in_batch_records.insert(
                (spec.token_id, spec.key),
                InboxIdempotencyRecord {
                    item_id: stored.id,
                    kind: stored.kind,
                    byte_size,
                    created_at_ms: stored.updated_at_ms,
                },
            );
        }
        if first_meta.is_none() {
            first_meta = Some((stored.id, stored.kind, byte_size, stored.updated_at_ms));
        }
        if !deduplicated {
            all_deduplicated = false;
        }
        if handful.is_some() && seen_member_ids.insert(stored.id) {
            collected_members.push(CollectedMember {
                item_id: stored.id,
                role: entry.role.map(str::to_owned),
                short_id: short_item_id(stored.id),
                kind: stored.kind.as_str(),
            });
        }
        last_stored_item = Some(stored.clone());
        outcomes.push(BatchEntryOutcome::Stored {
            item: Box::new(stored),
            deduplicated,
            unreadable: cap.unreadable,
        });
    }

    // 4. Optional Handful creation, batch receipt recording, blob landing, and single commit.
    let handful_outcome = if let Some(hspec) = handful
        && !collected_members.is_empty()
    {
        let manifest_members: Vec<HandfulMember> = collected_members
            .iter()
            .map(|m| HandfulMember {
                item_id: m.item_id,
                role: m.role.clone(),
            })
            .collect();
        let manifest = HandfulManifest::new(hspec.title.map(str::to_owned), manifest_members)
            .map_err(|msg| {
                StoreError::Io(std::io::Error::new(std::io::ErrorKind::InvalidInput, msg))
            })?;
        let manifest_bytes = manifest
            .to_json_bytes()
            .map_err(|e| StoreError::Io(std::io::Error::other(e)))?;
        let summaries: Vec<HandfulPlainSummary<'_>> = collected_members
            .iter()
            .zip(&manifest.members)
            .map(|(m, validated)| HandfulPlainSummary {
                short_id: m.short_id.as_str(),
                role: validated.role.as_deref(),
                kind: m.kind,
            })
            .collect();
        let plain_text = render_handful_plain_text(manifest.title.as_deref(), &summaries);
        let handful_reps = vec![
            RawRepresentation {
                uti: PLAIN_TEXT_UTI.to_owned(),
                bytes: plain_text.into_bytes(),
            },
            RawRepresentation {
                uti: HANDFUL_UTI.to_owned(),
                bytes: manifest_bytes,
            },
        ];

        let handful_idem_spec = hspec.idempotency_token_id.zip(hspec.idempotency_key);
        let handful_digest = handful_idem_spec.map(|_| {
            handful_payload_digest_hex(&handful_reps, manifest.title.as_deref(), hspec.mark_saved)
        });
        let handful_hit = if let (Some((tok_id, hkey)), Some(digest)) =
            (handful_idem_spec, handful_digest.as_deref())
        {
            match lookup_inbox_idempotency_in_tx(&tx, tok_id, hkey, digest)? {
                InboxIdempotencyLookup::Match(rec) => Some(rec),
                InboxIdempotencyLookup::Conflict => {
                    return Ok(BatchIngestOutcome::IdempotencyConflict);
                }
                InboxIdempotencyLookup::Miss => None,
            }
        } else {
            None
        };

        let (h_entry, h_meta) = if let Some(rec) = handful_hit {
            let meta = (rec.item_id, rec.kind, rec.byte_size, rec.created_at_ms);
            (BatchEntryOutcome::IdempotencyHit(rec), meta)
        } else {
            let pb_items = [handful_reps];
            let h_opts = IngestOptions {
                title_override: manifest.title.clone(),
                mark_saved: hspec.mark_saved,
                force_local_only: false,
                bypass_privacy_policy: true,
                defer_thumbnail: true,
            };
            let h_staged = match stage_capture_entry(
                store.blobs(),
                &pb_items,
                hspec.source_app,
                &h_opts,
                privacy,
                device_id,
                now_ms,
            )? {
                StagedEntry::Ready(cap) => *cap,
                other => {
                    let msg = match other {
                        StagedEntry::Empty => "handful bundle produced no representations",
                        StagedEntry::Unreadable { .. } => "handful bundle was unreadable",
                        StagedEntry::SkippedByPrivacy => "handful bundle skipped by privacy policy",
                        StagedEntry::Ready(_) => unreachable!(),
                    };
                    return Err(StoreError::Io(std::io::Error::new(
                        std::io::ErrorKind::InvalidInput,
                        msg,
                    )));
                }
            };
            let mut handful_landing = Landing::plan(&tx, &h_staged.files)?;
            let (h_id, h_dedup, h_event_seq) = insert_prepared_capture_in_tx(
                &tx,
                device_id,
                &h_staged.candidate,
                &handful_landing,
                clock,
                &CaptureMeta {
                    actor: hspec.actor,
                    provenance: hspec.provenance,
                    primary_digest: Some(&h_staged.primary_digest),
                    rep_set_hash: Some(&h_staged.rep_set_hash),
                },
                store.emit_stored_events,
            )?;
            if h_event_seq.is_some() {
                last_event_seq = h_event_seq;
            }
            let h_stored = hydrate_stored_item(&tx, h_staged.candidate, h_id, h_dedup)?;
            let h_bytes = item_representations_byte_size(&h_stored);
            if let (Some((tok_id, hkey)), Some(digest)) =
                (handful_idem_spec, handful_digest.as_deref())
            {
                record_inbox_idempotency_in_tx(
                    &tx,
                    tok_id,
                    hkey,
                    digest,
                    h_stored.id,
                    h_stored.kind,
                    h_bytes,
                    h_stored.updated_at_ms,
                )?;
            }
            if !h_dedup {
                all_deduplicated = false;
            }
            let h_meta = (h_stored.id, h_stored.kind, h_bytes, h_stored.updated_at_ms);
            last_stored_item = Some(h_stored.clone());

            if let Some(bspec) = batch_idempotency
                && !had_incomplete
            {
                record_inbox_idempotency_in_tx(
                    &tx,
                    bspec.token_id,
                    bspec.key,
                    bspec.payload_hash,
                    h_meta.0,
                    h_meta.1,
                    h_meta.2,
                    h_meta.3,
                )?;
            }

            // Write member and handful blobs strictly after all validation & idempotency checks.
            member_landing.write(&tx, &store.blobs)?;
            if h_staged.files.iter().all(|f| f.inline) {
                handful_landing.write(&tx, &store.blobs)?;
            } else {
                write_staged_files_guarded(
                    &tx,
                    &store.blobs,
                    &h_staged.files,
                    &member_landing,
                    &mut handful_guard,
                )?;
            }
            drop(handful_landing);
            let commit_res = landing::commit(tx, member_landing);
            if commit_res.is_ok() {
                handful_guard.disarm();
            } else {
                drop(handful_guard);
            }
            commit_res?;

            if last_event_seq.is_some() {
                store.last_capture_seq = last_event_seq;
            }
            if let Some(ref item) = last_stored_item
                && item.deleted_at_ms.is_none()
                && !item.is_local_only
            {
                store.mirror_item_best_effort(item);
            }
            return Ok(BatchIngestOutcome::Committed {
                entries: outcomes,
                handful: Some(BatchHandfulOutcome {
                    entry: BatchEntryOutcome::Stored {
                        item: Box::new(h_stored),
                        deduplicated: h_dedup,
                        unreadable: h_staged.unreadable,
                    },
                    members: manifest.members,
                }),
                all_deduplicated,
            });
        };

        if let Some(bspec) = batch_idempotency
            && !had_incomplete
        {
            record_inbox_idempotency_in_tx(
                &tx,
                bspec.token_id,
                bspec.key,
                bspec.payload_hash,
                h_meta.0,
                h_meta.1,
                h_meta.2,
                h_meta.3,
            )?;
        }
        Some(BatchHandfulOutcome {
            entry: h_entry,
            members: manifest.members,
        })
    } else {
        if let (Some(bspec), Some(meta)) = (batch_idempotency, first_meta)
            && !had_incomplete
        {
            record_inbox_idempotency_in_tx(
                &tx,
                bspec.token_id,
                bspec.key,
                bspec.payload_hash,
                meta.0,
                meta.1,
                meta.2,
                meta.3,
            )?;
        }
        None
    };

    member_landing.write(&tx, &store.blobs)?;
    landing::commit(tx, member_landing)?;
    handful_guard.disarm();

    if last_event_seq.is_some() {
        store.last_capture_seq = last_event_seq;
    }
    if let Some(ref item) = last_stored_item
        && item.deleted_at_ms.is_none()
        && !item.is_local_only
    {
        store.mirror_item_best_effort(item);
    }

    Ok(BatchIngestOutcome::Committed {
        entries: outcomes,
        handful: handful_outcome,
        all_deduplicated,
    })
}

fn short_item_id(id: ItemId) -> String {
    let mut s = id.to_string();
    s.truncate(SHORT_ID_DIGITS);
    s
}

/// Computes a deterministic 64-char lowercase hex digest over a Handful's representations,
/// trimmed title, and `mark_saved` flag using BLAKE3 (matching `shelf-store` and `multipart.rs`).
fn handful_payload_digest_hex(
    reps: &[RawRepresentation],
    title: Option<&str>,
    mark_saved: bool,
) -> String {
    let mut hasher = blake3::Hasher::new();
    hasher.update(b"shelf:handful:v1\0");
    for rep in reps {
        hasher.update(rep.uti.as_bytes());
        hasher.update(&[0]);
        hasher.update(&(rep.bytes.len() as u64).to_le_bytes());
        hasher.update(&rep.bytes);
    }
    hasher.update(&[1]);
    if let Some(t) = title {
        hasher.update(t.as_bytes());
    }
    hasher.update(&[u8::from(mark_saved)]);
    ContentHash(*hasher.finalize().as_bytes()).to_hex()
}

/// Rollback guard for rare non-inline Handful on-disk blobs/icons written inside a batch
/// transaction. Disarmed strictly after `COMMIT` succeeds.
#[derive(Default)]
struct HandfulFileGuard {
    written: Vec<PathBuf>,
    marker: Option<PathBuf>,
}

impl HandfulFileGuard {
    fn disarm(&mut self) {
        self.written.clear();
        if let Some(marker) = self.marker.take() {
            drop(std::fs::remove_file(marker));
        }
    }
}

impl Drop for HandfulFileGuard {
    fn drop(&mut self) {
        for path in &self.written {
            drop(std::fs::remove_file(path));
        }
        if let Some(marker) = &self.marker {
            drop(std::fs::remove_file(marker));
        }
    }
}

#[expect(
    clippy::disallowed_methods,
    reason = "home(files): short-lived crash-recovery breadcrumb in unfinished/ removed right after COMMIT"
)]
fn write_handful_landing_marker(
    unfinished_dir: &std::path::Path,
    entries: &[(i64, ContentHash)],
) -> std::io::Result<PathBuf> {
    use std::sync::atomic::{AtomicU64, Ordering};
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let seq = SEQ.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    let path = unfinished_dir.join(format!(".landing.handful.{pid}.{seq}.ref"));
    let mut body = String::with_capacity(entries.len() * 72);
    for (role, hash) in entries {
        let kind = if *role == ROLE_BLOB { "blob" } else { "thumb" };
        body.push_str(kind);
        body.push(' ');
        body.push_str(&hash.to_hex());
        body.push('\n');
    }
    std::fs::write(&path, body.as_bytes())?;
    Ok(path)
}

fn write_staged_files_guarded(
    conn: &Connection,
    blobs: &BlobStore,
    files: &[StagedBorrow<'_>],
    member_landing: &Landing<'_, StagedBorrow<'_>>,
    guard: &mut HandfulFileGuard,
) -> Result<(), StoreError> {
    let mut seen: HashSet<(ContentHash, i64)> = HashSet::new();
    let mut disk_files: Vec<(&std::path::Path, &[u8])> = Vec::new();
    let mut marker_entries: Vec<(i64, ContentHash)> = Vec::new();
    for file in files {
        if member_landing.brings(file.hash, file.role) || !seen.insert((file.hash, file.role)) {
            continue;
        }
        if !is_referenced(conn, file.hash, file.role)? {
            continue;
        }
        if file.inline {
            conn.prepare_cached(
                "INSERT OR REPLACE INTO inline_blobs (hash, bytes) VALUES (?1, ?2)",
            )?
            .execute(params![file.hash.0, file.bytes.as_ref()])?;
        } else {
            if !file.path.exists() {
                marker_entries.push((file.role, file.hash));
                guard.written.push(file.path.clone());
            }
            disk_files.push((file.path.as_path(), file.bytes.as_ref()));
        }
    }
    if !marker_entries.is_empty() {
        guard.marker = Some(write_handful_landing_marker(
            blobs.unfinished_dir(),
            &marker_entries,
        )?);
    }
    if !disk_files.is_empty() {
        crate::durable::write_all_atomic(
            &disk_files,
            Some(blobs.unfinished_dir()),
            blobs.reach_drive,
        )?;
    }
    Ok(())
}

/// The ID a capture gets. Every version has made it this way and gave imported clips others, so it
/// also tells the two apart: do not change it while stores of schema 4 may still be upgraded.
pub(crate) fn capture_id(content_hash: ContentHash, at_ms: u64) -> ItemId {
    let mut buf = [0u8; 40];
    buf[..32].copy_from_slice(&content_hash.0);
    buf[32..40].copy_from_slice(&at_ms.to_be_bytes());
    let seed = hash_bytes(&buf);
    let mut rand = [0u8; 10];
    rand.copy_from_slice(&seed.0[..10]);
    ItemId::from_unix_ms(at_ms, rand)
}

/// Notes a copied file's size and modified time as they are now, so a later fetch from another
/// device can tell "unchanged" from "edited since". A file that cannot be read keeps neither.
fn record_file_version(entry: &mut FileEntry) {
    let Ok(meta) = std::fs::metadata(&entry.path) else {
        return;
    };
    entry.is_dir = meta.is_dir();
    entry.byte_size = meta.is_file().then_some(meta.len());
    entry.modified_at_ms = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .and_then(|d| u64::try_from(d.as_millis()).ok());
}

/// The readable words of an HTML clip that came without a plain text version.
fn html_to_text(html: &str) -> String {
    // Lowercasing ASCII only keeps every byte offset, so one position indexes both.
    let lower = html.to_ascii_lowercase();
    let mut out = String::new();
    let mut pos = 0;
    while let Some(start) = html[pos..].find('<').map(|i| pos + i) {
        out.push_str(&html[pos..start]);
        let tag = &lower[start + 1..];
        let name = tag
            .split(|c: char| !c.is_ascii_alphanumeric() && !matches!(c, '/' | '!' | '-'))
            .next()
            .unwrap_or("");
        let end = match name {
            n if n.starts_with("!--") => "-->",
            "style" => "</style>",
            "script" => "</script>",
            _ => ">",
        };
        pos = tag
            .find(end)
            .map_or(html.len(), |i| start + 1 + i + end.len());
        let inline = matches!(
            name.trim_start_matches('/'),
            "a" | "b" | "i" | "u" | "em" | "strong" | "span" | "code" | "font" | "mark"
        );
        if !inline && !out.ends_with(['\n', ' ']) {
            out.push('\n');
        }
    }
    out.push_str(&html[pos..]);
    out.replace("&nbsp;", " ")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&amp;", "&")
        .trim()
        .to_owned()
}

fn should_skip_live_uti(uti: &str) -> bool {
    is_internal_format(uti)
        || matches!(
            uti,
            "com.wiheads.paste"
                | "com.raycast.RestoredType"
                | "org.chromium.internal.source-rfh-token"
        )
}

fn image_uti_priority(uti: &str) -> u8 {
    match uti {
        "public.png" => 7,
        "public.jpeg" => 6,
        "org.webmproject.webp" | "public.webp" => 5,
        "com.compuserve.gif" => 4,
        "public.tiff" => 3,
        "public.heic" | "public.heif" => 2,
        "com.apple.uikit.image" => 1,
        _ => 0,
    }
}

fn compute_primary_digest(
    plain_text: Option<&str>,
    image_bytes: Option<&[u8]>,
    details: &ItemDetails,
    representations: &[RepresentationMeta],
) -> String {
    let mut hasher = blake3::Hasher::new();
    hasher.update(b"shelf:primary:v2\0");
    if let Some(text) = plain_text {
        hasher.update(b"text\0");
        hasher.update(text.as_bytes());
    } else if let ItemDetails::File(meta) = details {
        hasher.update(b"file\0");
        for entry in &meta.entries {
            hasher.update(entry.path.as_bytes());
            hasher.update(b"\0");
            if let Some(sz) = entry.byte_size {
                hasher.update(&sz.to_be_bytes());
            }
            if let Some(m) = entry.modified_at_ms {
                hasher.update(&m.to_be_bytes());
            }
        }
    } else if let Some(img) = image_bytes {
        hasher.update(b"image\0");
        hasher.update(img);
    } else if let Some(first) = representations
        .iter()
        .find(|r| r.uti != PASTEBOARD_SOURCE_UTI && !is_internal_format(&r.uti))
    {
        hasher.update(first.uti.as_bytes());
        hasher.update(b"\0");
        hasher.update(&first.blob_hash.0);
    }
    let hex = ContentHash(*hasher.finalize().as_bytes()).to_hex();
    format!("v2:{hex}")
}

fn compute_rep_set_hash(representations: &[RepresentationMeta]) -> String {
    let mut hasher = blake3::Hasher::new();
    hasher.update(b"shelf:repset:v2\0");
    for rep in representations {
        if rep.uti == PASTEBOARD_SOURCE_UTI || is_internal_format(&rep.uti) {
            continue;
        }
        hasher.update(&rep.item_index.to_be_bytes());
        hasher.update(rep.uti.as_bytes());
        hasher.update(b"\0");
        hasher.update(&rep.blob_hash.0);
    }
    let hex = ContentHash(*hasher.finalize().as_bytes()).to_hex();
    format!("v2:{hex}")
}

fn decode_text_cow<'a>(uti: &str, bytes: &'a [u8]) -> Cow<'a, str> {
    if matches!(
        uti,
        "public.utf16-plain-text" | "public.utf16-external-plain-text"
    ) && bytes.len() >= 2
    {
        return Cow::Owned(decode_text(uti, bytes));
    }
    match std::str::from_utf8(bytes) {
        Ok(s) => Cow::Borrowed(s),
        Err(_) => Cow::Owned(String::from_utf8_lossy(bytes).into_owned()),
    }
}

/// Decodes a UTF-8 or UTF-16 (`public.utf16-*`) pasteboard byte slice into UTF-8 text.
#[must_use]
pub fn decode_text(uti: &str, bytes: &[u8]) -> String {
    if matches!(
        uti,
        "public.utf16-plain-text" | "public.utf16-external-plain-text"
    ) && bytes.len() >= 2
    {
        let (be, slice) = if bytes.starts_with(&[0xFE, 0xFF]) {
            (true, &bytes[2..])
        } else if bytes.starts_with(&[0xFF, 0xFE]) {
            (false, &bytes[2..])
        } else {
            (false, bytes)
        };
        let units: Vec<u16> = slice
            .as_chunks::<2>()
            .0
            .iter()
            .map(|&pair| {
                if be {
                    u16::from_be_bytes(pair)
                } else {
                    u16::from_le_bytes(pair)
                }
            })
            .collect();
        return String::from_utf16_lossy(&units);
    }
    String::from_utf8_lossy(bytes).into_owned()
}

fn decode_file_url(raw: &str) -> String {
    let trimmed = raw.trim().trim_end_matches('\0');
    let without = trimmed
        .strip_prefix("file://localhost")
        .or_else(|| trimmed.strip_prefix("file://"))
        .unwrap_or(trimmed);
    let bytes = without.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let (Some(hi), Some(lo)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2]))
        {
            out.push((hi << 4) | lo);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

const fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}
