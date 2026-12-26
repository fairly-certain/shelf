//! SQLite WAL + external-content FTS5 store, source-app cache, settings, and append-only
//! `sync_ops` journal (designated `home(sqlite)` for workspace lints).

use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::atomic::{AtomicI64, AtomicU64, Ordering};
use std::time::Duration;

use rusqlite::types::ValueRef;
use rusqlite::{
    Connection, ErrorCode, OptionalExtension, Transaction, TransactionBehavior, params,
};
use serde::de::{DeserializeSeed, SeqAccess, Visitor};
use serde::{Deserialize, Serialize};
use shelf_core::{
    AgentAction, AgentAuditEntry, AgentPolicy, Clock, PrivacyPolicy, TIME_ALLOWANCE_MS, hash_bytes,
};
use shelf_protocol::{
    ActorAttestation, ActorKind, ActorMeta, ClipEvent, ClipEventKind, ClipItem, ClipProvenance,
    ClipTrailSummary, CodeLanguage, CodeMeta, ColourMeta, ContentHash, ContentKind, DeviceId, Hlc,
    ImageFormat, ImageMeta, ItemDetails, ItemId, ItemOccurrence, LinkMeta, RepresentationMeta,
    SourceAppMeta, SourceContext, SyncOp, SyncOpKind, TextMeta, TokenHint,
};

use crate::StoreError;
use crate::address::{self, site_of};
use crate::blobs::{BlobStore, StagedBorrow, StagedFile, StagedView};
use crate::erase::is_erased;
use crate::events;
use crate::landing::{self, Landing};
use crate::remote::heard_so_far;
use crate::schema::{self, SCHEMA_VERSION, add_refs, free_recency};

/// Settings key storing serialized [`AgentPolicy`].
const SETTING_AGENT_POLICY: &str = "agent_policy";
/// Settings key storing serialized [`AgentClientApprovals`].
const SETTING_AGENT_CLIENT_APPROVALS: &str = "agent_client_approvals";

/// Per-client approval and revocation list stored in `settings`.
///
/// NOTE: On a shared local UID this is an explicit **user preference** (matching `@pasteapp/mcp`),
/// not a cryptographic security sandbox.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentClientApprovals {
    /// When `true`, unseen MCP clients must be explicitly approved before their first call succeeds.
    #[serde(default)]
    pub require_first_call_approval: bool,
    /// Client names approved by the user (`client_name -> approved_at_ms`).
    #[serde(default)]
    pub approved: BTreeMap<String, u64>,
    /// Client names revoked by the user (`client_name -> revoked_at_ms`). Revocation always wins.
    #[serde(default)]
    pub revoked: BTreeMap<String, u64>,
}

impl AgentClientApprovals {
    /// Normalises a client identifier for matching.
    #[must_use]
    pub fn key(client: &str) -> String {
        client.trim().to_ascii_lowercase()
    }

    /// Returns `Ok(())` when `client` is permitted, or an error string explaining why it is blocked.
    pub fn check(&self, client: &str) -> Result<(), String> {
        let key = Self::key(client);
        if self.revoked.contains_key(&key) {
            return Err(format!(
                "agent client '{client}' is revoked in Shelf settings"
            ));
        }
        if self.require_first_call_approval && !self.approved.contains_key(&key) {
            return Err(format!(
                "agent client '{client}' awaits first-call approval in Shelf settings"
            ));
        }
        Ok(())
    }

    /// Approves `client`, clearing any prior revocation entry.
    pub fn approve(&mut self, client: &str, now_ms: u64) {
        let key = Self::key(client);
        self.revoked.remove(&key);
        self.approved.insert(key, now_ms);
    }

    /// Revokes `client`, removing any prior approval entry.
    pub fn revoke(&mut self, client: &str, now_ms: u64) {
        let key = Self::key(client);
        self.approved.remove(&key);
        self.revoked.insert(key, now_ms);
    }
}

/// Optional versioned digests stored alongside an item in schema v8.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ItemDigests {
    pub primary_digest: Option<String>,
    pub rep_set_hash: Option<String>,
}

/// Outcome of [`ShelfStore::insert_capture_with_idempotency`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum CaptureInsertOutcome {
    Stored { item_id: ItemId, deduplicated: bool },
    IdempotencyHit(crate::inbox::InboxIdempotencyRecord),
    IdempotencyConflict,
}

/// Optional provenance and versioned-digest metadata passed to `ShelfStore::insert_capture`.
#[derive(Debug, Default)]
pub(crate) struct CaptureMeta<'a> {
    pub(crate) actor: Option<&'a ActorMeta>,
    pub(crate) provenance: Option<&'a ClipProvenance>,
    pub(crate) primary_digest: Option<&'a str>,
    pub(crate) rep_set_hash: Option<&'a str>,
}

/// Resolves Shelf's canonical local data directory (`SHELF_DATA_DIR` env override, else
/// `~/Library/Application Support/dev.fairlycertain.shelf` on macOS or `$XDG_DATA_HOME/shelf` on
/// Linux/Unix).
#[must_use]
pub fn default_data_dir() -> PathBuf {
    if let Ok(override_dir) = std::env::var("SHELF_DATA_DIR")
        && !override_dir.trim().is_empty()
    {
        return PathBuf::from(override_dir);
    }
    #[cfg(target_os = "macos")]
    {
        if let Ok(home) = std::env::var("HOME") {
            return PathBuf::from(home)
                .join("Library")
                .join("Application Support")
                .join("dev.fairlycertain.shelf");
        }
    }
    if let Ok(xdg) = std::env::var("XDG_DATA_HOME")
        && !xdg.trim().is_empty()
    {
        return PathBuf::from(xdg).join("shelf");
    }
    if let Ok(home) = std::env::var("HOME") {
        return PathBuf::from(home)
            .join(".local")
            .join("share")
            .join("shelf");
    }
    std::env::temp_dir().join("shelf")
}

/// Configuration for opening a local Shelf store directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoreConfig {
    /// Root data directory containing `history.sqlite`, `blobs/`, and `thumbs/`.
    pub root_dir: PathBuf,
    /// SQLite page cache ceiling in KiB (applied as negative `PRAGMA cache_size`).
    pub sqlite_cache_kib: u32,
    /// Bounded `PRAGMA mmap_size` in bytes for fast FTS5 scans without excessive RSS.
    pub mmap_bytes: u64,
}

impl StoreConfig {
    /// Constructs a store configuration with Shelf's default low-memory 4 MiB SQLite cache cap
    /// and 32 MiB mmap window.
    #[must_use]
    pub const fn new(root_dir: PathBuf) -> Self {
        Self {
            root_dir,
            sqlite_cache_kib: 4_096,
            mmap_bytes: 32 * 1024 * 1024,
        }
    }
}

/// Strategy used when inserting an item whose `content_hash` + `kind` already exists.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DedupeMode {
    /// Live capture behaviour: bump existing non-deleted item's `updated_at_ms` to the top.
    BumpExisting,
    /// Migration / sync behaviour: keep distinct items if their IDs differ; ignore identical IDs.
    PreserveHistory,
}

/// Paired remote sync peer persisted in `sync_peers`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SyncPeerRecord {
    /// Iroh Ed25519 endpoint identifier (canonical peer authentication identity).
    pub endpoint_id: String,
    /// Human-friendly peer label (e.g. `"macbook"`, `"linux-workstation"`).
    pub name: String,
    /// Direct socket addresses (`ip:port`) advertised by the peer (LAN / Tailscale).
    pub addrs: Vec<String>,
    /// Optional operator-owned custom relay URL.
    pub relay_url: Option<String>,
    /// Highest remote `sync_ops.seq` pulled from this peer.
    pub last_pulled_seq: i64,
    /// Highest local `sync_ops.seq` pushed to this peer.
    pub last_pushed_seq: i64,
    /// Last successful contact timestamp (Unix ms).
    pub last_seen_ms: Option<u64>,
    /// Pairing creation timestamp (Unix ms).
    pub created_at_ms: u64,
    /// When `true`, all incoming/outgoing connections with this peer are refused.
    pub revoked: bool,
    /// When a person approved this pairing (Unix ms). `None` is a request still waiting for one,
    /// and nothing flows in either direction until then.
    pub approved_at_ms: Option<u64>,
    /// What a person should know about the last contact: why it failed when they have to do something
    /// about it (update Shelf, approve this device on the other machine, free some space), or that
    /// something was left behind. Cleared by the next contact with nothing to say.
    pub last_error: Option<String>,
}

impl SyncPeerRecord {
    /// Whether clips may flow to and from this peer.
    #[must_use]
    pub const fn is_active(&self) -> bool {
        self.approved_at_ms.is_some() && !self.revoked
    }
}

/// Whether an item's own content and edits may still be offered to other devices.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShareState {
    /// Live and shareable.
    Active,
    /// Deleted here but still inside the undo window, so not yet decided.
    Hidden {
        /// When it was hidden (Unix ms).
        since_ms: u64,
    },
    /// Deleted for good, local-only, or no longer stored. Only its tombstone may be sent.
    Never,
}

/// Outcome of applying a remote [`SyncOp`] via HLC reconciliation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RemoteApplyOutcome {
    /// Remote op inserted, updated or erased a local item (without echoing a duplicate `sync_op`).
    Applied,
    /// Remote op was stale, duplicate, or refused (`is_local_only`).
    Ignored,
}

/// Outcome of applying a batch of remote [`SyncOp`]s inside a single SQLite transaction.
#[derive(Debug, Clone, Default)]
pub struct RemoteBatchOutcome {
    pub applied: u32,
    pub ignored: u32,
    pub max_seq: i64,
    /// Content of the clips the batch added, or named again, that has not arrived for them yet.
    pub still_missing: Vec<(ItemId, RepresentationMeta)>,
}

/// Aggregate storage diagnostics.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct StoreStats {
    pub active_items: u64,
    pub saved_items: u64,
    /// Clips erased here or on another device, of which only the ID remains.
    pub tombstoned_items: u64,
    pub source_apps: u64,
    pub sync_ops: u64,
    pub db_bytes: u64,
}

/// Summary of compact history backfill into `sync_ops`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct BackfillReport {
    pub eligible: u64,
    pub queued: u64,
    pub skipped: u64,
    pub db_bytes_before: u64,
    pub db_bytes_after: u64,
}

/// Local persistence facade combining SQLite WAL + FTS5 with [`BlobStore`].
#[derive(Debug)]
pub struct ShelfStore {
    pub(crate) conn: Connection,
    pub(crate) blobs: BlobStore,
    pub(crate) db_path: PathBuf,
    pub(crate) device_id: DeviceId,
    pub(crate) boot_epoch: AtomicU64,
    pub(crate) last_capture_seq: Option<i64>,
    pub(crate) emit_stored_events: bool,
    pub(crate) mirror_latest_dir: Option<PathBuf>,
    pub(crate) mirror_data_version: AtomicI64,
}

impl ShelfStore {
    /// Opens or initialises `history.sqlite`, `blobs/`, and `thumbs/` under `config.root_dir`.
    pub fn open(config: &StoreConfig, device_id: DeviceId) -> Result<Self, StoreError> {
        Self::open_with(config, device_id, true)
    }

    /// Opens a store that never waits for the drive, so a crash of the machine can lose or damage it.
    ///
    /// For tests in other crates whose store is thrown away with the test. It is its own function, not
    /// a field of [`StoreConfig`], so no setting can reach it, and `clippy.toml` forbids other
    /// crates to call it.
    #[doc(hidden)]
    pub fn open_for_test_without_drive(
        config: &StoreConfig,
        device_id: DeviceId,
    ) -> Result<Self, StoreError> {
        Self::open_with(config, device_id, false)
    }

    #[expect(
        clippy::disallowed_methods,
        reason = "home(sqlite): ShelfStore owns SQLite lifecycle and memory-cap pragmas"
    )]
    fn open_with(
        config: &StoreConfig,
        device_id: DeviceId,
        reach_drive: bool,
    ) -> Result<Self, StoreError> {
        std::fs::create_dir_all(&config.root_dir)?;
        let mut blobs = BlobStore::open(&config.root_dir)?;
        blobs.reach_drive = reach_drive;
        let db_path = config.root_dir.join("history.sqlite");
        let mut conn = Connection::open(&db_path)?;
        // Take the write lock when a transaction starts. One that starts as a reader cannot wait
        // for another writer: SQLite refuses it at once, whatever the busy timeout says.
        conn.set_transaction_behavior(TransactionBehavior::Immediate);

        apply_pragmas(&conn, config.sqlite_cache_kib, config.mmap_bytes)?;
        if !reach_drive {
            conn.pragma_update(None, "synchronous", "OFF")?;
        }
        let found = schema::user_version(&conn)?;
        if found > SCHEMA_VERSION {
            return Err(StoreError::NewerSchema {
                found,
                known: SCHEMA_VERSION,
            });
        }
        schema::upgrade(&mut conn, &blobs)?;
        if blobs.has_unfinished()
            && let Ok(lock) = conn.transaction()
        {
            drop(blobs.clear_unfinished(&lock));
        }

        let boot_epoch = AtomicU64::new(events::load_or_init_boot_epoch(&conn)?);
        let mirror_latest_dir = crate::mirror::load_mirror_dir_from_db(&conn)?;
        let mirror_data_version = AtomicI64::new(crate::mirror::query_data_version(&conn)?);
        Ok(Self {
            conn,
            blobs,
            db_path,
            device_id,
            boot_epoch,
            last_capture_seq: None,
            emit_stored_events: false,
            mirror_latest_dir,
            mirror_data_version,
        })
    }

    /// Returns a reference to the underlying content-addressed blob & thumbnail store.
    #[must_use]
    pub const fn blobs(&self) -> &BlobStore {
        &self.blobs
    }

    /// Returns the path to `history.sqlite`.
    #[must_use]
    pub fn db_path(&self) -> &Path {
        &self.db_path
    }

    /// Upserts a source application record (`apps` table) together with its icon.
    pub fn upsert_app(
        &self,
        app: &SourceAppMeta,
        icon: &[StagedFile],
        updated_at_ms: u64,
    ) -> Result<(), StoreError> {
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        let mut landing = Landing::plan(&tx, icon)?;
        upsert_app_in_conn(&tx, app, updated_at_ms)?;
        landing.write(&tx, &self.blobs)?;
        landing::commit(tx, landing)
    }

    /// Inserts or deduplicates a single clipboard item and appends a `sync_ops` journal entry when
    /// `!item.is_local_only`.
    ///
    /// Returns `(stored_item_id, was_deduplicated)`.
    pub fn insert_item(
        &mut self,
        item: &ClipItem,
        mode: DedupeMode,
        clock: &dyn Clock,
    ) -> Result<(ItemId, bool), StoreError> {
        let tx = self.conn.transaction()?;
        let none = Landing::default();
        let res = insert_item_in_tx(&tx, &self.device_id, item, &none, mode, clock)?;
        tx.commit()?;
        if item.deleted_at_ms.is_none() && !item.is_local_only {
            self.mirror_item_best_effort(item);
        }
        Ok(res)
    }

    /// Stores one capture, its row and its files, under one `BEGIN IMMEDIATE` lock and with one
    /// flush, optionally checking and recording an `inbox_idempotency` row inside the exact same
    /// transaction before landing any blobs or rows.
    ///
    /// On a new row, writes optional `actor`, `provenance`, `primary_digest`, and `rep_set_hash`.
    /// On a dedup hit, **never overwrites** the first actor's `items.actor_*` or `provenance_json`;
    /// instead it appends an entry to `item_occurrences` so both actors stay preserved.
    pub(crate) fn insert_capture_with_idempotency(
        &mut self,
        item: &ClipItem,
        files: &[StagedBorrow<'_>],
        clock: &dyn Clock,
        meta: &CaptureMeta<'_>,
        idempotency: Option<crate::ingest::InboxIdempotencySpec<'_>>,
    ) -> Result<CaptureInsertOutcome, StoreError> {
        let tx = schema::begin_capture(&self.conn)?;
        if let Some(spec) = idempotency {
            match crate::inbox::lookup_inbox_idempotency_in_tx(
                &tx,
                spec.token_id,
                spec.key,
                spec.payload_hash,
            )? {
                crate::inbox::InboxIdempotencyLookup::Match(entry) => {
                    return Ok(CaptureInsertOutcome::IdempotencyHit(entry));
                }
                crate::inbox::InboxIdempotencyLookup::Conflict => {
                    return Ok(CaptureInsertOutcome::IdempotencyConflict);
                }
                crate::inbox::InboxIdempotencyLookup::Miss => {}
            }
        }
        let mut landing = Landing::plan(&tx, files)?;
        let (id, deduplicated, event_seq) = insert_prepared_capture_in_tx(
            &tx,
            &self.device_id,
            item,
            &landing,
            clock,
            meta,
            self.emit_stored_events,
        )?;
        landing.write(&tx, &self.blobs)?;
        if let Some(spec) = idempotency {
            let byte_size = if deduplicated {
                read_item(&tx, &id.to_string())?.map_or_else(
                    || item_representations_byte_size(item),
                    |stored| item_representations_byte_size(&stored),
                )
            } else {
                item_representations_byte_size(item)
            };
            crate::inbox::record_inbox_idempotency_in_tx(
                &tx,
                spec.token_id,
                spec.key,
                spec.payload_hash,
                id,
                item.kind,
                byte_size,
                item.updated_at_ms,
            )?;
        }
        landing::commit(tx, landing)?;
        self.last_capture_seq = event_seq;
        Ok(CaptureInsertOutcome::Stored {
            item_id: id,
            deduplicated,
        })
    }

    /// Inserts a batch of items inside one SQLite transaction (fast path for Paste migration), and
    /// those of `files` that they need. A clip erased earlier stays away, and so do its files.
    ///
    /// Returns `(inserted_count, deduplicated_count)`.
    pub fn insert_batch(
        &mut self,
        items: &[ClipItem],
        files: &[StagedFile],
        mode: DedupeMode,
        clock: &dyn Clock,
        record_sync_ops: bool,
    ) -> Result<(u64, u64), StoreError> {
        let tx = self.conn.transaction()?;
        let mut landing = Landing::plan(&tx, files)?;
        let mut inserted = 0u64;
        let mut deduped = 0u64;
        for item in items {
            let (_, was_deduped) = if record_sync_ops {
                insert_item_in_tx(&tx, &self.device_id, item, &landing, mode, clock)?
            } else {
                let now_ms = clock.now_unix_ms();
                let (id, placed) = insert_item_no_op_in_tx(&tx, item, &landing, mode, now_ms)?;
                (id, placed != Placed::New)
            };
            if was_deduped {
                deduped += 1;
            } else {
                inserted += 1;
            }
        }
        landing.write(&tx, &self.blobs)?;
        landing::commit(tx, landing)?;
        Ok((inserted, deduped))
    }

    /// Fetches a single item, hidden or not, by [`ItemId`]. An erased item is gone.
    pub fn get_item(&self, id: ItemId) -> Result<Option<ClipItem>, StoreError> {
        read_item(&self.conn, &id.to_string())
    }

    /// Whether a clip was copied on another device.
    pub fn is_received(&self, id: ItemId) -> Result<bool, StoreError> {
        let received = self
            .conn
            .prepare_cached("SELECT received FROM items WHERE id = ?1")?
            .query_row(params![id.to_string()], |r| r.get(0))
            .optional()?;
        Ok(received.unwrap_or(false))
    }

    /// Like [`Self::ids_starting_with`], but also finds hidden and erased items. Use it to act on a
    /// start of an ID that someone was given earlier: after the item they meant is gone, the same
    /// start must not come to mean another one.
    pub fn ids_ever_starting_with(
        &self,
        digits: &str,
        limit: usize,
    ) -> Result<Vec<ItemId>, StoreError> {
        let (from, to) = id_range(digits);
        let ids: Vec<String> = self
            .conn
            .prepare_cached(
                "SELECT id FROM items WHERE id >= ?1 AND id < ?2
                 UNION SELECT item_id FROM tombstones WHERE item_id >= ?1 AND item_id < ?2
                 LIMIT ?3",
            )?
            .query_map(
                params![from, to, i64::try_from(limit).unwrap_or(i64::MAX)],
                |r| r.get(0),
            )?
            .collect::<Result<_, _>>()?;
        Ok(ids.iter().filter_map(|id| id.parse().ok()).collect())
    }

    /// Finds up to `limit` live items whose ID starts with these lowercase hex digits (no hyphens).
    pub fn ids_starting_with(&self, digits: &str, limit: usize) -> Result<Vec<ItemId>, StoreError> {
        let (from, to) = id_range(digits);
        // The `+` keeps SQLite on the ID index. It prefers one on `deleted_at_ms`, and every row.
        let mut stmt = self.conn.prepare_cached(
            "SELECT id FROM items
             WHERE id >= ?1 AND id < ?2 AND +deleted_at_ms IS NULL
             ORDER BY id LIMIT ?3",
        )?;
        let rows = stmt.query_map(
            params![from, to, i64::try_from(limit).unwrap_or(i64::MAX)],
            |r| r.get::<_, String>(0),
        )?;
        let ids = rows.collect::<Result<Vec<_>, _>>()?;
        Ok(ids
            .iter()
            .filter_map(|id| ItemId::from_str(id).ok())
            .collect())
    }

    /// Loads [`PrivacyPolicy`] merging default password-manager ignores with any user-configured
    /// `ignored_bundles` stored in `settings` (including preferences migrated from Paste).
    pub fn load_privacy_policy(&self) -> Result<PrivacyPolicy, StoreError> {
        let mut policy = PrivacyPolicy::default();
        if let Some(extra) = self.get_setting::<Vec<String>>("ignored_bundles")? {
            for bundle in extra {
                if !bundle.trim().is_empty() {
                    policy.ignore_bundle(bundle);
                }
            }
        }
        Ok(policy)
    }

    /// Loads [`AgentPolicy`] from `settings`, falling back to [`AgentPolicy::default`] (all three
    /// local agent capabilities enabled by default).
    pub fn load_agent_policy(&self) -> Result<AgentPolicy, StoreError> {
        Ok(self
            .get_setting::<AgentPolicy>(SETTING_AGENT_POLICY)?
            .unwrap_or_default())
    }

    /// Persists [`AgentPolicy`] into `settings`.
    pub fn save_agent_policy(&self, policy: &AgentPolicy) -> Result<(), StoreError> {
        self.set_setting(SETTING_AGENT_POLICY, policy)
    }

    /// Loads per-client approval/revocation preferences (user preference, not a UID sandbox).
    pub fn load_agent_client_approvals(&self) -> Result<AgentClientApprovals, StoreError> {
        Ok(self
            .get_setting::<AgentClientApprovals>(SETTING_AGENT_CLIENT_APPROVALS)?
            .unwrap_or_default())
    }

    /// Persists per-client approval/revocation preferences.
    pub fn save_agent_client_approvals(
        &self,
        approvals: &AgentClientApprovals,
    ) -> Result<(), StoreError> {
        self.set_setting(SETTING_AGENT_CLIENT_APPROVALS, approvals)
    }

    /// Records a user approval for `client`.
    pub fn approve_agent_client(&self, client: &str, clock: &dyn Clock) -> Result<(), StoreError> {
        let mut approvals = self.load_agent_client_approvals()?;
        approvals.approve(client, clock.now_unix_ms());
        self.save_agent_client_approvals(&approvals)
    }

    /// Revokes `client` so subsequent calls under that name are denied.
    pub fn revoke_agent_client(&self, client: &str, clock: &dyn Clock) -> Result<(), StoreError> {
        let mut approvals = self.load_agent_client_approvals()?;
        approvals.revoke(client, clock.now_unix_ms());
        self.save_agent_client_approvals(&approvals)
    }

    /// Checks whether `client` is allowed under current per-client approval/revocation settings.
    pub fn check_agent_client_allowed(&self, client: &str) -> Result<(), String> {
        match self.load_agent_client_approvals() {
            Ok(approvals) => approvals.check(client),
            Err(err) => Err(err.to_string()),
        }
    }

    /// Appends an occurrence row for `item_id` without overwriting the item's first actor/provenance.
    pub fn record_occurrence(
        &self,
        item_id: ItemId,
        at_ms: u64,
        origin_device: &DeviceId,
        actor: &ActorMeta,
        provenance: Option<&ClipProvenance>,
    ) -> Result<bool, StoreError> {
        let Some(seq) = item_seq(&self.conn, &item_id.to_string())? else {
            return Ok(false);
        };
        record_occurrence_in_tx(
            &self.conn,
            seq,
            item_id,
            at_ms,
            origin_device,
            actor,
            provenance,
        )?;
        Ok(true)
    }

    /// Returns append-only provenance occurrences recorded for `id`, newest first.
    pub fn item_occurrences(&self, id: ItemId) -> Result<Vec<ItemOccurrence>, StoreError> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT seq, item_id, at_ms, origin_device, actor_kind, actor_attestation,
                    actor_name, actor_bundle_id, provenance_json
             FROM item_occurrences
             WHERE item_id = ?1
             ORDER BY at_ms DESC, seq DESC",
        )?;
        let rows = stmt.query_map(params![id.to_string()], |r| {
            let seq: i64 = r.get(0)?;
            let item_str = lossy_text(r, 1)?;
            let at_ms = u64::try_from(r.get::<_, i64>(2)?).unwrap_or(0);
            let origin_device = DeviceId::new(lossy_text(r, 3)?);
            let kind = ActorKind::from_str(&lossy_text(r, 4)?).unwrap_or(ActorKind::Human);
            let attestation = ActorAttestation::from_str(&lossy_text(r, 5)?)
                .unwrap_or(ActorAttestation::Observed);
            let name: Option<String> = r.get(6)?;
            let bundle_id: Option<String> = r.get(7)?;
            let prov_json: Option<String> = r.get(8)?;
            let provenance = prov_json
                .as_deref()
                .and_then(|j| serde_json::from_str::<ClipProvenance>(j).ok())
                .filter(|p| !p.is_empty());
            Ok(ItemOccurrence {
                seq: Some(seq),
                item_id: item_id_or_digest(&item_str),
                at_ms,
                origin_device,
                actor: ActorMeta {
                    kind,
                    attestation,
                    name,
                    bundle_id,
                },
                provenance,
            })
        })?;
        rows.collect::<Result<Vec<_>, _>>()
            .map_err(StoreError::from)
    }

    /// Reads the item's first-recorded actor and sync-safe provenance (if present).
    pub fn item_provenance(
        &self,
        id: ItemId,
    ) -> Result<(Option<ActorMeta>, Option<ClipProvenance>), StoreError> {
        struct ProvRow {
            kind_s: Option<String>,
            att_s: Option<String>,
            name: Option<String>,
            bundle_id: Option<String>,
            prov_json: Option<String>,
        }
        let row: Option<ProvRow> = self
            .conn
            .prepare_cached(
                "SELECT actor_kind, actor_attestation, actor_name, source_bundle_id, provenance_json
                 FROM items WHERE id = ?1",
            )?
            .query_row(params![id.to_string()], |r| {
                Ok(ProvRow {
                    kind_s: r.get(0)?,
                    att_s: r.get(1)?,
                    name: r.get(2)?,
                    bundle_id: r.get(3)?,
                    prov_json: r.get(4)?,
                })
            })
            .optional()?;
        let Some(ProvRow {
            kind_s,
            att_s,
            name,
            bundle_id,
            prov_json,
        }) = row
        else {
            return Ok((None, None));
        };
        let actor = match (kind_s, att_s) {
            (Some(k), Some(a)) => Some(ActorMeta {
                kind: ActorKind::from_str(&k).unwrap_or(ActorKind::Human),
                attestation: ActorAttestation::from_str(&a).unwrap_or(ActorAttestation::Observed),
                name,
                bundle_id,
            }),
            _ => None,
        };
        let provenance = prov_json
            .as_deref()
            .and_then(|j| serde_json::from_str::<ClipProvenance>(j).ok())
            .filter(|p| !p.is_empty());
        Ok((actor, provenance))
    }

    /// Batched read of `(actor, provenance, received)` for a page of clips (avoids per-card N+1
    /// queries in desktop card loading).
    #[allow(clippy::type_complexity)]
    pub fn get_item_provenances(
        &self,
        ids: &[ItemId],
    ) -> Result<HashMap<ItemId, (Option<ActorMeta>, Option<ClipProvenance>, bool)>, StoreError>
    {
        let mut out = HashMap::new();
        for chunk in ids.chunks(500) {
            let marks = vec!["?"; chunk.len()].join(", ");
            let sql = format!(
                "SELECT id, actor_kind, actor_attestation, actor_name, source_bundle_id, provenance_json, received
                 FROM items
                 WHERE id IN ({marks})"
            );
            let mut stmt = self.conn.prepare(&sql)?;
            let params_vec: Vec<String> = chunk.iter().map(ToString::to_string).collect();
            let rows = stmt.query_map(rusqlite::params_from_iter(params_vec.iter()), |r| {
                let id_str = lossy_text(r, 0)?;
                let kind_s: Option<String> = r.get(1)?;
                let att_s: Option<String> = r.get(2)?;
                let name: Option<String> = r.get(3)?;
                let bundle_id: Option<String> = r.get(4)?;
                let prov_json: Option<String> = r.get(5)?;
                let received: bool = r.get::<_, i64>(6)? != 0;
                Ok((id_str, kind_s, att_s, name, bundle_id, prov_json, received))
            })?;
            for row in rows {
                let (id_str, kind_s, att_s, name, bundle_id, prov_json, received) = row?;
                if let Ok(id) = ItemId::from_str(&id_str) {
                    let actor = match (kind_s, att_s) {
                        (Some(k), Some(a)) => Some(ActorMeta {
                            kind: ActorKind::from_str(&k).unwrap_or(ActorKind::Human),
                            attestation: ActorAttestation::from_str(&a)
                                .unwrap_or(ActorAttestation::Observed),
                            name,
                            bundle_id,
                        }),
                        _ => None,
                    };
                    let provenance = prov_json
                        .as_deref()
                        .and_then(|j| serde_json::from_str::<ClipProvenance>(j).ok())
                        .filter(|p| !p.is_empty());
                    out.insert(id, (actor, provenance, received));
                }
            }
        }
        Ok(out)
    }

    /// Reads versioned `primary_digest` and `rep_set_hash` stored for `id`.
    pub fn item_digests(&self, id: ItemId) -> Result<ItemDigests, StoreError> {
        let row: Option<(Option<String>, Option<String>)> = self
            .conn
            .prepare_cached("SELECT primary_digest, rep_set_hash FROM items WHERE id = ?1")?
            .query_row(params![id.to_string()], |r| Ok((r.get(0)?, r.get(1)?)))
            .optional()?;
        Ok(match row {
            Some((primary_digest, rep_set_hash)) => ItemDigests {
                primary_digest,
                rep_set_hash,
            },
            None => ItemDigests::default(),
        })
    }

    /// Appends an entry to the `agent_audit` log for visibility into local agent pasteboard access.
    ///
    /// `detail` must not repeat what was searched for or found. The log outlives the clips, and
    /// words typed to find a clip are often the clip.
    pub fn record_agent_audit(
        &self,
        agent_name: &str,
        action: AgentAction,
        item_id: Option<ItemId>,
        detail: Option<&str>,
        clock: &dyn Clock,
    ) -> Result<(), StoreError> {
        let id_str = item_id.map(|id| id.to_string());
        self.conn.execute(
            "INSERT INTO agent_audit (timestamp_ms, agent_name, action, item_id, detail)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![
                to_i64(clock.now_unix_ms()),
                agent_name,
                action.as_str(),
                id_str,
                detail,
            ],
        )?;
        Ok(())
    }

    /// Reads the newest `limit` entries from `agent_audit`.
    pub fn recent_agent_audit(&self, limit: usize) -> Result<Vec<AgentAuditEntry>, StoreError> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT seq, timestamp_ms, agent_name, action, item_id, detail
             FROM agent_audit
             ORDER BY seq DESC
             LIMIT ?1",
        )?;
        let rows = stmt.query_map(params![i64::try_from(limit).unwrap_or(50)], |r| {
            let item_str: Option<String> = r.get(4)?;
            let item_id = item_str
                .as_deref()
                .map(ItemId::from_str)
                .transpose()
                .map_err(sql_conv_err)?;
            Ok(AgentAuditEntry {
                seq: r.get(0)?,
                timestamp_ms: u64::try_from(r.get::<_, i64>(1)?).unwrap_or(0),
                agent_name: r.get(2)?,
                action: r.get(3)?,
                item_id,
                detail: r.get(5)?,
            })
        })?;
        rows.collect::<Result<Vec<_>, _>>()
            .map_err(StoreError::from)
    }

    /// Toggles the Saved / Starred flag (`⌘S`) and records a `SetSaved` sync op. The clip keeps its
    /// place in the list: starring is not using.
    pub fn set_saved(
        &mut self,
        id: ItemId,
        is_saved: bool,
        clock: &dyn Clock,
    ) -> Result<bool, StoreError> {
        let tx = self.conn.transaction()?;
        let changed = set_saved_in_tx(&tx, &self.device_id, id, is_saved, clock)?;
        tx.commit()?;
        Ok(changed)
    }

    /// Sets or clears a clip's title independently of its star and recency, keeping FTS5 in sync
    /// and emitting a `SetTitle` sync op (or full announcement if not yet announced) when
    /// shareable.
    pub fn set_title(
        &mut self,
        id: ItemId,
        title: Option<String>,
        clock: &dyn Clock,
    ) -> Result<bool, StoreError> {
        let tx = self.conn.transaction()?;
        let is_local_only: Option<bool> = tx
            .query_row(
                "UPDATE items SET title = ?1 WHERE id = ?2 AND deleted_at_ms IS NULL
                 RETURNING is_local_only",
                params![title.as_deref(), id.to_string()],
                |r| r.get(0),
            )
            .optional()?;
        if is_local_only == Some(false) {
            let op = announcement(&tx, &self.device_id, id, None)?
                .unwrap_or(SyncOpKind::SetTitle { title });
            append_sync_op(&tx, &self.device_id, clock.now_unix_ms(), id, op)?;
        }
        tx.commit()?;
        Ok(is_local_only.is_some())
    }

    /// Queues compact `backfill_item` rows (empty `payload_json`) for active, non-local-only,
    /// locally captured items that do not yet have an `insert_item` or `backfill_item` entry in
    /// `sync_ops`, ordered newest-first.
    ///
    /// Outgoing sync hydrates each `backfill_item` row from `items` on demand, avoiding duplicating
    /// full `ClipItem` JSON inside `sync_ops`.
    pub fn backfill_sync_ops(
        &mut self,
        clock: &dyn Clock,
        limit: Option<usize>,
        dry_run: bool,
    ) -> Result<BackfillReport, StoreError> {
        let db_bytes_before = std::fs::metadata(&self.db_path).map_or(0, |m| m.len());
        let eligible_i64: i64 = self.conn.query_row(
            "SELECT count(*)
             FROM items i
             WHERE i.deleted_at_ms IS NULL
               AND i.is_local_only = 0
               AND i.received = 0
               AND NOT EXISTS (
                   SELECT 1 FROM sync_ops o
                   WHERE o.item_id = i.id
                     AND o.op_kind IN ('insert_item', 'backfill_item')
                     AND o.hlc_device = ?1
               )",
            params![self.device_id.as_str()],
            |r| r.get(0),
        )?;
        let eligible = u64::try_from(eligible_i64).unwrap_or(0);
        if dry_run || eligible == 0 || limit == Some(0) {
            return Ok(BackfillReport {
                eligible,
                queued: 0,
                skipped: eligible,
                db_bytes_before,
                db_bytes_after: db_bytes_before,
            });
        }

        let candidates: Vec<(String, u64, u64)> = match limit {
            Some(max_rows) => {
                let mut stmt = self.conn.prepare(
                    "SELECT i.id, max(i.updated_at_ms, 0), max(i.created_at_ms, 0)
                     FROM items i
                     WHERE i.deleted_at_ms IS NULL
                       AND i.is_local_only = 0
                       AND i.received = 0
                       AND NOT EXISTS (
                           SELECT 1 FROM sync_ops o
                           WHERE o.item_id = i.id
                             AND o.op_kind IN ('insert_item', 'backfill_item')
                             AND o.hlc_device = ?1
                       )
                     ORDER BY i.updated_at_ms DESC, i.seq DESC
                     LIMIT ?2",
                )?;
                stmt.query_map(
                    params![
                        self.device_id.as_str(),
                        i64::try_from(max_rows).unwrap_or(i64::MAX)
                    ],
                    |r| {
                        Ok((
                            r.get::<_, String>(0)?,
                            u64::try_from(r.get::<_, i64>(1)?).unwrap_or(0),
                            u64::try_from(r.get::<_, i64>(2)?).unwrap_or(0),
                        ))
                    },
                )?
                .collect::<Result<Vec<_>, _>>()?
            }
            None => {
                let mut stmt = self.conn.prepare(
                    "SELECT i.id, max(i.updated_at_ms, 0), max(i.created_at_ms, 0)
                     FROM items i
                     WHERE i.deleted_at_ms IS NULL
                       AND i.is_local_only = 0
                       AND i.received = 0
                       AND NOT EXISTS (
                           SELECT 1 FROM sync_ops o
                           WHERE o.item_id = i.id
                             AND o.op_kind IN ('insert_item', 'backfill_item')
                             AND o.hlc_device = ?1
                       )
                     ORDER BY i.updated_at_ms DESC, i.seq DESC",
                )?;
                stmt.query_map(params![self.device_id.as_str()], |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        u64::try_from(r.get::<_, i64>(1)?).unwrap_or(0),
                        u64::try_from(r.get::<_, i64>(2)?).unwrap_or(0),
                    ))
                })?
                .collect::<Result<Vec<_>, _>>()?
            }
        };

        let now_ms = clock.now_unix_ms();
        let mut queued = 0u64;
        for chunk in candidates.chunks(500) {
            let tx = self.conn.transaction()?;
            {
                let mut insert_op = tx.prepare_cached(
                    "INSERT INTO sync_ops (
                         op_id, hlc_wall_ms, hlc_counter, hlc_device,
                         item_id, op_kind, payload_json, created_at_ms
                     ) VALUES (?1, ?2, 0, ?3, ?4, 'backfill_item', '', ?5)",
                )?;
                let mut seed_state = tx.prepare_cached(
                    "INSERT OR IGNORE INTO item_sync_state (
                         item_id, last_hlc_wall, last_hlc_counter, last_hlc_device,
                         early_saved, early_used_ms,
                         title_hlc_wall, title_hlc_counter, title_hlc_device,
                         early_title, early_title_set
                     ) VALUES (?1, ?2, 0, ?3, 0, 0, ?2, 0, ?3, NULL, 0)",
                )?;
                for (item_id, updated_at_ms, created_at_ms) in chunk {
                    let raw_wall_ms = if *updated_at_ms > 0 {
                        *updated_at_ms
                    } else {
                        *created_at_ms
                    };
                    let wall_ms = if raw_wall_ms > shelf_core::merge::LAST_WALL_MS {
                        now_ms.min(shelf_core::merge::LAST_WALL_MS)
                    } else {
                        raw_wall_ms
                    };
                    let op_id = ItemId::from_unix_ms(now_ms, os_random_10_bytes()).to_string();
                    insert_op.execute(params![
                        op_id,
                        to_i64(wall_ms),
                        self.device_id.as_str(),
                        item_id,
                        to_i64(now_ms),
                    ])?;
                    seed_state.execute(params![
                        item_id,
                        to_i64(wall_ms),
                        self.device_id.as_str()
                    ])?;
                    queued += 1;
                }
            }
            tx.commit()?;
        }

        let db_bytes_after = std::fs::metadata(&self.db_path).map_or(0, |m| m.len());
        Ok(BackfillReport {
            eligible,
            queued,
            skipped: eligible.saturating_sub(queued),
            db_bytes_before,
            db_bytes_after,
        })
    }

    /// Records that a clip was just used here, which puts it on top on every device. Returns `false`
    /// when there is no such clip to list.
    pub fn mark_used(&mut self, id: ItemId, clock: &dyn Clock) -> Result<bool, StoreError> {
        let tx = self.conn.transaction()?;
        let found: Option<(i64, bool)> = tx
            .query_row(
                "SELECT seq, is_local_only FROM items WHERE id = ?1 AND deleted_at_ms IS NULL",
                params![id.to_string()],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        let Some((seq, is_local_only)) = found else {
            return Ok(false);
        };
        let now_ms = clock.now_unix_ms();
        let at_ms = next_use(&tx, &self.device_id, now_ms)?;
        set_used(&tx, seq, to_i64(at_ms))?;
        if !is_local_only {
            let news = news_of_use(&tx, &self.device_id, id, at_ms, None)?;
            append_sync_op(&tx, &self.device_id, now_ms, id, news)?;
        }
        tx.commit()?;
        drop(self.sync_cached_settings());
        if self.mirror_latest_dir.is_some()
            && let Ok(Some(item)) = self.get_item(id)
        {
            self.mirror_item_best_effort(&item);
        }
        Ok(true)
    }

    /// Reads append-only `sync_ops` rows after `after_seq` for Phase 7 peer sync.
    pub fn sync_ops_since(
        &self,
        after_seq: i64,
        limit: usize,
    ) -> Result<Vec<(i64, SyncOp)>, StoreError> {
        self.sync_ops_for_peer_since(after_seq, None, limit)
    }

    /// Reads append-only `sync_ops` rows after `after_seq`, optionally skipping ops whose HLC
    /// device matches `exclude_device` and defensively refusing any `is_local_only` item in SQL
    /// and Rust so `LIMIT` is never starved by local-only rows. Compact `backfill_item` rows are
    /// hydrated from `items` on demand.
    pub fn sync_ops_for_peer_since(
        &self,
        after_seq: i64,
        exclude_device: Option<&str>,
        limit: usize,
    ) -> Result<Vec<(i64, SyncOp)>, StoreError> {
        struct RawOpRow {
            seq: i64,
            op_id: String,
            hlc_wall_ms: i64,
            hlc_counter: u16,
            hlc_device: String,
            item_id: String,
            op_kind: String,
            payload_json: String,
        }
        let mut stmt = self.conn.prepare_cached(
            "SELECT seq, op_id, hlc_wall_ms, hlc_counter, hlc_device, item_id, op_kind, payload_json
             FROM sync_ops
             WHERE seq > ?1
               AND (?2 IS NULL OR hlc_device != ?2)
               AND (
                   (
                       op_kind IN ('backfill_item', 'relay_item')
                       AND EXISTS (
                           SELECT 1 FROM items i
                           WHERE i.id = sync_ops.item_id
                             AND i.deleted_at_ms IS NULL
                             AND i.is_local_only = 0
                       )
                   )
                   OR (
                       op_kind NOT IN ('backfill_item', 'relay_item')
                       AND json_valid(payload_json)
                       AND coalesce(json_extract(payload_json, '$.kind.item.is_local_only'), 0) = 0
                   )
               )
             ORDER BY seq ASC
             LIMIT ?3",
        )?;
        let rows = stmt.query_map(
            params![
                after_seq,
                exclude_device,
                i64::try_from(limit).unwrap_or(256)
            ],
            |r| {
                Ok(RawOpRow {
                    seq: r.get(0)?,
                    op_id: r.get(1)?,
                    hlc_wall_ms: r.get(2)?,
                    hlc_counter: r.get(3)?,
                    hlc_device: r.get(4)?,
                    item_id: r.get(5)?,
                    op_kind: r.get(6)?,
                    payload_json: r.get(7)?,
                })
            },
        )?;
        let mut out = Vec::new();
        let mut backfill_stmt = None;
        for row in rows {
            let raw = row?;
            if raw.op_kind == "backfill_item" || raw.op_kind == "relay_item" {
                let (Ok(op_id), Ok(item_id)) =
                    (ItemId::from_str(&raw.op_id), ItemId::from_str(&raw.item_id))
                else {
                    continue;
                };
                let stmt = match backfill_stmt.as_mut() {
                    Some(stmt) => stmt,
                    None => backfill_stmt.insert(
                        self.conn
                            .prepare_cached(&format!("{} WHERE i.id = ?1", select_sync_items()))?,
                    ),
                };
                let Ok(Some((item, true))) =
                    stmt.query_row(params![raw.item_id], read_row).optional()
                else {
                    continue;
                };
                if item.deleted_at_ms.is_some() || item.is_local_only {
                    continue;
                }
                let wall_ms = u64::try_from(raw.hlc_wall_ms).unwrap_or(0);
                out.push((
                    raw.seq,
                    SyncOp {
                        op_id,
                        hlc: Hlc::new(wall_ms, raw.hlc_counter, DeviceId::new(raw.hlc_device)),
                        item_id,
                        kind: SyncOpKind::InsertItem {
                            item: Box::new(item),
                        },
                    },
                ));
                continue;
            }
            // One operation that another version wrote must not hold up all the others for good.
            let Ok(op) = serde_json::from_str::<SyncOp>(&raw.payload_json) else {
                continue;
            };
            if matches!(&op.kind, SyncOpKind::InsertItem { item } if item.is_local_only) {
                continue;
            }
            out.push((raw.seq, op));
        }
        Ok(out)
    }

    /// Returns the highest local `sync_ops.seq` (or `0` if empty).
    pub fn latest_sync_seq(&self) -> Result<i64, StoreError> {
        let max_seq: Option<i64> =
            self.conn
                .query_row("SELECT max(seq) FROM sync_ops", [], |r| r.get(0))?;
        Ok(max_seq.unwrap_or(0))
    }

    /// Whether content belonging to `id` may still be offered to other devices.
    pub fn share_state(&self, id: ItemId) -> Result<ShareState, StoreError> {
        let row: Option<(Option<i64>, bool)> = self
            .conn
            .prepare_cached("SELECT deleted_at_ms, is_local_only FROM items WHERE id = ?1")?
            .query_row(params![id.to_string()], |r| Ok((r.get(0)?, r.get(1)?)))
            .optional()?;
        // An erased clip has no row, so anything still here is live or waiting for undo to run out.
        Ok(match row {
            None | Some((_, true)) => ShareState::Never,
            Some((None, false)) => ShareState::Active,
            Some((Some(since), false)) => ShareState::Hidden {
                since_ms: u64::try_from(since).unwrap_or(0),
            },
        })
    }

    /// Records a request to pair with `peer` and writes it to the audit log.
    ///
    /// A new or previously revoked peer waits for [`Self::approve_peer`]: until a person approves
    /// it, nothing is sent to it or accepted from it. For a peer that is already approved this only
    /// refreshes its name and addresses. Returns the stored record.
    pub fn request_peer(
        &self,
        peer: &SyncPeerRecord,
        actor: &str,
        clock: &dyn Clock,
    ) -> Result<SyncPeerRecord, StoreError> {
        let now = to_i64(clock.now_unix_ms());
        let addrs_json = serde_json::to_string(&peer.addrs)?;
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        tx.execute(
            "DELETE FROM sync_peers WHERE endpoint_id = ?1 AND revoked = 1",
            params![peer.endpoint_id],
        )?;
        tx.execute(
            "INSERT INTO sync_peers (endpoint_id, name, addrs_json, relay_url, created_at_ms)
             VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT(endpoint_id) DO UPDATE SET
                 name = excluded.name,
                 addrs_json = excluded.addrs_json,
                 relay_url = excluded.relay_url",
            params![peer.endpoint_id, peer.name, addrs_json, peer.relay_url, now],
        )?;
        audit_peer(
            &tx,
            now,
            actor,
            "pair_request",
            &peer.endpoint_id,
            &peer.name,
        )?;
        tx.commit()?;
        self.get_sync_peer(&peer.endpoint_id)?
            .ok_or_else(|| rusqlite::Error::QueryReturnedNoRows.into())
    }

    /// Approves a waiting pairing request on behalf of a person. Returns `false` when there is no
    /// such request (already approved, rejected, or revoked).
    pub fn approve_peer(
        &self,
        endpoint_id: &str,
        actor: &str,
        clock: &dyn Clock,
    ) -> Result<bool, StoreError> {
        self.decide_peer(
            "UPDATE sync_peers SET approved_at_ms = ?2
             WHERE endpoint_id = ?1 AND approved_at_ms IS NULL AND revoked = 0
             RETURNING name",
            endpoint_id,
            actor,
            "pair_approve",
            clock,
        )
    }

    /// Turns down a waiting pairing request and forgets it. Returns `false` when there is none.
    pub fn reject_peer(
        &self,
        endpoint_id: &str,
        actor: &str,
        clock: &dyn Clock,
    ) -> Result<bool, StoreError> {
        self.decide_peer(
            "DELETE FROM sync_peers
             WHERE endpoint_id = ?1 AND approved_at_ms IS NULL AND revoked = 0 AND ?2 IS NOT NULL
             RETURNING name",
            endpoint_id,
            actor,
            "pair_reject",
            clock,
        )
    }

    /// Revokes a peer so all future incoming and outgoing sync connections are rejected.
    pub fn revoke_sync_peer(
        &self,
        endpoint_id: &str,
        actor: &str,
        clock: &dyn Clock,
    ) -> Result<bool, StoreError> {
        self.decide_peer(
            "UPDATE sync_peers SET revoked = 1
             WHERE endpoint_id = ?1 AND revoked = 0 AND ?2 IS NOT NULL
             RETURNING name",
            endpoint_id,
            actor,
            "pair_revoke",
            clock,
        )
    }

    /// Runs one pairing decision and its audit row as a single transaction. `sql` takes the
    /// endpoint and the time, and returns the peer's name when it changed something.
    fn decide_peer(
        &self,
        sql: &str,
        endpoint_id: &str,
        actor: &str,
        action: &str,
        clock: &dyn Clock,
    ) -> Result<bool, StoreError> {
        let now = to_i64(clock.now_unix_ms());
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        let name: Option<String> = tx
            .query_row(sql, params![endpoint_id, now], |r| r.get(0))
            .optional()?;
        if let Some(name) = &name {
            audit_peer(&tx, now, actor, action, endpoint_id, name)?;
        }
        tx.commit()?;
        Ok(name.is_some())
    }

    /// Fetches a single peer record by `endpoint_id`, whatever its state.
    pub fn get_sync_peer(&self, endpoint_id: &str) -> Result<Option<SyncPeerRecord>, StoreError> {
        Ok(self
            .peers_where("endpoint_id = ?1", params![endpoint_id])?
            .pop())
    }

    /// Lists approved peers, or every peer including waiting and revoked ones.
    pub fn list_sync_peers(&self, include_all: bool) -> Result<Vec<SyncPeerRecord>, StoreError> {
        self.peers_where(
            "?1 OR (approved_at_ms IS NOT NULL AND revoked = 0)",
            params![include_all],
        )
    }

    /// Lists pairing requests waiting for a person.
    pub fn list_pending_peers(&self) -> Result<Vec<SyncPeerRecord>, StoreError> {
        self.peers_where("approved_at_ms IS NULL AND revoked = 0", params![])
    }

    fn peers_where(
        &self,
        condition: &str,
        args: &[&dyn rusqlite::ToSql],
    ) -> Result<Vec<SyncPeerRecord>, StoreError> {
        let mut stmt = self.conn.prepare_cached(&format!(
            "SELECT endpoint_id, name, addrs_json, relay_url, last_pulled_seq, last_pushed_seq,
                    last_seen_ms, created_at_ms, revoked, approved_at_ms, last_error
             FROM sync_peers WHERE {condition} ORDER BY created_at_ms ASC"
        ))?;
        let rows = stmt.query_map(args, row_to_sync_peer)?;
        rows.collect::<Result<Vec<_>, _>>()
            .map_err(StoreError::from)
    }

    /// Records or clears [`SyncPeerRecord::last_error`], writing only when it changed.
    pub fn set_peer_error(&self, endpoint_id: &str, error: Option<&str>) -> Result<(), StoreError> {
        self.conn.execute(
            "UPDATE sync_peers SET last_error = ?2 WHERE endpoint_id = ?1 AND last_error IS NOT ?2",
            params![endpoint_id, error],
        )?;
        Ok(())
    }

    /// Advances stored pull/push cursors and updates `last_seen_ms` for `endpoint_id`.
    pub fn update_peer_cursors(
        &self,
        endpoint_id: &str,
        last_pulled_seq: Option<i64>,
        last_pushed_seq: Option<i64>,
        last_seen_ms: u64,
    ) -> Result<(), StoreError> {
        self.conn.execute(
            "UPDATE sync_peers SET
                 last_pulled_seq = max(last_pulled_seq, coalesce(?1, last_pulled_seq)),
                 last_pushed_seq = max(last_pushed_seq, coalesce(?2, last_pushed_seq)),
                 last_seen_ms = ?3
             WHERE endpoint_id = ?4",
            params![
                last_pulled_seq,
                last_pushed_seq,
                to_i64(last_seen_ms),
                endpoint_id,
            ],
        )?;
        Ok(())
    }

    /// Reads a JSON-encoded preference value from the `settings` table.
    pub fn get_setting<T: for<'de> Deserialize<'de>>(
        &self,
        key: &str,
    ) -> Result<Option<T>, StoreError> {
        let raw: Option<String> = self
            .conn
            .query_row(
                "SELECT value_json FROM settings WHERE key = ?1",
                params![key],
                |r| r.get(0),
            )
            .optional()?;
        raw.map(|s| serde_json::from_str(&s).map_err(StoreError::from))
            .transpose()
    }

    /// Writes a JSON-encoded preference value into the `settings` table.
    pub fn set_setting<T: Serialize>(&self, key: &str, value: &T) -> Result<(), StoreError> {
        let json = serde_json::to_string(value)?;
        self.conn.execute(
            "INSERT INTO settings (key, value_json) VALUES (?1, ?2)
             ON CONFLICT(key) DO UPDATE SET value_json = excluded.value_json",
            params![key, json],
        )?;
        if key == crate::mirror::SETTING_MIRROR_LATEST_DIR {
            self.mirror_data_version.store(-1, Ordering::Relaxed);
        }
        Ok(())
    }

    /// Updates an item's structured details, title, and preview text together with the thumbnail
    /// they name (used by the repair pass). Returns `false` when the item is gone.
    pub fn update_item_metadata(
        &mut self,
        id: ItemId,
        details: &ItemDetails,
        title: Option<&str>,
        preview_text: &str,
        thumb: &[StagedFile],
    ) -> Result<bool, StoreError> {
        let tx = self.conn.transaction()?;
        let mut landing = Landing::plan(&tx, thumb)?;
        let Some(seq) = item_seq(&tx, &id.to_string())? else {
            return Ok(false);
        };
        tx.execute(
            "UPDATE items SET details_json = ?1, title = ?2, preview_text = ?3, lang = ?4
             WHERE seq = ?5",
            params![
                serde_json::to_string(details)?,
                title,
                preview_text,
                lang_of(details),
                seq
            ],
        )?;
        add_refs(&tx, seq, &[], Some(details), |hash, role| {
            landing.brings(hash, role)
        })?;
        landing.write(&tx, &self.blobs)?;
        landing::commit(tx, landing)?;
        Ok(true)
    }

    /// Generates and attaches a WebP thumbnail to an existing image clip (two-stage deferred
    /// thumbnailing). Decodes the image outside SQLite's write lock, then updates `details_json`,
    /// dimensions/label, and `blob_refs` atomically. Returns `Ok(None)` when the item is missing
    /// or not an image.
    pub fn attach_thumbnail(
        &mut self,
        item_id: ItemId,
        raw_image: &[u8],
    ) -> Result<Option<ContentHash>, StoreError> {
        let (thumb, orig_w, orig_h) = self.blobs.stage_image_thumb(raw_image)?;
        let thumb_hash = thumb.hash;
        let tx = schema::begin_capture(&self.conn)?;
        let row: Option<(i64, String, Option<String>, String, bool, bool)> = tx
            .prepare_cached(
                "SELECT seq, details_json, title, preview_text, is_local_only, received
                 FROM items WHERE id = ?1",
            )?
            .query_row(params![item_id.to_string()], |r| {
                Ok((
                    r.get(0)?,
                    r.get(1)?,
                    r.get(2)?,
                    r.get(3)?,
                    r.get(4)?,
                    r.get(5)?,
                ))
            })
            .optional()?;
        let Some((seq, details_json, mut title, mut preview_text, is_local_only, received)) = row
        else {
            return Ok(None);
        };
        let Ok(mut details) = serde_json::from_str::<ItemDetails>(&details_json) else {
            return Ok(None);
        };
        let ItemDetails::Image(meta) = &mut details else {
            return Ok(None);
        };
        meta.thumb_hash = Some(thumb_hash);
        if meta.width == 0 {
            meta.width = orig_w;
        }
        if meta.height == 0 {
            meta.height = orig_h;
        }
        if meta.width > 0 && meta.height > 0 {
            let label = format!("{} · {}×{}", meta.format.label(), meta.width, meta.height);
            if title.is_none() || title.as_deref() == Some(preview_text.as_str()) {
                title = Some(label.clone());
            }
            preview_text = label;
        }
        let files = [thumb];
        let mut landing = Landing::plan(&tx, &files)?;
        tx.execute(
            "UPDATE items SET details_json = ?1, title = ?2, preview_text = ?3 WHERE seq = ?4",
            params![serde_json::to_string(&details)?, title, preview_text, seq],
        )?;
        add_refs(&tx, seq, &[], Some(&details), |hash, role| {
            landing.brings(hash, role)
        })?;
        if !is_local_only
            && !received
            && let Some(updated) = read_item(&tx, &item_id.to_string())?
        {
            append_sync_op(
                &tx,
                &self.device_id,
                updated.updated_at_ms,
                item_id,
                SyncOpKind::InsertItem {
                    item: Box::new(updated),
                },
            )?;
        }
        landing.write(&tx, &self.blobs)?;
        landing::commit(tx, landing)?;
        Ok(Some(thumb_hash))
    }

    /// Stores local-only window/document/git/page context for `id`. Never synced and never
    /// exposed to agents by default. Returns `false` if `id` does not exist.
    pub fn set_item_context(&self, id: ItemId, ctx: &SourceContext) -> Result<bool, StoreError> {
        let Some(seq) = item_seq(&self.conn, &id.to_string())? else {
            return Ok(false);
        };
        if ctx.is_empty() {
            self.conn
                .prepare_cached("DELETE FROM item_context WHERE item_seq = ?1")?
                .execute(params![seq])?;
        } else {
            self.conn
                .prepare_cached(
                    "INSERT OR REPLACE INTO item_context
                         (item_seq, window_title, document_path, git_repo, git_branch, page_title)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                )?
                .execute(params![
                    seq,
                    ctx.window_title,
                    ctx.document_path,
                    ctx.git_repo,
                    ctx.git_branch,
                    ctx.page_title
                ])?;
        }
        Ok(true)
    }

    /// Reads local-only [`SourceContext`] for `id`.
    pub fn get_item_context(&self, id: ItemId) -> Result<Option<SourceContext>, StoreError> {
        let ctx = self
            .conn
            .prepare_cached(
                "SELECT c.window_title, c.document_path, c.git_repo, c.git_branch, c.page_title
                 FROM item_context c
                 JOIN items i ON i.seq = c.item_seq
                 WHERE i.id = ?1",
            )?
            .query_row(params![id.to_string()], row_to_source_context)
            .optional()?;
        Ok(ctx)
    }

    /// Batch-loads local-only [`SourceContext`] rows for `ids`.
    pub fn get_item_contexts(
        &self,
        ids: &[ItemId],
    ) -> Result<HashMap<ItemId, SourceContext>, StoreError> {
        let mut out = HashMap::new();
        for chunk in ids.chunks(500) {
            let marks = vec!["?"; chunk.len()].join(", ");
            let sql = format!(
                "SELECT i.id, c.window_title, c.document_path, c.git_repo, c.git_branch, c.page_title
                 FROM item_context c
                 JOIN items i ON i.seq = c.item_seq
                 WHERE i.id IN ({marks})"
            );
            let mut stmt = self.conn.prepare(&sql)?;
            let params_vec: Vec<String> = chunk.iter().map(ToString::to_string).collect();
            let rows = stmt.query_map(rusqlite::params_from_iter(params_vec.iter()), |r| {
                let id_str = lossy_text(r, 0)?;
                let ctx = SourceContext {
                    window_title: r.get(1)?,
                    document_path: r.get(2)?,
                    git_repo: r.get(3)?,
                    git_branch: r.get(4)?,
                    page_title: r.get(5)?,
                };
                Ok((id_str, ctx))
            })?;
            for row in rows {
                let (id_str, ctx) = row?;
                if let Ok(id) = ItemId::from_str(&id_str) {
                    out.insert(id, ctx);
                }
            }
        }
        Ok(out)
    }

    /// Appends a local-only lifecycle event to `clip_events`.
    pub fn record_event(&self, event: &ClipEvent) -> Result<(), StoreError> {
        let id_str = event.item_id.map(|id| id.to_string());
        self.conn
            .prepare_cached(
                "INSERT INTO clip_events (at_ms, item_id, kind, app_bundle_id, app_name, detail)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            )?
            .execute(params![
                to_i64(event.at_ms),
                id_str,
                event.kind.as_str(),
                event.app_bundle_id,
                event.app_name,
                event.detail
            ])?;
        Ok(())
    }

    /// Summarises paste count, last paste time, and recent destination apps for `id`.
    pub fn item_trail(&self, id: ItemId) -> Result<ClipTrailSummary, StoreError> {
        let id_str = id.to_string();
        let (paste_count, last_pasted_ms): (i64, Option<i64>) = self
            .conn
            .prepare_cached(
                "SELECT count(*), max(at_ms) FROM clip_events
                 WHERE item_id = ?1 AND kind = 'pasted'",
            )?
            .query_row(params![id_str], |r| Ok((r.get(0)?, r.get(1)?)))?;
        let mut stmt = self.conn.prepare_cached(
            "SELECT coalesce(nullif(app_name, ''), nullif(app_bundle_id, ''))
             FROM clip_events
             WHERE item_id = ?1 AND kind IN ('pasted', 'copied_out')
               AND coalesce(nullif(app_name, ''), nullif(app_bundle_id, '')) IS NOT NULL
             ORDER BY at_ms DESC, seq DESC
             LIMIT 32",
        )?;
        let mut recent_targets: Vec<String> = Vec::new();
        let rows = stmt.query_map(params![id_str], |r| r.get::<_, String>(0))?;
        for row in rows {
            let target = row?;
            if !recent_targets.contains(&target) {
                recent_targets.push(target);
                if recent_targets.len() >= 5 {
                    break;
                }
            }
        }
        Ok(ClipTrailSummary {
            paste_count: u32::try_from(paste_count).unwrap_or(u32::MAX),
            last_pasted_ms: last_pasted_ms.and_then(|ms| u64::try_from(ms).ok()),
            recent_targets,
        })
    }

    /// Reads the newest `limit` lifecycle events from `clip_events`.
    pub fn recent_events(&self, limit: usize) -> Result<Vec<ClipEvent>, StoreError> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT at_ms, item_id, kind, app_bundle_id, app_name, detail
             FROM clip_events
             ORDER BY seq DESC
             LIMIT ?1",
        )?;
        let rows = stmt.query_map(params![i64::try_from(limit).unwrap_or(50)], |r| {
            let at_ms = u64::try_from(r.get::<_, i64>(0)?).unwrap_or(0);
            let item_str: Option<String> = r.get(1)?;
            let item_id = item_str
                .as_deref()
                .map(ItemId::from_str)
                .transpose()
                .map_err(sql_conv_err)?;
            let kind_str = lossy_text(r, 2)?;
            let kind = parse_event_kind(&kind_str);
            let app_bundle_id: Option<String> = r.get(3)?;
            let app_name: Option<String> = r.get(4)?;
            let detail: Option<String> = r.get(5)?;
            Ok(kind.map(|kind| ClipEvent {
                at_ms,
                item_id,
                kind,
                app_bundle_id,
                app_name,
                detail,
            }))
        })?;
        let mut out = Vec::new();
        for row in rows {
            if let Some(event) = row? {
                out.push(event);
            }
        }
        Ok(out)
    }

    /// Clears all rows from the local `clip_events` table, rotates the persisted `boot_epoch`,
    /// and advances the `purged_before_seq` watermark.
    pub fn clear_events(&self) -> Result<(), StoreError> {
        let purged_seq = self.latest_event_seq().unwrap_or(0);
        self.conn.execute("DELETE FROM clip_events", [])?;
        let prev = self.boot_epoch.load(Ordering::Relaxed);
        if let Ok(next) = events::persist_cleared_epoch(&self.conn, prev, purged_seq) {
            self.boot_epoch.store(next, Ordering::Relaxed);
        }
        Ok(())
    }

    /// Returns all active image items whose `thumb_hash` is currently unset.
    pub fn list_images_missing_thumbs(&self) -> Result<Vec<ClipItem>, StoreError> {
        let mut stmt = self.conn.prepare_cached(&format!(
            "{} WHERE i.deleted_at_ms IS NULL
               AND i.kind = 'image'
               AND i.details_json LIKE '%\"thumb_hash\":null%'",
            select_items()
        ))?;
        let rows = stmt.query_map([], row_to_clip_item)?;
        rows.collect::<Result<Vec<_>, _>>()
            .map_err(StoreError::from)
    }

    /// Releases SQLite scratch pages and checkpoints WAL passively (wired to Rune's `on_rest` /
    /// `on_active_trim` / `on_memory_warning` hooks).
    pub fn trim_memory(&self) -> Result<(), StoreError> {
        self.conn.execute_batch(
            "PRAGMA wal_checkpoint(PASSIVE);
             PRAGMA shrink_memory;",
        )?;
        Ok(())
    }

    /// Returns aggregate row counts and `history.sqlite` file size.
    pub fn stats(&self) -> Result<StoreStats, StoreError> {
        let active_items: i64 = self.conn.query_row(
            "SELECT count(*) FROM items WHERE deleted_at_ms IS NULL",
            [],
            |r| r.get(0),
        )?;
        let saved_items: i64 = self.conn.query_row(
            "SELECT count(*) FROM items WHERE deleted_at_ms IS NULL AND is_saved = 1",
            [],
            |r| r.get(0),
        )?;
        let tombstoned_items: i64 =
            self.conn
                .query_row("SELECT count(*) FROM tombstones", [], |r| r.get(0))?;
        let source_apps: i64 = self
            .conn
            .query_row("SELECT count(*) FROM apps", [], |r| r.get(0))?;
        let sync_ops: i64 = self
            .conn
            .query_row("SELECT count(*) FROM sync_ops", [], |r| r.get(0))?;
        let db_bytes = std::fs::metadata(&self.db_path).map_or(0, |m| m.len());

        Ok(StoreStats {
            active_items: u64::try_from(active_items).unwrap_or(0),
            saved_items: u64::try_from(saved_items).unwrap_or(0),
            tombstoned_items: u64::try_from(tombstoned_items).unwrap_or(0),
            source_apps: u64::try_from(source_apps).unwrap_or(0),
            sync_ops: u64::try_from(sync_ops).unwrap_or(0),
            db_bytes,
        })
    }
}

fn apply_pragmas(conn: &Connection, cache_kib: u32, mmap_bytes: u64) -> Result<(), StoreError> {
    conn.busy_timeout(schema::BUSY_WAIT)?;
    let cache_pragma = -i64::from(cache_kib);
    switch_to_wal(conn)?;
    conn.execute_batch(&format!(
        "PRAGMA secure_delete = ON;
         PRAGMA synchronous = NORMAL;
         PRAGMA foreign_keys = ON;
         PRAGMA temp_store = MEMORY;
         PRAGMA cache_size = {cache_pragma};
         PRAGMA mmap_size = {mmap_bytes};"
    ))?;
    Ok(())
}

/// Bounds for IDs that start with these lowercase hex digits (no hyphens).
fn id_range(digits: &str) -> (String, String) {
    let mut from = String::with_capacity(37);
    for (i, digit) in digits.chars().enumerate() {
        if matches!(i, 8 | 12 | 16 | 20) {
            from.push('-');
        }
        from.push(digit);
    }
    // `g` sorts after every hex digit and the hyphen.
    let to = format!("{from}g");
    (from, to)
}

/// Turns on write-ahead logging. SQLite ignores the busy timeout for this one step, so processes
/// creating a store at the same moment would fail with "database is locked" without the retries.
#[expect(
    clippy::disallowed_methods,
    reason = "home(sqlite): bounded wait for another process to finish creating the store"
)]
fn switch_to_wal(conn: &Connection) -> rusqlite::Result<()> {
    let mut tries_left = 500;
    loop {
        match conn.query_row("PRAGMA journal_mode = WAL", [], |_| Ok(())) {
            Err(e) if tries_left > 0 && e.sqlite_error_code() == Some(ErrorCode::DatabaseBusy) => {
                tries_left -= 1;
                std::thread::sleep(Duration::from_millis(10));
            }
            done => return done,
        }
    }
}

pub(crate) fn migrate_schema(conn: &Connection) -> Result<(), StoreError> {
    let current: i64 = conn.query_row("PRAGMA user_version", [], |r| r.get(0))?;
    if current < 1 {
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS apps (
                 bundle_id     TEXT PRIMARY KEY,
                 name          TEXT NOT NULL,
                 accent_argb   INTEGER,
                 icon_hash     TEXT,
                 updated_at_ms INTEGER NOT NULL
             );

             CREATE TABLE IF NOT EXISTS items (
                 seq                  INTEGER PRIMARY KEY AUTOINCREMENT,
                 id                   TEXT NOT NULL UNIQUE,
                 created_at_ms        INTEGER NOT NULL,
                 updated_at_ms        INTEGER NOT NULL,
                 origin_device        TEXT NOT NULL,
                 kind                 TEXT NOT NULL,
                 details_json         TEXT NOT NULL,
                 title                TEXT,
                 preview_text         TEXT NOT NULL,
                 search_text          TEXT NOT NULL,
                 content_hash         TEXT NOT NULL,
                 source_bundle_id     TEXT REFERENCES apps(bundle_id),
                 source_name          TEXT NOT NULL DEFAULT '',
                 representations_json TEXT NOT NULL,
                 is_saved             INTEGER NOT NULL DEFAULT 0,
                 is_local_only        INTEGER NOT NULL DEFAULT 0,
                 deleted_at_ms        INTEGER
             );

             CREATE INDEX IF NOT EXISTS idx_items_active_updated
                 ON items (deleted_at_ms, updated_at_ms DESC, seq DESC);
             CREATE INDEX IF NOT EXISTS idx_items_kind_updated
                 ON items (deleted_at_ms, kind, updated_at_ms DESC, seq DESC);
             CREATE INDEX IF NOT EXISTS idx_items_saved_updated
                 ON items (deleted_at_ms, is_saved, updated_at_ms DESC, seq DESC);
             CREATE INDEX IF NOT EXISTS idx_items_content_hash
                 ON items (content_hash, kind, deleted_at_ms);

             CREATE VIRTUAL TABLE IF NOT EXISTS items_fts USING fts5(
                 title,
                 preview_text,
                 search_text,
                 source_name,
                 content='items',
                 content_rowid='seq',
                 tokenize='unicode61 remove_diacritics 2'
             );

             CREATE TRIGGER IF NOT EXISTS items_ai AFTER INSERT ON items BEGIN
                 INSERT INTO items_fts(rowid, title, preview_text, search_text, source_name)
                 VALUES (new.seq, coalesce(new.title, ''), new.preview_text, new.search_text, new.source_name);
             END;

             CREATE TRIGGER IF NOT EXISTS items_ad AFTER DELETE ON items BEGIN
                 INSERT INTO items_fts(items_fts, rowid, title, preview_text, search_text, source_name)
                 VALUES ('delete', old.seq, coalesce(old.title, ''), old.preview_text, old.search_text, old.source_name);
             END;

             CREATE TRIGGER IF NOT EXISTS items_au AFTER UPDATE OF title, preview_text, search_text, source_name ON items BEGIN
                 INSERT INTO items_fts(items_fts, rowid, title, preview_text, search_text, source_name)
                 VALUES ('delete', old.seq, coalesce(old.title, ''), old.preview_text, old.search_text, old.source_name);
                 INSERT INTO items_fts(rowid, title, preview_text, search_text, source_name)
                 VALUES (new.seq, coalesce(new.title, ''), new.preview_text, new.search_text, new.source_name);
             END;

             CREATE TABLE IF NOT EXISTS sync_ops (
                 seq           INTEGER PRIMARY KEY AUTOINCREMENT,
                 op_id         TEXT NOT NULL UNIQUE,
                 hlc_wall_ms   INTEGER NOT NULL,
                 hlc_counter   INTEGER NOT NULL,
                 hlc_device    TEXT NOT NULL,
                 item_id       TEXT NOT NULL,
                 op_kind       TEXT NOT NULL,
                 payload_json  TEXT NOT NULL,
                 created_at_ms INTEGER NOT NULL
             );

             CREATE INDEX IF NOT EXISTS idx_sync_ops_item ON sync_ops (item_id);

             CREATE TABLE IF NOT EXISTS settings (
                 key        TEXT PRIMARY KEY,
                 value_json TEXT NOT NULL
             );

             PRAGMA user_version = 1;",
        )?;
    }

    if current < 2 {
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS agent_audit (
                 seq          INTEGER PRIMARY KEY AUTOINCREMENT,
                 timestamp_ms INTEGER NOT NULL,
                 agent_name   TEXT NOT NULL,
                 action       TEXT NOT NULL,
                 item_id      TEXT,
                 detail       TEXT
             );
             CREATE INDEX IF NOT EXISTS idx_agent_audit_ts ON agent_audit (timestamp_ms DESC);
             PRAGMA user_version = 2;",
        )?;
    }

    if current < 3 {
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS sync_peers (
                 endpoint_id     TEXT PRIMARY KEY,
                 name            TEXT NOT NULL,
                 addrs_json      TEXT NOT NULL,
                 relay_url       TEXT,
                 last_pulled_seq INTEGER NOT NULL DEFAULT 0,
                 last_pushed_seq INTEGER NOT NULL DEFAULT 0,
                 last_seen_ms    INTEGER,
                 created_at_ms   INTEGER NOT NULL,
                 revoked         INTEGER NOT NULL DEFAULT 0
             );

             CREATE TABLE IF NOT EXISTS item_sync_state (
                 item_id          TEXT PRIMARY KEY,
                 last_hlc_wall    INTEGER NOT NULL,
                 last_hlc_counter INTEGER NOT NULL,
                 last_hlc_device  TEXT NOT NULL
             );

             PRAGMA user_version = 3;",
        )?;
    }

    if current < 4 {
        conn.execute_batch(
            "CREATE INDEX IF NOT EXISTS idx_sync_ops_hlc
                 ON sync_ops (hlc_wall_ms DESC, hlc_counter DESC);
             CREATE INDEX IF NOT EXISTS idx_item_sync_state_hlc
                 ON item_sync_state (last_hlc_wall DESC, last_hlc_counter DESC);
             CREATE INDEX IF NOT EXISTS idx_items_content_hash
                 ON items (content_hash);
             PRAGMA user_version = 4;",
        )?;
    }

    if current < 5 {
        conn.execute_batch(
            "ALTER TABLE sync_peers ADD COLUMN approved_at_ms INTEGER;
             ALTER TABLE sync_peers ADD COLUMN last_error TEXT;
             UPDATE sync_peers SET approved_at_ms = created_at_ms;

             CREATE TABLE fetched_files (
                 item_id       TEXT NOT NULL REFERENCES items(id) ON DELETE CASCADE,
                 entry_index   INTEGER NOT NULL,
                 file_name     TEXT NOT NULL,
                 byte_size     INTEGER NOT NULL,
                 PRIMARY KEY (item_id, entry_index)
             ) WITHOUT ROWID;

             PRAGMA user_version = 5;",
        )?;
    }
    Ok(())
}

fn audit_peer(
    tx: &Transaction<'_>,
    now_ms: i64,
    actor: &str,
    action: &str,
    endpoint_id: &str,
    name: &str,
) -> Result<(), StoreError> {
    tx.execute(
        "INSERT INTO agent_audit (timestamp_ms, agent_name, action, detail)
         VALUES (?1, ?2, ?3, ?4)",
        params![now_ms, actor, action, format!("{name} {endpoint_id}")],
    )?;
    Ok(())
}

fn upsert_app_in_conn(
    conn: &Connection,
    app: &SourceAppMeta,
    updated_at_ms: u64,
) -> Result<(), StoreError> {
    let icon_hex = app.icon_hash.map(|h| h.to_hex());
    let accent = app.accent_argb.map(i64::from);
    conn.execute(
        "INSERT INTO apps (bundle_id, name, accent_argb, icon_hash, updated_at_ms)
         VALUES (?1, ?2, ?3, ?4, ?5)
         ON CONFLICT(bundle_id) DO UPDATE SET
             name = excluded.name,
             accent_argb = coalesce(excluded.accent_argb, apps.accent_argb),
             icon_hash = coalesce(excluded.icon_hash, apps.icon_hash),
             updated_at_ms = max(apps.updated_at_ms, excluded.updated_at_ms)",
        params![
            app.bundle_id,
            app.name,
            accent,
            icon_hex,
            to_i64(updated_at_ms)
        ],
    )?;
    Ok(())
}

/// Adds an app another device named, unless one is known here by that ID. What this device has seen
/// of an app always counts for more, whichever came first.
fn introduce_app(
    conn: &Connection,
    app: &SourceAppMeta,
    updated_at_ms: u64,
) -> Result<(), StoreError> {
    conn.execute(
        "INSERT OR IGNORE INTO apps (bundle_id, name, accent_argb, updated_at_ms)
         VALUES (?1, ?2, ?3, ?4)",
        params![
            app.bundle_id,
            app.name,
            app.accent_argb,
            to_i64(updated_at_ms)
        ],
    )?;
    Ok(())
}

pub(crate) fn item_representations_byte_size(item: &ClipItem) -> u64 {
    item.representations
        .iter()
        .map(|r| r.byte_size)
        .fold(0u64, u64::saturating_add)
}

/// Inserts one prepared capture inside an active `BEGIN IMMEDIATE` transaction without writing
/// blobs or committing. Shared by single-clip and atomic batch/Handful ingestion.
pub(crate) fn insert_prepared_capture_in_tx<T: StagedView>(
    tx: &Transaction<'_>,
    device_id: &DeviceId,
    item: &ClipItem,
    landing: &Landing<'_, T>,
    clock: &dyn Clock,
    meta: &CaptureMeta<'_>,
    emit_stored_events: bool,
) -> Result<(ItemId, bool, Option<i64>), StoreError> {
    let CaptureMeta {
        actor,
        provenance,
        primary_digest,
        rep_set_hash,
    } = *meta;
    let (id, deduplicated) = insert_item_in_tx(
        tx,
        device_id,
        item,
        landing,
        DedupeMode::BumpExisting,
        clock,
    )?;
    let seq_opt = item_seq(tx, &id.to_string())?;
    if deduplicated {
        // The clip may have come from another device without its content. Now that is here.
        if let Some(seq) = seq_opt {
            let details = Some(&item.details);
            add_refs(tx, seq, &item.representations, details, |hash, role| {
                landing.brings(hash, role)
            })?;
            // Backfill missing versioned digests without overwriting existing ones.
            if primary_digest.is_some() || rep_set_hash.is_some() {
                tx.prepare_cached(
                    "UPDATE items SET
                         primary_digest = coalesce(primary_digest, ?1),
                         rep_set_hash = coalesce(rep_set_hash, ?2)
                     WHERE seq = ?3 AND (primary_digest IS NULL OR rep_set_hash IS NULL)",
                )?
                .execute(params![primary_digest, rep_set_hash, seq])?;
            }
        }
        if item.is_saved {
            set_saved_in_tx(tx, device_id, id, true, clock)?;
        }
    } else if let Some(seq) = seq_opt {
        let prov_json = provenance
            .filter(|p| !p.is_empty())
            .map(serde_json::to_string)
            .transpose()?;
        if actor.is_some()
            || prov_json.is_some()
            || primary_digest.is_some()
            || rep_set_hash.is_some()
        {
            tx.prepare_cached(
                "UPDATE items SET
                     actor_kind = ?1,
                     actor_attestation = ?2,
                     actor_name = ?3,
                     provenance_json = ?4,
                     primary_digest = ?5,
                     rep_set_hash = ?6
                 WHERE seq = ?7",
            )?
            .execute(params![
                actor.map(|a| a.kind.as_str()),
                actor.map(|a| a.attestation.as_str()),
                actor.and_then(|a| a.name.as_deref()),
                prov_json,
                primary_digest,
                rep_set_hash,
                seq,
            ])?;
        }
    }
    if let (Some(seq), Some(actor)) = (seq_opt, actor) {
        record_occurrence_in_tx(
            tx,
            seq,
            id,
            item.updated_at_ms,
            &item.origin_device,
            actor,
            provenance,
        )?;
    }
    let event_seq = if emit_stored_events {
        let id_str = id.to_string();
        Some(events::record_event_in_tx(
            tx,
            item.updated_at_ms,
            Some(&id_str),
            events::EVENT_KIND_STORED,
            actor.and_then(|a| a.name.as_deref()),
            item.source_app.as_ref().map(|a| a.name.as_str()),
            None,
        )?)
    } else {
        None
    };
    Ok((id, deduplicated, event_seq))
}

fn insert_item_in_tx<T: StagedView>(
    tx: &Transaction<'_>,
    device: &DeviceId,
    item: &ClipItem,
    landing: &Landing<'_, T>,
    mode: DedupeMode,
    clock: &dyn Clock,
) -> Result<(ItemId, bool), StoreError> {
    let now_ms = clock.now_unix_ms();
    let (stored_id, placed) = insert_item_no_op_in_tx(tx, item, landing, mode, now_ms)?;
    let op = match placed {
        Placed::Known => None,
        _ if item.is_local_only => None,
        Placed::New => announcement(tx, device, stored_id, Some(item.kind == ContentKind::Image))?,
        Placed::Bumped { at_ms } => Some(news_of_use(
            tx,
            device,
            stored_id,
            at_ms,
            Some(item.kind == ContentKind::Image),
        )?),
    };
    if let Some(op) = op {
        append_sync_op(tx, device, now_ms, stored_id, op)?;
    }
    Ok((stored_id, placed != Placed::New))
}

/// What to tell other devices about a clip that was used here again.
fn news_of_use(
    tx: &Transaction<'_>,
    device: &DeviceId,
    id: ItemId,
    at_ms: u64,
    is_image: Option<bool>,
) -> Result<SyncOpKind, StoreError> {
    // Only the latest use counts, so the journal need not remember the others.
    tx.prepare_cached("DELETE FROM sync_ops WHERE item_id = ?1 AND op_kind = 'used'")?
        .execute(params![id.to_string()])?;
    Ok(announcement(tx, device, id, is_image)?.unwrap_or(SyncOpKind::Used { at_ms }))
}

/// The whole clip, for a clip of this device that others have not been told of: a new one, or an
/// imported one used or starred for the first time.
///
/// A clip from another device is never announced here. What is in the journal counts as captured on
/// this machine, and its files may be read. Neither is one this build can read only in part, because
/// the others would take what is left for all there is.
fn announcement(
    tx: &Transaction<'_>,
    device: &DeviceId,
    id: ItemId,
    is_image: Option<bool>,
) -> Result<Option<SyncOpKind>, StoreError> {
    let id = id.to_string();
    let untold: Option<bool> = tx
        .prepare_cached(
            "SELECT NOT received AND NOT EXISTS (
                 SELECT 1 FROM sync_ops o
                 WHERE o.item_id = ?1
                   AND o.op_kind IN ('insert_item', 'backfill_item')
                   AND o.hlc_device = ?2)
             FROM items WHERE id = ?1",
        )?
        .query_row(params![id, device.as_str()], |r| r.get(0))
        .optional()?;
    if untold != Some(true) {
        return Ok(None);
    }
    // Text/file/link clips never have `item_ocr` rows, so skip the `item_ocr` join on the hot
    // capture path when the caller already knows `item.kind != Image`.
    let sql = if is_image == Some(false) {
        format!("{} WHERE i.id = ?1", select_items())
    } else {
        format!("{} WHERE i.id = ?1", select_sync_items())
    };
    let read = tx.prepare_cached(&sql)?.query_row(params![id], read_row)?;
    Ok(match read {
        (item, true) => Some(SyncOpKind::InsertItem {
            item: Box::new(item),
        }),
        (_, false) => None,
    })
}

/// Where an inserted item ended up.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Placed {
    New,
    /// The same content was already here and moved to the top, as used at this time.
    Bumped {
        at_ms: u64,
    },
    /// Already here, or erased before. Nothing changed.
    Known,
}

fn insert_item_no_op_in_tx<T: StagedView>(
    tx: &Transaction<'_>,
    item: &ClipItem,
    landing: &Landing<'_, T>,
    mode: DedupeMode,
    now_ms: u64,
) -> Result<(ItemId, Placed), StoreError> {
    let mut item = Cow::Borrowed(item);
    if mode == DedupeMode::BumpExisting {
        let at_ms = next_use(tx, &item.origin_device, now_ms)?;
        item.to_mut().updated_at_ms = at_ms;
        let existing: Option<(i64, String, String)> = tx
            .prepare_cached(
                // The same path on another machine is another file.
                "SELECT seq, id, representations_json FROM items
                 WHERE content_hash = ?1 AND kind = ?2 AND is_local_only = ?3
                   AND deleted_at_ms IS NULL AND NOT (received AND kind = 'file')
                 ORDER BY updated_at_ms DESC LIMIT 1",
            )?
            .query_row(
                params![
                    item.content_hash.to_hex(),
                    item.kind.as_str(),
                    item.is_local_only
                ],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()?;
        // Another device can claim any digest for a clip, so look at what it is made of too.
        if let Some((seq, id, reps)) = existing
            && serde_json::from_str::<Vec<RepresentationMeta>>(&reps)
                .is_ok_and(|reps| address::is_same_content(&reps, &item.representations))
        {
            if let Some(app) = &item.source_app {
                upsert_app_in_conn(tx, app, now_ms)?;
            }
            address::follow(tx, seq, &item)?;
            set_used(tx, seq, to_i64(at_ms))?;
            return Ok((ItemId::from_str(&id)?, Placed::Bumped { at_ms }));
        }
    }

    let id = item.id.to_string();
    let known: bool = tx
        .prepare_cached("SELECT EXISTS(SELECT 1 FROM items WHERE id = ?1)")?
        .query_row(params![id], |r| r.get(0))?;
    if known || is_erased(tx, &id)? {
        return Ok((item.id, Placed::Known));
    }
    if let Some(heard) = heard_so_far(tx, &id)? {
        let item = item.to_mut();
        item.is_saved = heard.star_or(item.is_saved);
        item.title = heard.title_or(item.title.clone());
        item.updated_at_ms = item.updated_at_ms.max(heard.used_ms);
    }
    let seq = insert_item_row(tx, &item, false)?;
    let details = Some(&item.details);
    add_refs(tx, seq, &item.representations, details, |hash, role| {
        landing.brings(hash, role)
    })?;
    Ok((item.id, Placed::New))
}

/// The time to record for a clip used now: after every other use, whatever the clocks said, so that
/// what was just copied is on top here and on every device that hears of both. When that has to be
/// later than now, each device keeps to milliseconds of its own, so that two never pick the same.
///
/// A clock that was ahead and has been put right leaves a few clips with times to come. They are
/// given the present instead, here and in what other devices have yet to hear. When most of the
/// history is in the future it is this clock that is wrong now, and times that were right stay.
fn next_use(tx: &Transaction<'_>, device: &DeviceId, now_ms: u64) -> Result<u64, StoreError> {
    let latest = || -> Result<i64, StoreError> {
        Ok(tx
            .prepare_cached("SELECT coalesce(max(recency), 0) FROM items")?
            .query_row([], |r| r.get(0))?)
    };
    let limit = to_i64(now_ms.saturating_add(TIME_ALLOWANCE_MS));
    if latest()? > limit {
        let ahead: Vec<(i64, String)> = tx
            .prepare("SELECT seq, id FROM items WHERE recency > ?1 ORDER BY recency DESC")?
            .query_map(params![limit], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<Result<_, _>>()?;
        let all: usize = tx.query_row("SELECT count(*) FROM items", [], |r| r.get(0))?;
        if ahead.len() <= 10 || ahead.len() * 2 < all {
            for (back, (seq, id)) in (1..).zip(ahead) {
                let at_ms = to_i64(now_ms) - back;
                set_used(tx, seq, at_ms)?;
                tx.execute(
                    "UPDATE sync_ops SET payload_json = json_replace(payload_json,
                         '$.kind.at_ms', ?1, '$.kind.item.updated_at_ms', ?1)
                     WHERE item_id = ?2 AND op_kind IN ('insert_item', 'used')
                         AND json_valid(payload_json)",
                    params![at_ms, id],
                )?;
            }
        }
    }
    let latest = u64::try_from(latest()?).unwrap_or(0);
    if now_ms > latest {
        return Ok(now_ms);
    }
    let own = u64::from(hash_bytes(device.as_str().as_bytes()).0[0]);
    let next = latest.saturating_add(1);
    Ok(next.saturating_add((own + 256 - next % 256) % 256))
}

/// Adds a row with its place in the order of use and its index entry, and returns its `seq`. Which
/// files it needs is recorded separately, once they are known to be here. `received` says that the
/// clip came from another device, and is never taken from anything that device said.
pub(crate) fn insert_item_row(
    tx: &Transaction<'_>,
    item: &ClipItem,
    received: bool,
) -> Result<i64, StoreError> {
    if let Some(app) = &item.source_app {
        if received {
            introduce_app(tx, app, item.updated_at_ms)?;
        } else {
            upsert_app_in_conn(tx, app, item.updated_at_ms)?;
        }
    }
    let used = to_i64(item.updated_at_ms);
    tx.prepare_cached(
        "INSERT INTO items (
             id, created_at_ms, updated_at_ms, origin_device, kind, details_json, title,
             preview_text, search_text, content_hash, source_bundle_id, source_name,
             representations_json, is_saved, is_local_only, deleted_at_ms, source_url, recency,
             received, site, lang
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18,
             ?19, ?20, ?21)",
    )?
    .execute(params![
        item.id.to_string(),
        to_i64(item.created_at_ms),
        used,
        item.origin_device.as_str(),
        item.kind.as_str(),
        serde_json::to_string(&item.details)?,
        item.title,
        item.preview_text,
        item.search_text,
        item.content_hash.to_hex(),
        item.source_app.as_ref().map(|a| a.bundle_id.as_str()),
        item.source_app.as_ref().map_or("", |a| a.name.as_str()),
        serde_json::to_string(&item.representations)?,
        item.is_saved,
        item.is_local_only,
        item.deleted_at_ms.map(to_i64),
        item.source_url,
        free_recency(tx, used)?,
        received,
        item.source_url.as_deref().and_then(site_of),
        lang_of(&item.details),
    ])?;
    Ok(tx.last_insert_rowid())
}

/// Moves a clip to where a use at `used_ms` puts it. It cannot have been made after that.
pub(crate) fn set_used(tx: &Transaction<'_>, seq: i64, used_ms: i64) -> Result<(), StoreError> {
    tx.prepare_cached(
        "UPDATE items SET updated_at_ms = ?1, created_at_ms = min(created_at_ms, ?1), recency = ?2
         WHERE seq = ?3",
    )?
    .execute(params![used_ms, free_recency(tx, used_ms)?, seq])?;
    Ok(())
}

fn set_saved_in_tx(
    tx: &Transaction<'_>,
    device: &DeviceId,
    id: ItemId,
    is_saved: bool,
    clock: &dyn Clock,
) -> Result<bool, StoreError> {
    let is_local_only: Option<bool> = tx
        .query_row(
            "UPDATE items SET is_saved = ?1 WHERE id = ?2 AND deleted_at_ms IS NULL
             RETURNING is_local_only",
            params![is_saved, id.to_string()],
            |r| r.get(0),
        )
        .optional()?;
    if is_local_only == Some(false) {
        let op = announcement(tx, device, id, None)?.unwrap_or(SyncOpKind::SetSaved { is_saved });
        append_sync_op(tx, device, clock.now_unix_ms(), id, op)?;
    }
    Ok(is_local_only.is_some())
}

pub(crate) fn read_item(conn: &Connection, id: &str) -> Result<Option<ClipItem>, StoreError> {
    conn.prepare_cached(&format!("{} WHERE i.id = ?1", select_items()))?
        .query_row(params![id], row_to_clip_item)
        .optional()
        .map_err(StoreError::from)
}

pub(crate) fn item_seq(conn: &Connection, id: &str) -> Result<Option<i64>, StoreError> {
    Ok(conn
        .prepare_cached("SELECT seq FROM items WHERE id = ?1")?
        .query_row(params![id], |r| r.get(0))
        .optional()?)
}

fn os_random_10_bytes() -> [u8; 10] {
    use std::collections::hash_map::RandomState;
    use std::hash::{BuildHasher, Hasher};

    // Every `RandomState` has keys of its own, so hashing nothing gives a new number each time.
    let mut out = [0; 10];
    for part in out.chunks_mut(8) {
        let random = RandomState::new().build_hasher().finish().to_be_bytes();
        part.copy_from_slice(&random[..part.len()]);
    }
    out
}

/// Writes one operation to the journal.
///
/// The star and title each keep their own logical clock per clip: an edit counts for more than
/// every edit of that field known here, and otherwise carries this machine's time. A time that was
/// wrong once stays with the clips that were edited or captured then.
pub(crate) fn append_sync_op(
    tx: &Transaction<'_>,
    device: &DeviceId,
    now_ms: u64,
    item_id: ItemId,
    kind: SyncOpKind,
) -> Result<(), StoreError> {
    let id = item_id.to_string();
    let (op_kind, decides_star, decides_title) = match &kind {
        SyncOpKind::InsertItem { .. } => ("insert_item", true, true),
        SyncOpKind::TombstoneItem { .. } => ("tombstone_item", false, false),
        SyncOpKind::SetSaved { .. } => ("set_saved", true, false),
        SyncOpKind::SetTitle { .. } => ("set_title", false, true),
        SyncOpKind::Used { .. } => ("used", false, false),
    };
    let mut hlc = Hlc::new(now_ms, 0, device.clone());
    if decides_star || decides_title {
        let known: Option<(u64, u16, u64, u16)> = tx
            .prepare_cached(
                "SELECT last_hlc_wall, last_hlc_counter, title_hlc_wall, title_hlc_counter
                 FROM item_sync_state WHERE item_id = ?1",
            )?
            .query_row(params![id], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
            })
            .optional()?;
        if let Some((star_wall, star_counter, title_wall, title_counter)) = known {
            let base = match (decides_star, decides_title) {
                (true, true) => (star_wall, star_counter).max((title_wall, title_counter)),
                (true, false) => (star_wall, star_counter),
                (false, true) => (title_wall, title_counter),
                (false, false) => (0, 0),
            };
            if base.0 > 0 || base.1 > 0 {
                hlc = Hlc::new(base.0, base.1, device.clone()).tick(now_ms);
            }
        }
        let sql = match (known.is_some(), decides_star, decides_title) {
            (false, true, true) => {
                "INSERT INTO item_sync_state (
                     item_id, last_hlc_wall, last_hlc_counter, last_hlc_device,
                     title_hlc_wall, title_hlc_counter, title_hlc_device
                 ) VALUES (?1, ?2, ?3, ?4, ?2, ?3, ?4)"
            }
            (true, true, true) => {
                "UPDATE item_sync_state SET
                     last_hlc_wall = ?2,
                     last_hlc_counter = ?3,
                     last_hlc_device = ?4,
                     title_hlc_wall = ?2,
                     title_hlc_counter = ?3,
                     title_hlc_device = ?4,
                     early_title = NULL,
                     early_title_set = 0
                 WHERE item_id = ?1"
            }
            (false, true, false) => {
                "INSERT INTO item_sync_state (
                     item_id, last_hlc_wall, last_hlc_counter, last_hlc_device
                 ) VALUES (?1, ?2, ?3, ?4)"
            }
            (true, true, false) => {
                "UPDATE item_sync_state SET
                     last_hlc_wall = ?2,
                     last_hlc_counter = ?3,
                     last_hlc_device = ?4
                 WHERE item_id = ?1"
            }
            (false, false, true) => {
                "INSERT INTO item_sync_state (
                     item_id, last_hlc_wall, last_hlc_counter, last_hlc_device,
                     title_hlc_wall, title_hlc_counter, title_hlc_device
                 ) VALUES (?1, 0, 0, '', ?2, ?3, ?4)"
            }
            (true, false, true) => {
                "UPDATE item_sync_state SET
                     title_hlc_wall = ?2,
                     title_hlc_counter = ?3,
                     title_hlc_device = ?4,
                     early_title = NULL,
                     early_title_set = 0
                 WHERE item_id = ?1"
            }
            (_, false, false) => unreachable!("guarded by decides_star || decides_title"),
        };
        tx.prepare_cached(sql)?.execute(params![
            id,
            to_i64(hlc.wall_ms),
            hlc.counter,
            device.as_str()
        ])?;
    }

    let op = SyncOp {
        op_id: ItemId::from_unix_ms(now_ms, os_random_10_bytes()),
        hlc,
        item_id,
        kind,
    };
    tx.execute(
        "INSERT INTO sync_ops (
             op_id, hlc_wall_ms, hlc_counter, hlc_device,
             item_id, op_kind, payload_json, created_at_ms
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
        params![
            op.op_id.to_string(),
            to_i64(op.hlc.wall_ms),
            op.hlc.counter,
            device.as_str(),
            id,
            op_kind,
            serde_json::to_string(&op)?,
            to_i64(now_ms),
        ],
    )?;
    Ok(())
}

/// Columns [`row_to_clip_item`] reads, from `items i LEFT JOIN apps a`.
pub(crate) const ITEM_COLUMNS: &str = "i.id, i.created_at_ms, i.updated_at_ms, i.origin_device,
    i.kind, i.details_json, i.title, i.preview_text, i.search_text, i.content_hash,
    i.source_bundle_id, a.name, a.accent_argb, a.icon_hash, i.representations_json, i.is_saved,
    i.is_local_only, i.deleted_at_ms, i.source_url";

/// Columns [`row_to_clip_item`] reads for sync hydration, preserving `base_search_text` so local
/// OCR text cached in `item_ocr` never leaves the device over sync.
const SYNC_ITEM_COLUMNS: &str = "i.id, i.created_at_ms, i.updated_at_ms, i.origin_device,
    i.kind, i.details_json, i.title, i.preview_text, COALESCE(o.base_search_text, i.search_text),
    i.content_hash, i.source_bundle_id, a.name, a.accent_argb, a.icon_hash,
    i.representations_json, i.is_saved, i.is_local_only, i.deleted_at_ms, i.source_url";

/// The start of a statement that reads whole clips with [`row_to_clip_item`].
fn select_items() -> String {
    format!(
        "SELECT {ITEM_COLUMNS} FROM items i LEFT JOIN apps a ON a.bundle_id = i.source_bundle_id"
    )
}

/// The start of a statement that reads whole clips for peer sync, stripping local OCR text via
/// `COALESCE(o.base_search_text, i.search_text)`.
fn select_sync_items() -> String {
    format!(
        "SELECT {SYNC_ITEM_COLUMNS} FROM items i \
         LEFT JOIN apps a ON a.bundle_id = i.source_bundle_id \
         LEFT JOIN item_ocr o ON o.item_seq = i.seq"
    )
}

/// Reads a clip. A row that another version wrote, or that was damaged, is still a clip: whatever
/// cannot be read is left out, and what is left is shown as plain text.
pub(crate) fn row_to_clip_item(row: &rusqlite::Row<'_>) -> rusqlite::Result<ClipItem> {
    Ok(read_row(row)?.0)
}

/// Cursor over a canonical UTF-8 JSON slice for zero-`serde_json` hot-path row decoding.
/// Returns `None` on any whitespace, escape, reordered key, or unexpected token so callers
/// transparently fall back to full `serde_json`.
struct FastJson<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> FastJson<'a> {
    const fn new(s: &'a str) -> Self {
        Self {
            bytes: s.as_bytes(),
            pos: 0,
        }
    }

    fn eat(&mut self, prefix: &[u8]) -> bool {
        if self.bytes[self.pos..].starts_with(prefix) {
            self.pos += prefix.len();
            true
        } else {
            false
        }
    }

    const fn is_eof(&self) -> bool {
        self.pos == self.bytes.len()
    }

    fn parse_u64(&mut self) -> Option<u64> {
        let start = self.pos;
        let mut val = 0u64;
        while let Some(&b) = self.bytes.get(self.pos) {
            if !b.is_ascii_digit() {
                break;
            }
            if self.pos == start
                && b == b'0'
                && self.bytes.get(self.pos + 1).is_some_and(u8::is_ascii_digit)
            {
                return None;
            }
            val = val.checked_mul(10)?.checked_add(u64::from(b - b'0'))?;
            self.pos += 1;
        }
        (self.pos > start).then_some(val)
    }

    fn parse_u32(&mut self) -> Option<u32> {
        u32::try_from(self.parse_u64()?).ok()
    }

    /// Parses a JSON string without escapes (returns `None` on `\` or control bytes so
    /// `serde_json` handles escapes).
    fn parse_plain_str(&mut self) -> Option<&'a str> {
        if !self.eat(b"\"") {
            return None;
        }
        let start = self.pos;
        while let Some(&b) = self.bytes.get(self.pos) {
            if b == b'"' {
                let s = std::str::from_utf8(&self.bytes[start..self.pos]).ok()?;
                self.pos += 1;
                return Some(s);
            }
            if b == b'\\' || b < 0x20 {
                return None;
            }
            self.pos += 1;
        }
        None
    }

    fn parse_hash32(&mut self) -> Option<ContentHash> {
        if !self.eat(b"[") {
            return None;
        }
        let mut out = [0u8; 32];
        for (idx, slot) in out.iter_mut().enumerate() {
            if idx > 0 && !self.eat(b",") {
                return None;
            }
            let n = self.parse_u64()?;
            *slot = u8::try_from(n).ok()?;
        }
        self.eat(b"]").then_some(ContentHash(out))
    }
}

fn parse_text_meta_fast(json: &str) -> Option<TextMeta> {
    let mut j = FastJson::new(json);
    if !j.eat(b"{\"kind\":\"text\",\"char_count\":") {
        return None;
    }
    let char_count = j.parse_u32()?;
    if !j.eat(b",\"word_count\":") {
        return None;
    }
    let word_count = j.parse_u32()?;
    if !j.eat(b",\"line_count\":") {
        return None;
    }
    let line_count = j.parse_u32()?;
    if !j.eat(b",\"token_hint\":") {
        return None;
    }
    let token_hint = if j.eat(b"null") {
        None
    } else {
        Some(match j.parse_plain_str()? {
            "uuid" => TokenHint::Uuid,
            "jwt" => TokenHint::Jwt,
            "email" => TokenHint::Email,
            "ip_address" => TokenHint::IpAddress,
            "unix_timestamp" => TokenHint::UnixTimestamp,
            "git_sha" => TokenHint::GitSha,
            "file_path" => TokenHint::FilePath,
            _ => return None,
        })
    };
    (j.eat(b"}") && j.is_eof()).then_some(TextMeta {
        char_count,
        word_count,
        line_count,
        token_hint,
    })
}

fn parse_code_meta_fast(json: &str) -> Option<CodeMeta> {
    let mut j = FastJson::new(json);
    if !j.eat(b"{\"kind\":\"code\",\"language\":") {
        return None;
    }
    let language = match j.parse_plain_str()? {
        "rust" => CodeLanguage::Rust,
        "type_script" => CodeLanguage::TypeScript,
        "java_script" => CodeLanguage::JavaScript,
        "python" => CodeLanguage::Python,
        "swift" => CodeLanguage::Swift,
        "go" => CodeLanguage::Go,
        "sql" => CodeLanguage::Sql,
        "json" => CodeLanguage::Json,
        "yaml" => CodeLanguage::Yaml,
        "toml" => CodeLanguage::Toml,
        "shell" => CodeLanguage::Shell,
        "diff" => CodeLanguage::Diff,
        "html" => CodeLanguage::Html,
        "css" => CodeLanguage::Css,
        "markdown" => CodeLanguage::Markdown,
        "stack_trace" => CodeLanguage::StackTrace,
        "generic" => CodeLanguage::Generic,
        _ => return None,
    };
    if !j.eat(b",\"line_count\":") {
        return None;
    }
    let line_count = j.parse_u32()?;
    if !j.eat(b",\"char_count\":") {
        return None;
    }
    let char_count = j.parse_u32()?;
    (j.eat(b"}") && j.is_eof()).then_some(CodeMeta {
        language,
        line_count,
        char_count,
    })
}

fn parse_image_meta_fast(json: &str) -> Option<ImageMeta> {
    let mut j = FastJson::new(json);
    if !j.eat(b"{\"kind\":\"image\",\"width\":") {
        return None;
    }
    let width = j.parse_u32()?;
    if !j.eat(b",\"height\":") {
        return None;
    }
    let height = j.parse_u32()?;
    if !j.eat(b",\"format\":") {
        return None;
    }
    let format = match j.parse_plain_str()? {
        "png" => ImageFormat::Png,
        "jpeg" => ImageFormat::Jpeg,
        "webp" => ImageFormat::Webp,
        "tiff" => ImageFormat::Tiff,
        "heic" => ImageFormat::Heic,
        "gif" => ImageFormat::Gif,
        "bmp" => ImageFormat::Bmp,
        "svg" => ImageFormat::Svg,
        "unknown" => ImageFormat::Unknown,
        _ => return None,
    };
    if !j.eat(b",\"byte_size\":") {
        return None;
    }
    let byte_size = j.parse_u64()?;
    if !j.eat(b",\"thumb_hash\":") {
        return None;
    }
    let thumb_hash = if j.eat(b"null") {
        None
    } else {
        Some(j.parse_hash32()?)
    };
    (j.eat(b"}") && j.is_eof()).then_some(ImageMeta {
        width,
        height,
        format,
        byte_size,
        thumb_hash,
    })
}

fn parse_link_meta_fast(json: &str) -> Option<LinkMeta> {
    let mut j = FastJson::new(json);
    if !j.eat(b"{\"kind\":\"link\",\"url\":") {
        return None;
    }
    let url = j.parse_plain_str()?;
    if !j.eat(b",\"scheme\":") {
        return None;
    }
    let scheme = j.parse_plain_str()?;
    if !j.eat(b",\"host\":") {
        return None;
    }
    let host = j.parse_plain_str()?;
    if !j.eat(b",\"path_preview\":") {
        return None;
    }
    let path_preview = j.parse_plain_str()?;
    if !j.eat(b",\"title\":") {
        return None;
    }
    let title = if j.eat(b"null") {
        None
    } else {
        Some(j.parse_plain_str()?.to_owned())
    };
    (j.eat(b"}") && j.is_eof()).then(|| LinkMeta {
        url: url.to_owned(),
        scheme: scheme.to_owned(),
        host: host.to_owned(),
        path_preview: path_preview.to_owned(),
        title,
    })
}

fn parse_colour_meta_fast(json: &str) -> Option<ColourMeta> {
    let mut j = FastJson::new(json);
    if !j.eat(b"{\"kind\":\"colour\",\"r\":") {
        return None;
    }
    let r = u8::try_from(j.parse_u64()?).ok()?;
    if !j.eat(b",\"g\":") {
        return None;
    }
    let g = u8::try_from(j.parse_u64()?).ok()?;
    if !j.eat(b",\"b\":") {
        return None;
    }
    let b = u8::try_from(j.parse_u64()?).ok()?;
    if !j.eat(b",\"a\":") {
        return None;
    }
    let a = u8::try_from(j.parse_u64()?).ok()?;
    if !j.eat(b",\"original\":") {
        return None;
    }
    let original = j.parse_plain_str()?;
    (j.eat(b"}") && j.is_eof()).then(|| ColourMeta {
        r,
        g,
        b,
        a,
        original: original.to_owned(),
    })
}

/// Deserialises [`ItemDetails`] via fast zero-`serde_json` parsers for canonical variants,
/// falling back directly to full [`serde_json::from_str::<ItemDetails>`] whenever keys are
/// reordered, escaped, duplicated, or non-canonical so tagged-enum validation is never bypassed.
fn parse_item_details(json: &str) -> Option<ItemDetails> {
    if let Some(rest) = json.strip_prefix("{\"kind\":\"") {
        if rest.starts_with("text\",")
            && let Some(meta) = parse_text_meta_fast(json)
        {
            return Some(ItemDetails::Text(meta));
        }
        if rest.starts_with("code\",")
            && let Some(meta) = parse_code_meta_fast(json)
        {
            return Some(ItemDetails::Code(meta));
        }
        if rest.starts_with("link\",")
            && let Some(meta) = parse_link_meta_fast(json)
        {
            return Some(ItemDetails::Link(meta));
        }
        if rest.starts_with("image\",")
            && let Some(meta) = parse_image_meta_fast(json)
        {
            return Some(ItemDetails::Image(meta));
        }
        if rest.starts_with("colour\",")
            && let Some(meta) = parse_colour_meta_fast(json)
        {
            return Some(ItemDetails::Colour(meta));
        }
    }
    serde_json::from_str::<ItemDetails>(json).ok()
}

fn parse_representations_fast(json: &str, estimated: usize) -> Option<Vec<RepresentationMeta>> {
    let mut j = FastJson::new(json);
    if !j.eat(b"[") {
        return None;
    }
    if j.eat(b"]") {
        return j.is_eof().then(Vec::new);
    }
    let mut out = Vec::with_capacity(estimated);
    loop {
        if !j.eat(b"{\"uti\":") {
            return None;
        }
        let uti = j.parse_plain_str()?;
        if !j.eat(b",\"mime\":") {
            return None;
        }
        let mime = j.parse_plain_str()?;
        if !j.eat(b",\"blob_hash\":") {
            return None;
        }
        let blob_hash = j.parse_hash32()?;
        if !j.eat(b",\"byte_size\":") {
            return None;
        }
        let byte_size = j.parse_u64()?;
        let item_index = if j.eat(b",\"item_index\":") {
            j.parse_u32()?
        } else {
            0
        };
        if !j.eat(b"}") {
            return None;
        }
        out.push(RepresentationMeta {
            uti: uti.to_owned(),
            mime: mime.to_owned(),
            blob_hash,
            byte_size,
            item_index,
        });
        if j.eat(b",") {
            continue;
        }
        if j.eat(b"]") {
            return j.is_eof().then_some(out);
        }
        return None;
    }
}

/// Deserialises `representations_json` via a fast zero-`serde_json` byte scanner with exact
/// `Vec` capacity, falling back to an exact-capacity `serde_json` visitor for escapes/whitespace.
fn parse_representations(json: &str) -> Option<Vec<RepresentationMeta>> {
    if json == "[]" {
        return Some(Vec::new());
    }
    let estimated = json
        .as_bytes()
        .iter()
        .filter(|&&b| b == b'{')
        .count()
        .min(32);
    if let Some(reps) = parse_representations_fast(json, estimated) {
        return Some(reps);
    }
    struct RepVecSeed(usize);
    impl<'de> DeserializeSeed<'de> for RepVecSeed {
        type Value = Vec<RepresentationMeta>;

        fn deserialize<D>(self, deserializer: D) -> Result<Self::Value, D::Error>
        where
            D: serde::Deserializer<'de>,
        {
            struct RepVecVisitor(usize);
            impl<'de> Visitor<'de> for RepVecVisitor {
                type Value = Vec<RepresentationMeta>;

                fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                    f.write_str("a sequence of RepresentationMeta")
                }

                fn visit_seq<A>(self, mut seq: A) -> Result<Self::Value, A::Error>
                where
                    A: SeqAccess<'de>,
                {
                    let mut out = Vec::with_capacity(self.0);
                    while let Some(item) = seq.next_element()? {
                        out.push(item);
                    }
                    Ok(out)
                }
            }
            deserializer.deserialize_seq(RepVecVisitor(self.0))
        }
    }
    let mut de = serde_json::Deserializer::from_str(json);
    let reps = RepVecSeed(estimated).deserialize(&mut de).ok()?;
    de.end().ok()?;
    Some(reps)
}

/// [`row_to_clip_item`], and whether all of the clip could be read.
fn read_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<(ClipItem, bool)> {
    let time = |i| -> rusqlite::Result<u64> {
        Ok(u64::try_from(row.get_ref(i)?.as_i64().unwrap_or(0)).unwrap_or(0))
    };
    let optional = |i| -> rusqlite::Result<Option<String>> {
        Ok(match row.get_ref(i)? {
            ValueRef::Null => None,
            _ => Some(lossy_text(row, i)?),
        })
    };
    let id = borrowed_text(row, 0)?;
    let content_hash = borrowed_text(row, 9)?;
    let search_text = lossy_text(row, 8)?;
    let details_json = borrowed_text(row, 5)?;
    let details: Option<ItemDetails> = parse_item_details(&details_json);
    let kind_str = borrowed_text(row, 4)?;
    let kind = ContentKind::from_str(&kind_str).ok();
    let hash = ContentHash::from_str(&content_hash).ok();
    let representations_json = borrowed_text(row, 14)?;
    let representations: Option<Vec<RepresentationMeta>> =
        parse_representations(&representations_json);
    let whole = kind.is_some() && details.is_some() && hash.is_some() && representations.is_some();
    let (kind, details) = match (kind, details) {
        (Some(kind), Some(details)) => (kind, details),
        (None, Some(details)) => (details.kind(), details),
        (_, None) => (
            ContentKind::Text,
            ItemDetails::Text(plain_meta(&search_text)),
        ),
    };
    let representations = representations.unwrap_or_else(|| {
        let each: Vec<serde_json::Value> =
            serde_json::from_str(&representations_json).unwrap_or_default();
        each.into_iter()
            .filter_map(|rep| serde_json::from_value(rep).ok())
            .collect()
    });
    let app_name = optional(11)?;

    let item = ClipItem {
        // Digests stand in for an ID or hash that cannot be read, so that two such clips differ.
        id: item_id_or_digest(&id),
        created_at_ms: time(1)?,
        updated_at_ms: time(2)?,
        origin_device: DeviceId::new(lossy_text(row, 3)?),
        kind,
        details,
        title: optional(6)?,
        preview_text: lossy_text(row, 7)?,
        search_text,
        content_hash: hash.unwrap_or_else(|| hash_bytes(content_hash.as_bytes())),
        source_app: optional(10)?.map(|bundle_id| SourceAppMeta {
            name: app_name.unwrap_or_else(|| bundle_id.clone()),
            bundle_id,
            accent_argb: row
                .get_ref(12)
                .ok()
                .and_then(|v| u32::try_from(v.as_i64().ok()?).ok()),
            icon_hash: match row.get_ref(13) {
                Ok(ValueRef::Null) | Err(_) => None,
                Ok(_) => borrowed_text(row, 13)
                    .ok()
                    .and_then(|hash| ContentHash::from_str(&hash).ok()),
            },
        }),
        source_url: optional(18)?,
        representations,
        is_saved: time(15)? != 0,
        is_local_only: time(16)? != 0,
        deleted_at_ms: match row.get_ref(17)? {
            ValueRef::Null => None,
            _ => Some(time(17)?),
        },
    };
    Ok((item, whole))
}

fn borrowed_text<'a>(row: &'a rusqlite::Row<'_>, column: usize) -> rusqlite::Result<Cow<'a, str>> {
    Ok(match row.get_ref(column)? {
        ValueRef::Text(bytes) | ValueRef::Blob(bytes) => String::from_utf8_lossy(bytes),
        ValueRef::Integer(number) => Cow::Owned(number.to_string()),
        ValueRef::Real(number) => Cow::Owned(number.to_string()),
        ValueRef::Null => Cow::Borrowed(""),
    })
}

/// The ID in `text`, or one made from it when it is not an ID.
pub(crate) fn item_id_or_digest(text: &str) -> ItemId {
    text.parse().unwrap_or_else(|_| {
        let mut bytes = [0; 16];
        bytes.copy_from_slice(&hash_bytes(text.as_bytes()).0[..16]);
        ItemId(bytes)
    })
}

/// Reads any column as text, whatever is in it.
pub(crate) fn lossy_text(row: &rusqlite::Row<'_>, column: usize) -> rusqlite::Result<String> {
    Ok(match row.get_ref(column)? {
        ValueRef::Text(bytes) | ValueRef::Blob(bytes) => {
            String::from_utf8_lossy(bytes).into_owned()
        }
        ValueRef::Integer(number) => number.to_string(),
        ValueRef::Real(number) => number.to_string(),
        ValueRef::Null => String::new(),
    })
}

fn plain_meta(text: &str) -> TextMeta {
    let count = |n: usize| u32::try_from(n).unwrap_or(u32::MAX);
    TextMeta {
        char_count: count(text.chars().count()),
        word_count: count(text.split_whitespace().count()),
        line_count: count(text.lines().count()),
        token_hint: None,
    }
}

fn row_to_sync_peer(row: &rusqlite::Row<'_>) -> rusqlite::Result<SyncPeerRecord> {
    let endpoint_id: String = row.get(0)?;
    let name: String = row.get(1)?;
    let addrs_json: String = row.get(2)?;
    let relay_url: Option<String> = row.get(3)?;
    let last_pulled_seq: i64 = row.get(4)?;
    let last_pushed_seq: i64 = row.get(5)?;
    let last_seen_ms: Option<i64> = row.get(6)?;
    let created_at_ms: i64 = row.get(7)?;
    let revoked: i64 = row.get(8)?;
    let approved_at_ms: Option<i64> = row.get(9)?;
    let last_error: Option<String> = row.get(10)?;
    let addrs: Vec<String> = serde_json::from_str(&addrs_json).map_err(sql_conv_err)?;

    Ok(SyncPeerRecord {
        endpoint_id,
        name,
        addrs,
        relay_url,
        last_pulled_seq,
        last_pushed_seq,
        last_seen_ms: last_seen_ms.and_then(|v| u64::try_from(v).ok()),
        created_at_ms: u64::try_from(created_at_ms).unwrap_or(0),
        revoked: revoked != 0,
        approved_at_ms: approved_at_ms.and_then(|v| u64::try_from(v).ok()),
        last_error,
    })
}

fn sql_conv_err<E: std::error::Error + Send + Sync + 'static>(err: E) -> rusqlite::Error {
    rusqlite::Error::FromSqlConversionFailure(0, rusqlite::types::Type::Text, Box::new(err))
}

pub(crate) const fn lang_of(details: &ItemDetails) -> Option<&'static str> {
    match details {
        ItemDetails::Code(meta) => Some(meta.language.as_str()),
        _ => None,
    }
}

fn row_to_source_context(row: &rusqlite::Row<'_>) -> rusqlite::Result<SourceContext> {
    Ok(SourceContext {
        window_title: row.get(0)?,
        document_path: row.get(1)?,
        git_repo: row.get(2)?,
        git_branch: row.get(3)?,
        page_title: row.get(4)?,
    })
}

fn parse_event_kind(raw: &str) -> Option<ClipEventKind> {
    match raw {
        "copied" => Some(ClipEventKind::Copied),
        "copied_again" => Some(ClipEventKind::CopiedAgain),
        "pasted" => Some(ClipEventKind::Pasted),
        "copied_out" => Some(ClipEventKind::CopiedOut),
        "agent_read" => Some(ClipEventKind::AgentRead),
        "search_miss" => Some(ClipEventKind::SearchMiss),
        _ => None,
    }
}

pub(crate) fn record_occurrence_in_tx(
    conn: &Connection,
    item_seq: i64,
    item_id: ItemId,
    at_ms: u64,
    origin_device: &DeviceId,
    actor: &ActorMeta,
    provenance: Option<&ClipProvenance>,
) -> Result<(), StoreError> {
    let prov_json = provenance
        .filter(|p| !p.is_empty())
        .map(serde_json::to_string)
        .transpose()?;
    conn.prepare_cached(
        "INSERT INTO item_occurrences (
             item_seq, item_id, at_ms, origin_device, actor_kind, actor_attestation,
             actor_name, actor_bundle_id, provenance_json
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
    )?
    .execute(params![
        item_seq,
        item_id.to_string(),
        to_i64(at_ms),
        origin_device.as_str(),
        actor.kind.as_str(),
        actor.attestation.as_str(),
        actor.name.as_deref(),
        actor.bundle_id.as_deref(),
        prov_json,
    ])?;
    Ok(())
}

pub(crate) fn to_i64(v: u64) -> i64 {
    i64::try_from(v).unwrap_or(i64::MAX)
}

#[cfg(test)]
mod tests {
    use super::*;
    use shelf_core::{ClassificationInput, FakeClock, ParsedQuery, classify};

    fn make_text_item(
        seq: u64,
        ts: u64,
        text: &str,
        app: Option<(&str, &str)>,
        is_local_only: bool,
    ) -> ClipItem {
        let cls = classify(&ClassificationInput {
            plain_text: Some(text),
            ..Default::default()
        });
        let mut rand = [0u8; 10];
        rand[..8].copy_from_slice(&seq.to_be_bytes());
        ClipItem {
            id: ItemId::from_unix_ms(ts, rand),
            created_at_ms: ts,
            updated_at_ms: ts,
            origin_device: DeviceId::new("mac-test"),
            kind: cls.kind,
            details: cls.details,
            title: cls.title,
            preview_text: cls.preview_text,
            search_text: cls.search_text,
            content_hash: hash_bytes(text.as_bytes()),
            source_app: app.map(|(bundle, name)| SourceAppMeta {
                bundle_id: bundle.to_owned(),
                name: name.to_owned(),
                accent_argb: Some(0xFF33_6699),
                icon_hash: None,
            }),
            source_url: None,
            representations: Vec::new(),
            is_saved: false,
            is_local_only,
            deleted_at_ms: None,
        }
    }

    #[test]
    fn crud_dedup_search_saved_tombstone_and_sync_ops_work() {
        let dir = tempfile::tempdir().unwrap();
        let clock = FakeClock::new(1_766_586_000_000);
        let mut store = ShelfStore::open(
            &StoreConfig::new(dir.path().to_path_buf()),
            DeviceId::new("mac-1"),
        )
        .unwrap();

        let item1 = make_text_item(
            1,
            clock.now_unix_ms(),
            "https://fairlycertain.dev/shelf",
            Some(("company.thebrowser.Browser", "Arc")),
            false,
        );
        let (id1, dedup1) = store
            .insert_item(&item1, DedupeMode::BumpExisting, &clock)
            .unwrap();
        assert!(!dedup1);

        // Copying the same link later bumps its timestamp rather than duplicating.
        let t2 = clock.advance(5_000);
        let item1_again = make_text_item(
            2,
            t2,
            "https://fairlycertain.dev/shelf",
            Some(("company.thebrowser.Browser", "Arc")),
            false,
        );
        let (id1_bumped, dedup2) = store
            .insert_item(&item1_again, DedupeMode::BumpExisting, &clock)
            .unwrap();
        assert!(dedup2);
        assert_eq!(id1_bumped, id1);
        assert_eq!(store.get_item(id1).unwrap().unwrap().updated_at_ms, t2);

        // Local-only item is persisted locally but never enters sync_ops.
        let t3 = clock.advance(1_000);
        let secret = make_text_item(3, t3, "super-local-token", None, true);
        store
            .insert_item(&secret, DedupeMode::BumpExisting, &clock)
            .unwrap();
        assert_eq!(store.sync_ops_since(0, 50).unwrap().len(), 2);

        // Toggle Saved and search with inline filters.
        clock.advance(1_000);
        assert!(store.set_saved(id1, true, &clock).unwrap());
        let page = store
            .search(
                &ParsedQuery::parse("type:link app:arc is:saved fairly"),
                20,
                0,
            )
            .unwrap();
        assert_eq!(page.items.len(), 1);
        assert_eq!(page.items[0].id, id1);
        assert!(page.items[0].is_saved);

        let ops = store.sync_ops_since(0, 50).unwrap();
        assert!(matches!(ops[0].1.kind, SyncOpKind::InsertItem { .. }));
        assert_eq!(ops[1].1.kind, SyncOpKind::Used { at_ms: t2 });
        assert_eq!(ops[2].1.kind, SyncOpKind::SetSaved { is_saved: true });

        // Erasing takes the item's own ops out of the journal and leaves only the deletion.
        clock.advance(1_000);
        assert_eq!(store.erase_item(id1, &clock).unwrap().erased, 1);
        let after_delete = store.search(&ParsedQuery::parse("fairly"), 20, 0).unwrap();
        assert!(after_delete.items.is_empty());
        let ops = store.sync_ops_since(0, 50).unwrap();
        assert_eq!(ops.len(), 1);
        assert!(matches!(ops[0].1.kind, SyncOpKind::TombstoneItem { .. }));

        store.trim_memory().unwrap();
    }

    #[test]
    fn sync_peers_and_remote_merge_work_without_echo_loops() {
        let dir_a = tempfile::tempdir().unwrap();
        let dir_b = tempfile::tempdir().unwrap();
        let clock = FakeClock::new(1_766_586_000_000);

        let mut store_a = ShelfStore::open(
            &StoreConfig::new(dir_a.path().to_path_buf()),
            DeviceId::new("mac-a"),
        )
        .unwrap();
        let mut store_b = ShelfStore::open(
            &StoreConfig::new(dir_b.path().to_path_buf()),
            DeviceId::new("linux-b"),
        )
        .unwrap();

        let peer = SyncPeerRecord {
            endpoint_id: "peer-linux-b".into(),
            name: "maybe".into(),
            addrs: vec!["192.168.0.50:47831".into()],
            relay_url: None,
            last_pulled_seq: 0,
            last_pushed_seq: 0,
            last_seen_ms: None,
            created_at_ms: clock.now_unix_ms(),
            revoked: false,
            approved_at_ms: None,
            last_error: None,
        };
        store_a.request_peer(&peer, "cli", &clock).unwrap();
        assert!(store_a.list_sync_peers(false).unwrap().is_empty());
        assert_eq!(store_a.list_pending_peers().unwrap().len(), 1);
        assert!(
            store_a
                .approve_peer("peer-linux-b", "person", &clock)
                .unwrap()
        );
        assert_eq!(store_a.list_sync_peers(false).unwrap().len(), 1);

        // Insert normal item and local-only item on A.
        let normal = make_text_item(
            1,
            clock.now_unix_ms(),
            "hello cross-device sync",
            Some(("dev.zed.Zed", "Zed")),
            false,
        );
        let (id, _) = store_a
            .insert_item(&normal, DedupeMode::BumpExisting, &clock)
            .unwrap();
        let secret = make_text_item(2, clock.advance(1_000), "secret-local-only", None, true);
        store_a
            .insert_item(&secret, DedupeMode::BumpExisting, &clock)
            .unwrap();

        let ops_from_a = store_a.sync_ops_for_peer_since(0, None, 100).unwrap();
        assert_eq!(ops_from_a.len(), 1);

        // Apply on B: item appears in FTS5 search, op is relayed for C, and never echoed to A.
        let outcome = store_b
            .apply_remote_sync_op(&ops_from_a[0].1, &clock)
            .unwrap();
        assert_eq!(outcome, RemoteApplyOutcome::Applied);
        assert_eq!(store_b.latest_sync_seq().unwrap(), 1);
        assert!(
            store_b
                .sync_ops_for_peer_since(0, Some("mac-a"), 100)
                .unwrap()
                .is_empty()
        );
        assert_eq!(
            store_b
                .sync_ops_for_peer_since(0, Some("phone-c"), 100)
                .unwrap()
                .len(),
            1
        );
        assert_eq!(
            store_b
                .search(&ParsedQuery::parse("cross-device"), 10, 0)
                .unwrap()
                .items
                .len(),
            1
        );

        // Re-applying identical op is idempotent (Ignored, no duplicate row).
        assert_eq!(
            store_b
                .apply_remote_sync_op(&ops_from_a[0].1, &clock)
                .unwrap(),
            RemoteApplyOutcome::Ignored
        );
        assert_eq!(store_b.latest_sync_seq().unwrap(), 1);

        // Forged local-only remote op is strictly ignored.
        let forged = SyncOp {
            op_id: ItemId::from_unix_ms(clock.advance(500), [9; 10]),
            hlc: Hlc::new(clock.now_unix_ms(), 1, DeviceId::new("mac-a")),
            item_id: secret.id,
            kind: SyncOpKind::InsertItem {
                item: Box::new(secret),
            },
        };
        assert_eq!(
            store_b.apply_remote_sync_op(&forged, &clock).unwrap(),
            RemoteApplyOutcome::Ignored
        );

        // Tombstone propagates cleanly.
        clock.advance(1_000);
        assert_eq!(store_a.erase_item(id, &clock).unwrap().erased, 1);
        let tomb_ops = store_a
            .sync_ops_for_peer_since(ops_from_a[0].0, None, 100)
            .unwrap();
        assert_eq!(tomb_ops.len(), 1);
        assert_eq!(
            store_b
                .apply_remote_sync_op(&tomb_ops[0].1, &clock)
                .unwrap(),
            RemoteApplyOutcome::Applied
        );
        assert!(
            store_b
                .search(&ParsedQuery::parse("cross-device"), 10, 0)
                .unwrap()
                .items
                .is_empty()
        );

        // Revoking a peer removes it from active peers.
        assert!(
            store_a
                .revoke_sync_peer("peer-linux-b", "cli", &clock)
                .unwrap()
        );
        assert!(store_a.list_sync_peers(false).unwrap().is_empty());
        assert_eq!(store_a.list_sync_peers(true).unwrap().len(), 1);

        // Pairing again after a revoke waits for a person again, and every step was audited.
        let again = store_a.request_peer(&peer, "cli", &clock).unwrap();
        assert_eq!(again.approved_at_ms, None);
        assert!(!again.revoked);
        assert!(
            store_a
                .reject_peer("peer-linux-b", "person", &clock)
                .unwrap()
        );
        assert!(
            !store_a
                .approve_peer("peer-linux-b", "person", &clock)
                .unwrap()
        );
        let audited: Vec<String> = store_a
            .recent_agent_audit(10)
            .unwrap()
            .into_iter()
            .map(|entry| entry.action)
            .collect();
        assert_eq!(
            audited,
            [
                "pair_reject",
                "pair_request",
                "pair_revoke",
                "pair_approve",
                "pair_request"
            ]
        );
    }

    #[test]
    fn backfill_sync_ops_is_compact_newest_first_idempotent_and_hydrates() {
        let dir_a = tempfile::tempdir().unwrap();
        let dir_b = tempfile::tempdir().unwrap();
        let clock = FakeClock::new(1_766_586_000_000);
        let mut store_a = ShelfStore::open(
            &StoreConfig::new(dir_a.path().to_path_buf()),
            DeviceId::new("mac-a"),
        )
        .unwrap();
        let mut store_b = ShelfStore::open(
            &StoreConfig::new(dir_b.path().to_path_buf()),
            DeviceId::new("linux-b"),
        )
        .unwrap();

        let mut imported = Vec::new();
        for i in 0..5u64 {
            let ts = clock.advance(1_000);
            imported.push(make_text_item(
                i + 1,
                ts,
                &format!("history entry {i} {}", "x".repeat(400)),
                None,
                false,
            ));
        }
        let secret = make_text_item(99, clock.advance(1_000), "local secret", None, true);
        imported.push(secret);
        store_a
            .insert_batch(&imported, &[], DedupeMode::PreserveHistory, &clock, false)
            .unwrap();
        assert_eq!(store_a.latest_sync_seq().unwrap(), 0);

        let dry = store_a.backfill_sync_ops(&clock, None, true).unwrap();
        assert_eq!(dry.eligible, 5);
        assert_eq!(dry.queued, 0);
        assert_eq!(store_a.latest_sync_seq().unwrap(), 0);

        let first = store_a.backfill_sync_ops(&clock, Some(2), false).unwrap();
        assert_eq!(first.eligible, 5);
        assert_eq!(first.queued, 2);
        assert_eq!(first.skipped, 3);

        let second = store_a.backfill_sync_ops(&clock, None, false).unwrap();
        assert_eq!(second.eligible, 3);
        assert_eq!(second.queued, 3);
        assert_eq!(second.skipped, 0);

        let again = store_a.backfill_sync_ops(&clock, None, false).unwrap();
        assert_eq!(again.eligible, 0);
        assert_eq!(again.queued, 0);

        // Verify compact empty payload_json in sync_ops.
        let non_empty: i64 = store_a
            .conn
            .query_row(
                "SELECT count(*) FROM sync_ops WHERE op_kind = 'backfill_item' AND payload_json != ''",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(non_empty, 0);

        // Hydrated newest-first on outgoing read.
        let ops = store_a.sync_ops_for_peer_since(0, None, 10).unwrap();
        assert_eq!(ops.len(), 5);
        assert_eq!(ops[0].1.item_id, imported[4].id);
        assert_eq!(ops[4].1.item_id, imported[0].id);

        // Editing title / star on a backfilled item emits SetTitle / SetSaved, not InsertItem.
        clock.advance(1_000);
        assert!(
            store_a
                .set_title(imported[0].id, Some("Renamed".into()), &clock)
                .unwrap()
        );
        assert!(store_a.set_saved(imported[0].id, true, &clock).unwrap());
        let tail = store_a.sync_ops_for_peer_since(ops[4].0, None, 10).unwrap();
        assert_eq!(tail.len(), 2);
        assert_eq!(
            tail[0].1.kind,
            SyncOpKind::SetTitle {
                title: Some("Renamed".into())
            }
        );
        assert_eq!(tail[1].1.kind, SyncOpKind::SetSaved { is_saved: true });

        // Applying on B converges cleanly and makes the new title searchable via FTS5.
        store_b
            .apply_remote_sync_ops_batch(&ops, &[], &clock)
            .unwrap();
        store_b
            .apply_remote_sync_ops_batch(&tail, &[], &clock)
            .unwrap();
        let found = store_b
            .search(&ParsedQuery::parse("Renamed"), 10, 0)
            .unwrap();
        assert_eq!(found.items.len(), 1);
        assert_eq!(found.items[0].id, imported[0].id);
        assert!(found.items[0].is_saved);
        assert_eq!(found.items[0].title.as_deref(), Some("Renamed"));
    }

    #[test]
    fn fast_json_parsers_match_serde_json_across_canonical_escaped_and_reordered_inputs() {
        let hash = hash_bytes(b"payload");
        let samples = vec![
            ItemDetails::Text(TextMeta {
                char_count: 123,
                word_count: 19,
                line_count: 4,
                token_hint: None,
            }),
            ItemDetails::Text(TextMeta {
                char_count: 36,
                word_count: 1,
                line_count: 1,
                token_hint: Some(TokenHint::Uuid),
            }),
            ItemDetails::Code(CodeMeta {
                language: CodeLanguage::TypeScript,
                line_count: 42,
                char_count: 900,
            }),
            ItemDetails::Code(CodeMeta {
                language: CodeLanguage::StackTrace,
                line_count: 12,
                char_count: 310,
            }),
            ItemDetails::Link(LinkMeta {
                url: "https://example.com/a?b=1&c=2".into(),
                scheme: "https".into(),
                host: "example.com".into(),
                path_preview: "/a?b=1&c=2".into(),
                title: Some("Example Page".into()),
            }),
            ItemDetails::Link(LinkMeta {
                url: "https://example.com/\"quoted\"\\path".into(),
                scheme: "https".into(),
                host: "example.com".into(),
                path_preview: "/\"quoted\"".into(),
                title: None,
            }),
            ItemDetails::Image(ImageMeta {
                width: 3456,
                height: 2234,
                format: ImageFormat::Png,
                byte_size: 420_000,
                thumb_hash: Some(hash),
            }),
            ItemDetails::Image(ImageMeta {
                width: 64,
                height: 64,
                format: ImageFormat::Webp,
                byte_size: 812,
                thumb_hash: None,
            }),
            ItemDetails::Colour(ColourMeta {
                r: 255,
                g: 128,
                b: 0,
                a: 255,
                original: "#FF8000".into(),
            }),
        ];
        for details in samples {
            let json = serde_json::to_string(&details).unwrap();
            assert_eq!(parse_item_details(&json), Some(details.clone()), "{json}");
            let pretty = serde_json::to_string_pretty(&details).unwrap();
            assert_eq!(parse_item_details(&pretty), Some(details), "{pretty}");
        }
        // Reordered keys fall back cleanly.
        let reordered =
            r#"{"char_count":5,"kind":"text","line_count":1,"token_hint":null,"word_count":1}"#;
        assert_eq!(
            parse_item_details(reordered),
            serde_json::from_str::<ItemDetails>(reordered).ok()
        );
        // Duplicate `kind` tag and malformed unknown fields must reject just like `ItemDetails`.
        for invalid in [
            r#"{"kind":"text","char_count":1,"word_count":1,"line_count":1,"token_hint":null,"kind":"image"}"#,
            r#"{"kind":"text","char_count":1,"word_count":1,"line_count":1,"token_hint":null,"bad":1e400}"#,
            r#"{"kind":"text","char_count":1,"word_count":1,"line_count":1,"token_hint":null,"bad":"\ud800"}"#,
            "{bad",
        ] {
            assert_eq!(
                parse_item_details(invalid),
                serde_json::from_str::<ItemDetails>(invalid).ok(),
                "{invalid}"
            );
            assert_eq!(parse_item_details(invalid), None, "{invalid}");
        }

        // Representations: empty, single, multi, escaped, legacy without item_index, and malformed.
        assert_eq!(parse_representations("[]"), Some(Vec::new()));
        let reps = vec![
            RepresentationMeta {
                uti: "public.utf8-plain-text".into(),
                mime: "text/plain".into(),
                blob_hash: hash,
                byte_size: 42,
                item_index: 0,
            },
            RepresentationMeta {
                uti: "public.html".into(),
                mime: "text/html".into(),
                blob_hash: hash_bytes(b"html"),
                byte_size: 99,
                item_index: 1,
            },
        ];
        let reps_json = serde_json::to_string(&reps).unwrap();
        let parsed = parse_representations(&reps_json).unwrap();
        assert_eq!(parsed, reps);
        assert_eq!(parsed.capacity(), 2);

        let pretty_reps = serde_json::to_string_pretty(&reps).unwrap();
        assert_eq!(parse_representations(&pretty_reps), Some(reps));

        let legacy_no_index = reps_json.replace(",\"item_index\":0", "");
        assert_eq!(
            parse_representations(&legacy_no_index),
            serde_json::from_str::<Vec<RepresentationMeta>>(&legacy_no_index).ok()
        );
        assert_eq!(parse_representations("[{\"uti\":\"bad\""), None);
    }
}
