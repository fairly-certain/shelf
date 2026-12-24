//! SQLite WAL + external-content FTS5 store, source-app cache, settings, and append-only
//! `sync_ops` journal (designated `home(sqlite)` for workspace lints).

use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::time::Duration;

use rusqlite::{
    Connection, ErrorCode, OptionalExtension, Transaction, TransactionBehavior, params,
};
use serde::{Deserialize, Serialize};
use shelf_core::{
    AgentAction, AgentAuditEntry, AgentPolicy, Clock, MergeOutcome, PrivacyPolicy, apply_sync_op,
};
use shelf_protocol::{
    ClipItem, ContentHash, ContentKind, DeviceId, Hlc, ItemDetails, ItemId, RepresentationMeta,
    SourceAppMeta, SyncOp, SyncOpKind,
};

use crate::StoreError;
use crate::blobs::{BlobStore, StagedFile};
use crate::durable::write_all_atomic;
use crate::erase::{erase_in_tx, is_erased, is_referenced, remember_tombstone};
use crate::schema::{self, SCHEMA_VERSION, free_recency, set_blob_refs};

/// Settings key storing serialized [`AgentPolicy`].
const SETTING_AGENT_POLICY: &str = "agent_policy";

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
    /// Human-friendly peer label (e.g. `"macbook"`, `"actuallymaybe-linux"`).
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
    /// Why the last contact failed when a person has to do something about it (update Shelf, or
    /// approve this device on the other machine). Cleared by the next good contact.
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
#[derive(Debug, Clone)]
pub struct RemoteBatchOutcome {
    pub applied: u32,
    pub ignored: u32,
    pub max_seq: i64,
    /// Items inserted or updated and still present once the whole batch was applied.
    pub applied_items: Vec<ClipItem>,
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

/// Local persistence facade combining SQLite WAL + FTS5 with [`BlobStore`].
#[derive(Debug)]
pub struct ShelfStore {
    pub(crate) conn: Connection,
    pub(crate) blobs: BlobStore,
    pub(crate) db_path: PathBuf,
    pub(crate) hlc: Hlc,
    pub(crate) op_counter: u64,
}

impl ShelfStore {
    /// Opens or initialises `history.sqlite`, `blobs/`, and `thumbs/` under `config.root_dir`.
    #[expect(
        clippy::disallowed_methods,
        reason = "home(sqlite): ShelfStore owns SQLite lifecycle and memory-cap pragmas"
    )]
    pub fn open(config: &StoreConfig, device_id: DeviceId) -> Result<Self, StoreError> {
        std::fs::create_dir_all(&config.root_dir)?;
        let blobs = BlobStore::open(&config.root_dir)?;
        let db_path = config.root_dir.join("history.sqlite");
        let mut conn = Connection::open(&db_path)?;
        // Take the write lock when a transaction starts. One that starts as a reader cannot wait
        // for another writer: SQLite refuses it at once, whatever the busy timeout says.
        conn.set_transaction_behavior(TransactionBehavior::Immediate);

        apply_pragmas(&conn, config.sqlite_cache_kib, config.mmap_bytes)?;
        let found = schema::user_version(&conn)?;
        if found > SCHEMA_VERSION {
            return Err(StoreError::NewerSchema {
                found,
                known: SCHEMA_VERSION,
            });
        }
        schema::upgrade(&mut conn, &blobs)?;

        let latest_hlc = load_latest_hlc(&conn, &device_id)?;
        Ok(Self {
            conn,
            blobs,
            db_path,
            hlc: latest_hlc,
            op_counter: 0,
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

    /// Upserts a source application record (`apps` table).
    pub fn upsert_app(&self, app: &SourceAppMeta, updated_at_ms: u64) -> Result<(), StoreError> {
        upsert_app_in_conn(&self.conn, app, updated_at_ms)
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
        let res = insert_item_in_tx(&tx, &mut self.hlc, &mut self.op_counter, item, mode, clock)?;
        tx.commit()?;
        Ok(res)
    }

    /// Stores one capture: its files, then its row, under one lock and with one flush.
    ///
    /// The files reach the drive before the row is committed, so a crash can leave a file without a
    /// row but never a row without its file. Holding the lock throughout keeps an erase in another
    /// process from removing a file between the two.
    pub(crate) fn insert_capture(
        &mut self,
        item: &ClipItem,
        files: &[StagedFile],
        clock: &dyn Clock,
    ) -> Result<(ItemId, bool), StoreError> {
        let tx = self.conn.transaction()?;
        let mut missing: Vec<(&Path, &[u8])> = Vec::new();
        for file in files {
            // Only a file that a committed row relies on is known to have reached the drive.
            let settled = file.path.exists() && is_referenced(&tx, file.hash, file.role)?;
            if !settled && missing.iter().all(|(path, _)| *path != file.path) {
                missing.push((&file.path, &file.bytes));
            }
        }
        let written_before: Vec<bool> = missing.iter().map(|(path, _)| path.exists()).collect();
        let result = (|| -> Result<(ItemId, bool), StoreError> {
            if !missing.is_empty() {
                write_all_atomic(&missing)?;
            }
            let (id, deduplicated) = insert_item_in_tx(
                &tx,
                &mut self.hlc,
                &mut self.op_counter,
                item,
                DedupeMode::BumpExisting,
                clock,
            )?;
            if deduplicated && item.is_saved {
                set_saved_in_tx(&tx, &mut self.hlc, &mut self.op_counter, id, true, clock)?;
            }
            Ok((id, deduplicated))
        })();
        // Take the files back while the lock still keeps every other process from relying on them.
        // Dropping the transaction then undoes the rest.
        let result = result.and_then(|stored| {
            tx.execute_batch("COMMIT")?;
            Ok(stored)
        });
        if result.is_err() {
            for ((path, _), existed) in missing.iter().zip(written_before) {
                if !existed {
                    drop(std::fs::remove_file(path));
                }
            }
        }
        result
    }

    /// Inserts a batch of items inside one SQLite transaction (fast path for Paste migration and
    /// initial sync catch-up).
    ///
    /// Returns `(inserted_count, deduplicated_count)`.
    pub fn insert_batch(
        &mut self,
        items: &[ClipItem],
        mode: DedupeMode,
        clock: &dyn Clock,
        record_sync_ops: bool,
    ) -> Result<(u64, u64), StoreError> {
        let tx = self.conn.transaction()?;
        let mut inserted = 0u64;
        let mut deduped = 0u64;
        for item in items {
            let (_, was_deduped) = if record_sync_ops {
                insert_item_in_tx(&tx, &mut self.hlc, &mut self.op_counter, item, mode, clock)?
            } else {
                insert_item_no_op_in_tx(&tx, item, mode)?
            };
            if was_deduped {
                deduped += 1;
            } else {
                inserted += 1;
            }
        }
        tx.commit()?;
        Ok((inserted, deduped))
    }

    /// Fetches a single item, hidden or not, by [`ItemId`]. An erased item is gone.
    pub fn get_item(&self, id: ItemId) -> Result<Option<ClipItem>, StoreError> {
        read_item(&self.conn, &id.to_string())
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
        let mut ids = Vec::new();
        for id in rows {
            ids.push(ItemId::from_str(&id?)?);
        }
        Ok(ids)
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

    /// Appends an entry to the `agent_audit` log for visibility into local agent pasteboard access.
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
        let changed = set_saved_in_tx(
            &tx,
            &mut self.hlc,
            &mut self.op_counter,
            id,
            is_saved,
            clock,
        )?;
        tx.commit()?;
        Ok(changed)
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
    /// and Rust so `LIMIT` is never starved by local-only rows.
    pub fn sync_ops_for_peer_since(
        &self,
        after_seq: i64,
        exclude_device: Option<&str>,
        limit: usize,
    ) -> Result<Vec<(i64, SyncOp)>, StoreError> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT seq, payload_json
             FROM sync_ops
             WHERE seq > ?1
               AND (?2 IS NULL OR hlc_device != ?2)
               AND coalesce(json_extract(payload_json, '$.kind.item.is_local_only'), 0) = 0
             ORDER BY seq ASC
             LIMIT ?3",
        )?;
        let rows = stmt.query_map(
            params![
                after_seq,
                exclude_device,
                i64::try_from(limit).unwrap_or(256)
            ],
            |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)),
        )?;
        let mut out = Vec::new();
        for row in rows {
            let (seq, json) = row?;
            let op: SyncOp = serde_json::from_str(&json)?;
            if matches!(&op.kind, SyncOpKind::InsertItem { item } if item.is_local_only) {
                continue;
            }
            out.push((seq, op));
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

    /// Reconciles a single remote [`SyncOp`] into local SQLite state using deterministic HLC
    /// ordering without appending a duplicate `sync_ops` row (preventing peer echo loops).
    pub fn apply_remote_sync_op(
        &mut self,
        op: &SyncOp,
        clock: &dyn Clock,
    ) -> Result<RemoteApplyOutcome, StoreError> {
        let now = clock.now_unix_ms();
        let tx = self.conn.transaction()?;
        let outcome = apply_remote_sync_op_in_tx(&tx, op, now)?;
        tx.commit()?;
        self.hlc = self.hlc.merge(now, &op.hlc);
        // The ops are applied. Files that could not go yet stay queued for the timer to retry.
        drop(self.finish_erasing());
        Ok(match outcome {
            RemoteChange::Ignored => RemoteApplyOutcome::Ignored,
            RemoteChange::Stored(_) | RemoteChange::Erased => RemoteApplyOutcome::Applied,
        })
    }

    /// Reconciles a batch of remote `(seq, SyncOp)` pairs inside ONE SQLite transaction without
    /// echoing duplicate `sync_ops` rows.
    pub fn apply_remote_sync_ops_batch(
        &mut self,
        ops: &[(i64, SyncOp)],
        clock: &dyn Clock,
    ) -> Result<RemoteBatchOutcome, StoreError> {
        let now = clock.now_unix_ms();
        let tx = self.conn.transaction()?;
        let mut applied = 0u32;
        let mut ignored = 0u32;
        let mut max_seq = 0i64;
        let mut applied_items = Vec::new();
        for (seq, op) in ops {
            max_seq = max_seq.max(*seq);
            match apply_remote_sync_op_in_tx(&tx, op, now)? {
                RemoteChange::Stored(item) => {
                    applied += 1;
                    applied_items.push(*item);
                }
                RemoteChange::Erased => {
                    applied += 1;
                    applied_items.retain(|item: &ClipItem| item.id != op.item_id);
                }
                RemoteChange::Ignored => ignored += 1,
            }
        }
        tx.commit()?;
        for (_, op) in ops {
            self.hlc = self.hlc.merge(now, &op.hlc);
        }
        // The ops are applied. Files that could not go yet stay queued for the timer to retry.
        drop(self.finish_erasing());
        Ok(RemoteBatchOutcome {
            applied,
            ignored,
            max_seq,
            applied_items,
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
        Ok(())
    }

    /// Updates an item's structured details, title, and preview text (used by background thumbnail
    /// generation and repair passes).
    pub fn update_item_metadata(
        &mut self,
        id: ItemId,
        details: &ItemDetails,
        title: Option<&str>,
        preview_text: &str,
    ) -> Result<bool, StoreError> {
        let id_str = id.to_string();
        let tx = self.conn.transaction()?;
        let Some(item) = read_item(&tx, &id_str)? else {
            return Ok(false);
        };
        tx.execute(
            "UPDATE items SET details_json = ?1, title = ?2, preview_text = ?3 WHERE id = ?4",
            params![serde_json::to_string(details)?, title, preview_text, id_str],
        )?;
        let seq = item_seq(&tx, &id_str)?;
        set_blob_refs(&tx, seq, &item.representations, Some(details))?;
        tx.commit()?;
        Ok(true)
    }

    /// Returns all active image items whose `thumb_hash` is currently unset.
    pub fn list_images_missing_thumbs(&self) -> Result<Vec<ClipItem>, StoreError> {
        let mut stmt = self.conn.prepare_cached(&format!(
            "SELECT {ITEM_COLUMNS} FROM items i LEFT JOIN apps a ON a.bundle_id = i.source_bundle_id
             WHERE i.deleted_at_ms IS NULL
               AND i.kind = 'image'
               AND i.details_json LIKE '%\"thumb_hash\":null%'"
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

/// What a remote op did to the local store.
enum RemoteChange {
    Stored(Box<ClipItem>),
    Erased,
    Ignored,
}

fn apply_remote_sync_op_in_tx(
    tx: &Transaction<'_>,
    op: &SyncOp,
    now_ms: u64,
) -> Result<RemoteChange, StoreError> {
    let id_str = op.item_id.to_string();
    let existing = read_item(tx, &id_str)?;
    if existing.as_ref().is_some_and(|item| item.is_local_only) || is_erased(tx, &id_str)? {
        return Ok(RemoteChange::Ignored);
    }
    let existing_hlc: Option<Hlc> = tx
        .query_row(
            "SELECT last_hlc_wall, last_hlc_counter, last_hlc_device
             FROM item_sync_state WHERE item_id = ?1",
            params![id_str],
            |r| {
                Ok(Hlc::new(
                    u64::try_from(r.get::<_, i64>(0)?).unwrap_or(0),
                    u16::try_from(r.get::<_, i64>(1)?).unwrap_or(0),
                    DeviceId::new(r.get::<_, String>(2)?),
                ))
            },
        )
        .optional()?;

    let change = match apply_sync_op(existing.as_ref(), existing_hlc.as_ref(), op) {
        MergeOutcome::Ignored => return Ok(RemoteChange::Ignored),
        MergeOutcome::Erased => {
            if erase_in_tx(tx, op.item_id, now_ms)?.is_some() {
                RemoteChange::Erased
            } else {
                // The delete overtook the clip. Remember it, so the clip is refused when it comes.
                remember_tombstone(tx, &id_str, now_ms)?;
                RemoteChange::Ignored
            }
        }
        MergeOutcome::Updated(next) => {
            if existing.is_some() {
                update_item_row(tx, &next)?;
            } else {
                insert_item_row(tx, &next)?;
            }
            RemoteChange::Stored(next)
        }
    };
    if existing_hlc.is_none_or(|current| op.hlc > current) {
        record_item_hlc(tx, &id_str, &op.hlc)?;
    }
    Ok(change)
}

fn record_item_hlc(conn: &Connection, id: &str, hlc: &Hlc) -> Result<(), StoreError> {
    conn.prepare_cached(
        "INSERT INTO item_sync_state (item_id, last_hlc_wall, last_hlc_counter, last_hlc_device)
         VALUES (?1, ?2, ?3, ?4)
         ON CONFLICT(item_id) DO UPDATE SET
             last_hlc_wall = excluded.last_hlc_wall,
             last_hlc_counter = excluded.last_hlc_counter,
             last_hlc_device = excluded.last_hlc_device",
    )?
    .execute(params![
        id,
        to_i64(hlc.wall_ms),
        i64::from(hlc.counter),
        hlc.device_id.as_str(),
    ])?;
    Ok(())
}

fn load_latest_hlc(conn: &Connection, device_id: &DeviceId) -> Result<Hlc, StoreError> {
    let op_row: Option<(i64, i64)> = conn
        .query_row(
            "SELECT hlc_wall_ms, hlc_counter FROM sync_ops
             ORDER BY hlc_wall_ms DESC, hlc_counter DESC LIMIT 1",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    let state_row: Option<(i64, i64)> = conn
        .query_row(
            "SELECT last_hlc_wall, last_hlc_counter FROM item_sync_state
             ORDER BY last_hlc_wall DESC, last_hlc_counter DESC LIMIT 1",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    let best = match (op_row, state_row) {
        (Some(a), Some(b)) => Some(a.max(b)),
        (Some(a), None) => Some(a),
        (None, Some(b)) => Some(b),
        (None, None) => None,
    };
    match best {
        Some((wall, counter)) => Ok(Hlc::new(
            u64::try_from(wall).unwrap_or(0),
            u16::try_from(counter).unwrap_or(0),
            device_id.clone(),
        )),
        None => Ok(Hlc::new(0, 0, device_id.clone())),
    }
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

fn insert_item_in_tx(
    tx: &Transaction<'_>,
    hlc: &mut Hlc,
    op_counter: &mut u64,
    item: &ClipItem,
    mode: DedupeMode,
    clock: &dyn Clock,
) -> Result<(ItemId, bool), StoreError> {
    let (stored_id, was_deduped) = insert_item_no_op_in_tx(tx, item, mode)?;
    if !item.is_local_only && !was_deduped {
        append_sync_op(
            tx,
            hlc,
            op_counter,
            clock.now_unix_ms(),
            stored_id,
            &SyncOpKind::InsertItem {
                item: Box::new(item.clone()),
            },
        )?;
    }
    Ok((stored_id, was_deduped))
}

fn insert_item_no_op_in_tx(
    tx: &Transaction<'_>,
    item: &ClipItem,
    mode: DedupeMode,
) -> Result<(ItemId, bool), StoreError> {
    if mode == DedupeMode::BumpExisting {
        let existing: Option<(i64, String, i64)> = tx
            .prepare_cached(
                "SELECT seq, id, updated_at_ms FROM items
                 WHERE content_hash = ?1 AND kind = ?2 AND is_local_only = ?3
                   AND deleted_at_ms IS NULL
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
        if let Some((seq, id, last_used)) = existing {
            if let Some(app) = &item.source_app {
                upsert_app_in_conn(tx, app, item.updated_at_ms)?;
            }
            let used = to_i64(item.updated_at_ms);
            if used > last_used {
                tx.prepare_cached(
                    "UPDATE items SET updated_at_ms = ?1, recency = ?2 WHERE seq = ?3",
                )?
                .execute(params![used, free_recency(tx, used)?, seq])?;
            }
            return Ok((ItemId::from_str(&id)?, true));
        }
    }

    let id = item.id.to_string();
    let known: bool = tx
        .prepare_cached("SELECT EXISTS(SELECT 1 FROM items WHERE id = ?1)")?
        .query_row(params![id], |r| r.get(0))?;
    if known || is_erased(tx, &id)? {
        return Ok((item.id, true));
    }
    insert_item_row(tx, item)?;
    Ok((item.id, false))
}

/// Adds a row with its place in the order of use, its index entry and its file references.
fn insert_item_row(tx: &Transaction<'_>, item: &ClipItem) -> Result<(), StoreError> {
    if let Some(app) = &item.source_app {
        upsert_app_in_conn(tx, app, item.updated_at_ms)?;
    }
    let used = to_i64(item.updated_at_ms);
    tx.prepare_cached(
        "INSERT INTO items (
             id, created_at_ms, updated_at_ms, origin_device, kind, details_json, title,
             preview_text, search_text, content_hash, source_bundle_id, source_name,
             representations_json, is_saved, is_local_only, deleted_at_ms, source_url, recency
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18)",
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
    ])?;
    let seq = tx.last_insert_rowid();
    set_blob_refs(tx, seq, &item.representations, Some(&item.details))
}

/// Rewrites an existing row from `item`, keeping its place unless it was used more recently.
fn update_item_row(tx: &Transaction<'_>, item: &ClipItem) -> Result<(), StoreError> {
    if let Some(app) = &item.source_app {
        upsert_app_in_conn(tx, app, item.updated_at_ms)?;
    }
    let id = item.id.to_string();
    let (seq, last_used): (i64, i64) = tx.query_row(
        "SELECT seq, updated_at_ms FROM items WHERE id = ?1",
        params![id],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    let used = to_i64(item.updated_at_ms);
    if used != last_used {
        tx.execute(
            "UPDATE items SET updated_at_ms = ?1, recency = ?2 WHERE seq = ?3",
            params![used, free_recency(tx, used)?, seq],
        )?;
    }
    tx.execute(
        "UPDATE items SET
             kind = ?1, details_json = ?2, title = ?3, preview_text = ?4, search_text = ?5,
             content_hash = ?6, source_bundle_id = ?7, source_name = ?8,
             representations_json = ?9, is_saved = ?10, deleted_at_ms = ?11, source_url = ?12
         WHERE seq = ?13",
        params![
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
            item.deleted_at_ms.map(to_i64),
            item.source_url,
            seq,
        ],
    )?;
    set_blob_refs(tx, seq, &item.representations, Some(&item.details))
}

fn set_saved_in_tx(
    tx: &Transaction<'_>,
    hlc: &mut Hlc,
    op_counter: &mut u64,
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
        append_sync_op(
            tx,
            hlc,
            op_counter,
            clock.now_unix_ms(),
            id,
            &SyncOpKind::SetSaved { is_saved },
        )?;
    }
    Ok(is_local_only.is_some())
}

fn read_item(conn: &Connection, id: &str) -> Result<Option<ClipItem>, StoreError> {
    conn.prepare_cached(&format!(
        "SELECT {ITEM_COLUMNS} FROM items i LEFT JOIN apps a ON a.bundle_id = i.source_bundle_id
         WHERE i.id = ?1"
    ))?
    .query_row(params![id], row_to_clip_item)
    .optional()
    .map_err(StoreError::from)
}

fn item_seq(conn: &Connection, id: &str) -> Result<i64, StoreError> {
    Ok(
        conn.query_row("SELECT seq FROM items WHERE id = ?1", params![id], |r| {
            r.get(0)
        })?,
    )
}

fn os_random_10_bytes(counter: u64) -> [u8; 10] {
    use std::collections::hash_map::RandomState;
    use std::hash::{BuildHasher, Hasher};

    let mut h1 = RandomState::new().build_hasher();
    h1.write_u64(counter);
    let a = h1.finish().to_be_bytes();
    let mut h2 = RandomState::new().build_hasher();
    h2.write_u32(std::process::id());
    h2.write_u64(counter.wrapping_mul(0x9E37_79B9_7F4A_7C15));
    let b = h2.finish().to_be_bytes();
    let mut out = [0u8; 10];
    out[..8].copy_from_slice(&a);
    out[8..10].copy_from_slice(&b[..2]);
    out
}

pub(crate) fn append_sync_op(
    tx: &Transaction<'_>,
    hlc: &mut Hlc,
    op_counter: &mut u64,
    now_ms: u64,
    item_id: ItemId,
    kind: &SyncOpKind,
) -> Result<(), StoreError> {
    // Re-synchronise with the highest persisted HLC inside the write transaction so concurrent
    // local processes (CLI + desktop) remain strictly monotonic without colliding.
    let db_hlc = load_latest_hlc(tx, &hlc.device_id)?;
    let merged = hlc.merge(now_ms, &db_hlc);
    let next_hlc = merged.tick(now_ms);
    *op_counter = op_counter.wrapping_add(1);
    let op_id = ItemId::from_unix_ms(next_hlc.wall_ms, os_random_10_bytes(*op_counter));

    let op = SyncOp {
        op_id,
        hlc: next_hlc.clone(),
        item_id,
        kind: kind.clone(),
    };
    let op_kind = match kind {
        SyncOpKind::InsertItem { .. } => "insert_item",
        SyncOpKind::TombstoneItem { .. } => "tombstone_item",
        SyncOpKind::SetSaved { .. } => "set_saved",
        SyncOpKind::SetTitle { .. } => "set_title",
    };
    let payload_json = serde_json::to_string(&op)?;

    tx.execute(
        "INSERT INTO sync_ops (
             op_id, hlc_wall_ms, hlc_counter, hlc_device,
             item_id, op_kind, payload_json, created_at_ms
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
        params![
            op_id.to_string(),
            to_i64(next_hlc.wall_ms),
            i64::from(next_hlc.counter),
            next_hlc.device_id.as_str(),
            item_id.to_string(),
            op_kind,
            payload_json,
            to_i64(now_ms),
        ],
    )?;

    record_item_hlc(tx, &item_id.to_string(), &next_hlc)?;

    *hlc = next_hlc;
    Ok(())
}

/// Columns [`row_to_clip_item`] reads, from `items i LEFT JOIN apps a`.
pub(crate) const ITEM_COLUMNS: &str = "i.id, i.created_at_ms, i.updated_at_ms, i.origin_device,
    i.kind, i.details_json, i.title, i.preview_text, i.search_text, i.content_hash,
    i.source_bundle_id, a.name, a.accent_argb, a.icon_hash, i.representations_json, i.is_saved,
    i.is_local_only, i.deleted_at_ms, i.source_url";

pub(crate) fn row_to_clip_item(row: &rusqlite::Row<'_>) -> rusqlite::Result<ClipItem> {
    let id_str: String = row.get(0)?;
    let created_at_ms: i64 = row.get(1)?;
    let updated_at_ms: i64 = row.get(2)?;
    let origin_device: String = row.get(3)?;
    let kind_str: String = row.get(4)?;
    let details_json: String = row.get(5)?;
    let title: Option<String> = row.get(6)?;
    let preview_text: String = row.get(7)?;
    let search_text: String = row.get(8)?;
    let content_hash_str: String = row.get(9)?;
    let source_bundle_id: Option<String> = row.get(10)?;
    let app_name: Option<String> = row.get(11)?;
    let app_accent: Option<i64> = row.get(12)?;
    let app_icon_hash: Option<String> = row.get(13)?;
    let reps_json: String = row.get(14)?;
    let is_saved: i64 = row.get(15)?;
    let is_local_only: i64 = row.get(16)?;
    let deleted_at_ms: Option<i64> = row.get(17)?;
    let source_url: Option<String> = row.get(18)?;

    let id = ItemId::from_str(&id_str).map_err(sql_conv_err)?;
    let kind = ContentKind::from_str(&kind_str).map_err(sql_conv_err)?;
    let details: ItemDetails = serde_json::from_str(&details_json).map_err(sql_conv_err)?;
    let content_hash = ContentHash::from_str(&content_hash_str).map_err(sql_conv_err)?;
    let representations: Vec<RepresentationMeta> =
        serde_json::from_str(&reps_json).map_err(sql_conv_err)?;

    let source_app = match source_bundle_id {
        Some(bundle_id) => {
            let icon_hash = app_icon_hash
                .as_deref()
                .map(ContentHash::from_str)
                .transpose()
                .map_err(sql_conv_err)?;
            Some(SourceAppMeta {
                name: app_name.unwrap_or_else(|| bundle_id.clone()),
                bundle_id,
                accent_argb: app_accent.and_then(|v| u32::try_from(v).ok()),
                icon_hash,
            })
        }
        None => None,
    };

    Ok(ClipItem {
        id,
        created_at_ms: u64::try_from(created_at_ms).unwrap_or(0),
        updated_at_ms: u64::try_from(updated_at_ms).unwrap_or(0),
        origin_device: DeviceId::new(origin_device),
        kind,
        details,
        title,
        preview_text,
        search_text,
        content_hash,
        source_app,
        source_url,
        representations,
        is_saved: is_saved != 0,
        is_local_only: is_local_only != 0,
        deleted_at_ms: deleted_at_ms.and_then(|v| u64::try_from(v).ok()),
    })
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

pub(crate) fn to_i64(v: u64) -> i64 {
    i64::try_from(v).unwrap_or(i64::MAX)
}

#[cfg(test)]
mod tests {
    use super::*;
    use shelf_core::{ClassificationInput, FakeClock, ParsedQuery, classify, hash_bytes};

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
        assert_eq!(store.sync_ops_since(0, 50).unwrap().len(), 1);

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
        assert!(matches!(
            ops[1].1.kind,
            SyncOpKind::SetSaved { is_saved: true }
        ));

        // Erasing takes the item's own ops out of the journal and leaves only the deletion.
        clock.advance(1_000);
        assert!(store.erase_item(id1, &clock).unwrap());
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

        // Apply on B: item appears in FTS5 search AND sync_ops on B stays 0 (no echo loop).
        let outcome = store_b
            .apply_remote_sync_op(&ops_from_a[0].1, &clock)
            .unwrap();
        assert_eq!(outcome, RemoteApplyOutcome::Applied);
        assert_eq!(store_b.latest_sync_seq().unwrap(), 0);
        assert_eq!(
            store_b
                .search(&ParsedQuery::parse("cross-device"), 10, 0)
                .unwrap()
                .items
                .len(),
            1
        );

        // Re-applying identical op is idempotent (Ignored).
        assert_eq!(
            store_b
                .apply_remote_sync_op(&ops_from_a[0].1, &clock)
                .unwrap(),
            RemoteApplyOutcome::Ignored
        );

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
        assert!(store_a.erase_item(id, &clock).unwrap());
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
}
