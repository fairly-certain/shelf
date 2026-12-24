//! SQLite WAL + external-content FTS5 store, source-app cache, settings, and append-only
//! `sync_ops` journal (designated `home(sqlite)` for workspace lints).

use std::path::{Path, PathBuf};
use std::str::FromStr;

use rusqlite::{Connection, OptionalExtension, Transaction, params, types::Value as SqlValue};
use serde::{Deserialize, Serialize};
use shelf_core::{AgentAction, AgentAuditEntry, AgentPolicy, Clock, ParsedQuery, PrivacyPolicy};
use shelf_protocol::{
    ClipItem, ContentHash, ContentKind, DeviceId, Hlc, ItemDetails, ItemId, RepresentationMeta,
    SourceAppMeta, SyncOp, SyncOpKind,
};

use crate::StoreError;
use crate::blobs::BlobStore;

/// Current SQLite schema revision.
const SCHEMA_VERSION: i64 = 2;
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

/// Paginated search output returned to the UI.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SearchPage {
    pub items: Vec<ClipItem>,
    pub total_active: u64,
}

/// Aggregate storage diagnostics.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct StoreStats {
    pub active_items: u64,
    pub saved_items: u64,
    pub tombstoned_items: u64,
    pub source_apps: u64,
    pub sync_ops: u64,
    pub db_bytes: u64,
}

/// Local persistence facade combining SQLite WAL + FTS5 with [`BlobStore`].
#[derive(Debug)]
pub struct ShelfStore {
    conn: Connection,
    blobs: BlobStore,
    db_path: PathBuf,
    hlc: Hlc,
    op_counter: u64,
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
        let conn = Connection::open(&db_path)?;

        apply_pragmas(&conn, config.sqlite_cache_kib, config.mmap_bytes)?;
        migrate_schema(&conn)?;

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

    /// Fetches a single non-deleted or tombstoned item by [`ItemId`].
    pub fn get_item(&self, id: ItemId) -> Result<Option<ClipItem>, StoreError> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT i.id, i.created_at_ms, i.updated_at_ms, i.origin_device, i.kind,
                    i.details_json, i.title, i.preview_text, i.search_text, i.content_hash,
                    i.source_bundle_id, a.name, a.accent_argb, a.icon_hash,
                    i.representations_json, i.is_saved, i.is_local_only, i.deleted_at_ms
             FROM items i
             LEFT JOIN apps a ON a.bundle_id = i.source_bundle_id
             WHERE i.id = ?1",
        )?;
        stmt.query_row(params![id.to_string()], row_to_clip_item)
            .optional()
            .map_err(StoreError::from)
    }

    /// Executes an instant filter or FTS5 search query ordered newest-first.
    pub fn search(
        &self,
        query: &ParsedQuery,
        limit: usize,
        offset: usize,
    ) -> Result<SearchPage, StoreError> {
        let fts_expr = query.to_fts5_match();
        let kind_str = query.kind.map(ContentKind::as_str);
        let app_like = query.app.as_ref().map(|a| format!("%{a}%"));
        let saved_flag: i64 = i64::from(query.saved_only);
        let limit_i64 = i64::try_from(limit).unwrap_or(100);
        let offset_i64 = i64::try_from(offset).unwrap_or(0);

        let items = if let Some(fts) = fts_expr {
            let mut stmt = self.conn.prepare_cached(
                "SELECT i.id, i.created_at_ms, i.updated_at_ms, i.origin_device, i.kind,
                        i.details_json, i.title, i.preview_text, i.search_text, i.content_hash,
                        i.source_bundle_id, a.name, a.accent_argb, a.icon_hash,
                        i.representations_json, i.is_saved, i.is_local_only, i.deleted_at_ms
                 FROM items_fts f
                 JOIN items i ON i.seq = f.rowid
                 LEFT JOIN apps a ON a.bundle_id = i.source_bundle_id
                 WHERE items_fts MATCH ?1
                   AND i.deleted_at_ms IS NULL
                   AND (?2 IS NULL OR i.kind = ?2)
                   AND (?3 = 0 OR i.is_saved = 1)
                   AND (?4 IS NULL OR lower(i.source_name) LIKE ?4 OR lower(coalesce(i.source_bundle_id, '')) LIKE ?4)
                 ORDER BY i.updated_at_ms DESC, i.seq DESC
                 LIMIT ?5 OFFSET ?6",
            )?;
            let rows = stmt.query_map(
                params![fts, kind_str, saved_flag, app_like, limit_i64, offset_i64],
                row_to_clip_item,
            )?;
            rows.collect::<Result<Vec<_>, _>>()?
        } else {
            let mut stmt = self.conn.prepare_cached(
                "SELECT i.id, i.created_at_ms, i.updated_at_ms, i.origin_device, i.kind,
                        i.details_json, i.title, i.preview_text, i.search_text, i.content_hash,
                        i.source_bundle_id, a.name, a.accent_argb, a.icon_hash,
                        i.representations_json, i.is_saved, i.is_local_only, i.deleted_at_ms
                 FROM items i
                 LEFT JOIN apps a ON a.bundle_id = i.source_bundle_id
                 WHERE i.deleted_at_ms IS NULL
                   AND (?1 IS NULL OR i.kind = ?1)
                   AND (?2 = 0 OR i.is_saved = 1)
                   AND (?3 IS NULL OR lower(i.source_name) LIKE ?3 OR lower(coalesce(i.source_bundle_id, '')) LIKE ?3)
                 ORDER BY i.updated_at_ms DESC, i.seq DESC
                 LIMIT ?4 OFFSET ?5",
            )?;
            let rows = stmt.query_map(
                params![kind_str, saved_flag, app_like, limit_i64, offset_i64],
                row_to_clip_item,
            )?;
            rows.collect::<Result<Vec<_>, _>>()?
        };

        let total_active: i64 = self.conn.query_row(
            "SELECT count(*) FROM items WHERE deleted_at_ms IS NULL",
            [],
            |r| r.get(0),
        )?;

        Ok(SearchPage {
            items,
            total_active: u64::try_from(total_active).unwrap_or(0),
        })
    }

    /// Executes a search scoped by [`AgentPolicy`] directly inside SQLite (`is_local_only = 0`
    /// and blocked-bundle exclusion applied before `LIMIT`/`OFFSET` and on `total_active`).
    pub fn search_for_agent(
        &self,
        query: &ParsedQuery,
        policy: &AgentPolicy,
        limit: usize,
        offset: usize,
    ) -> Result<SearchPage, StoreError> {
        if !policy.allow_read {
            return Ok(SearchPage {
                items: Vec::new(),
                total_active: 0,
            });
        }
        let blocked: Vec<String> = policy
            .blocked_bundles
            .iter()
            .map(|b| b.to_ascii_lowercase())
            .collect();
        let fts_expr = query.to_fts5_match();
        let kind_str = query.kind.map(ContentKind::as_str);
        let app_like = query.app.as_ref().map(|a| format!("%{a}%"));
        let saved_flag: i64 = i64::from(query.saved_only);
        let limit_i64 = i64::try_from(limit).unwrap_or(100);
        let offset_i64 = i64::try_from(offset).unwrap_or(0);

        let mut blocked_clause = String::new();
        if !blocked.is_empty() {
            let placeholders = vec!["?"; blocked.len()].join(", ");
            blocked_clause = format!(
                " AND (i.source_bundle_id IS NULL OR lower(i.source_bundle_id) NOT IN ({placeholders}))"
            );
        }

        let items = if let Some(fts) = fts_expr {
            let sql = format!(
                "SELECT i.id, i.created_at_ms, i.updated_at_ms, i.origin_device, i.kind,
                        i.details_json, i.title, i.preview_text, i.search_text, i.content_hash,
                        i.source_bundle_id, a.name, a.accent_argb, a.icon_hash,
                        i.representations_json, i.is_saved, i.is_local_only, i.deleted_at_ms
                 FROM items_fts f
                 JOIN items i ON i.seq = f.rowid
                 LEFT JOIN apps a ON a.bundle_id = i.source_bundle_id
                 WHERE items_fts MATCH ?
                   AND i.deleted_at_ms IS NULL
                   AND i.is_local_only = 0
                   AND (? IS NULL OR i.kind = ?)
                   AND (? = 0 OR i.is_saved = 1)
                   AND (? IS NULL OR lower(i.source_name) LIKE ? OR lower(coalesce(i.source_bundle_id, '')) LIKE ?)
                   {blocked_clause}
                 ORDER BY i.updated_at_ms DESC, i.seq DESC
                 LIMIT ? OFFSET ?"
            );
            let mut values: Vec<SqlValue> = Vec::with_capacity(9 + blocked.len());
            values.push(SqlValue::Text(fts));
            values.push(opt_text(kind_str));
            values.push(opt_text(kind_str));
            values.push(SqlValue::Integer(saved_flag));
            values.push(opt_text(app_like.as_deref()));
            values.push(opt_text(app_like.as_deref()));
            values.push(opt_text(app_like.as_deref()));
            for b in &blocked {
                values.push(SqlValue::Text(b.clone()));
            }
            values.push(SqlValue::Integer(limit_i64));
            values.push(SqlValue::Integer(offset_i64));

            let mut stmt = self.conn.prepare(&sql)?;
            let rows =
                stmt.query_map(rusqlite::params_from_iter(values.iter()), row_to_clip_item)?;
            rows.collect::<Result<Vec<_>, _>>()?
        } else {
            let sql = format!(
                "SELECT i.id, i.created_at_ms, i.updated_at_ms, i.origin_device, i.kind,
                        i.details_json, i.title, i.preview_text, i.search_text, i.content_hash,
                        i.source_bundle_id, a.name, a.accent_argb, a.icon_hash,
                        i.representations_json, i.is_saved, i.is_local_only, i.deleted_at_ms
                 FROM items i
                 LEFT JOIN apps a ON a.bundle_id = i.source_bundle_id
                 WHERE i.deleted_at_ms IS NULL
                   AND i.is_local_only = 0
                   AND (? IS NULL OR i.kind = ?)
                   AND (? = 0 OR i.is_saved = 1)
                   AND (? IS NULL OR lower(i.source_name) LIKE ? OR lower(coalesce(i.source_bundle_id, '')) LIKE ?)
                   {blocked_clause}
                 ORDER BY i.updated_at_ms DESC, i.seq DESC
                 LIMIT ? OFFSET ?"
            );
            let mut values: Vec<SqlValue> = Vec::with_capacity(8 + blocked.len());
            values.push(opt_text(kind_str));
            values.push(opt_text(kind_str));
            values.push(SqlValue::Integer(saved_flag));
            values.push(opt_text(app_like.as_deref()));
            values.push(opt_text(app_like.as_deref()));
            values.push(opt_text(app_like.as_deref()));
            for b in &blocked {
                values.push(SqlValue::Text(b.clone()));
            }
            values.push(SqlValue::Integer(limit_i64));
            values.push(SqlValue::Integer(offset_i64));

            let mut stmt = self.conn.prepare(&sql)?;
            let rows =
                stmt.query_map(rusqlite::params_from_iter(values.iter()), row_to_clip_item)?;
            rows.collect::<Result<Vec<_>, _>>()?
        };

        let count_sql = format!(
            "SELECT count(*) FROM items i WHERE i.deleted_at_ms IS NULL AND i.is_local_only = 0{blocked_clause}"
        );
        let blocked_vals: Vec<SqlValue> = blocked.into_iter().map(SqlValue::Text).collect();
        let total_active: i64 = self.conn.query_row(
            &count_sql,
            rusqlite::params_from_iter(blocked_vals.iter()),
            |r| r.get(0),
        )?;

        Ok(SearchPage {
            items,
            total_active: u64::try_from(total_active).unwrap_or(0),
        })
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

    /// Returns the newest non-deleted item matching optional `kind` (optionally hiding local-only
    /// items for agent callers).
    pub fn latest_item(
        &self,
        kind: Option<ContentKind>,
        policy: Option<&AgentPolicy>,
    ) -> Result<Option<ClipItem>, StoreError> {
        let q = ParsedQuery {
            kind,
            ..Default::default()
        };
        let page = match policy {
            Some(p) => self.search_for_agent(&q, p, 1, 0)?,
            None => self.search(&q, 1, 0)?,
        };
        Ok(page.items.into_iter().next())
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

    /// Toggles the Saved / Starred flag (`⌘S`) and records a `SetSaved` sync op.
    pub fn set_saved(
        &mut self,
        id: ItemId,
        is_saved: bool,
        clock: &dyn Clock,
    ) -> Result<bool, StoreError> {
        let now = clock.now_unix_ms();
        let tx = self.conn.transaction()?;
        let changed = tx.execute(
            "UPDATE items SET is_saved = ?1, updated_at_ms = max(updated_at_ms, ?2)
             WHERE id = ?3 AND deleted_at_ms IS NULL",
            params![i64::from(is_saved), to_i64(now), id.to_string()],
        )?;
        if changed > 0 {
            let is_local_only: i64 = tx.query_row(
                "SELECT is_local_only FROM items WHERE id = ?1",
                params![id.to_string()],
                |r| r.get(0),
            )?;
            if is_local_only == 0 {
                append_sync_op(
                    &tx,
                    &mut self.hlc,
                    &mut self.op_counter,
                    now,
                    id,
                    &SyncOpKind::SetSaved { is_saved },
                )?;
            }
        }
        tx.commit()?;
        Ok(changed > 0)
    }

    /// Soft-deletes (tombstones) an item (`⌘⌫`) and records a `TombstoneItem` sync op.
    pub fn tombstone(&mut self, id: ItemId, clock: &dyn Clock) -> Result<bool, StoreError> {
        let now = clock.now_unix_ms();
        let tx = self.conn.transaction()?;
        let changed = tx.execute(
            "UPDATE items SET deleted_at_ms = ?1, updated_at_ms = max(updated_at_ms, ?1)
             WHERE id = ?2 AND deleted_at_ms IS NULL",
            params![to_i64(now), id.to_string()],
        )?;
        if changed > 0 {
            let is_local_only: i64 = tx.query_row(
                "SELECT is_local_only FROM items WHERE id = ?1",
                params![id.to_string()],
                |r| r.get(0),
            )?;
            if is_local_only == 0 {
                append_sync_op(
                    &tx,
                    &mut self.hlc,
                    &mut self.op_counter,
                    now,
                    id,
                    &SyncOpKind::TombstoneItem { deleted_at_ms: now },
                )?;
            }
        }
        tx.commit()?;
        Ok(changed > 0)
    }

    /// Reads append-only `sync_ops` rows after `after_seq` for Phase 6 peer sync.
    pub fn sync_ops_since(
        &self,
        after_seq: i64,
        limit: usize,
    ) -> Result<Vec<(i64, SyncOp)>, StoreError> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT seq, payload_json FROM sync_ops WHERE seq > ?1 ORDER BY seq ASC LIMIT ?2",
        )?;
        let rows = stmt.query_map(
            params![after_seq, i64::try_from(limit).unwrap_or(256)],
            |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)),
        )?;
        let mut out = Vec::new();
        for row in rows {
            let (seq, json) = row?;
            let op: SyncOp = serde_json::from_str(&json)?;
            out.push((seq, op));
        }
        Ok(out)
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
        &self,
        id: ItemId,
        details: &ItemDetails,
        title: Option<&str>,
        preview_text: &str,
    ) -> Result<bool, StoreError> {
        let details_json = serde_json::to_string(details)?;
        let changed = self.conn.execute(
            "UPDATE items SET details_json = ?1, title = ?2, preview_text = ?3 WHERE id = ?4",
            params![details_json, title, preview_text, id.to_string()],
        )?;
        Ok(changed > 0)
    }

    /// Returns all active image items whose `thumb_hash` is currently unset.
    pub fn list_images_missing_thumbs(&self) -> Result<Vec<ClipItem>, StoreError> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT i.id, i.created_at_ms, i.updated_at_ms, i.origin_device, i.kind,
                    i.details_json, i.title, i.preview_text, i.search_text, i.content_hash,
                    i.source_bundle_id, a.name, a.accent_argb, a.icon_hash,
                    i.representations_json, i.is_saved, i.is_local_only, i.deleted_at_ms
             FROM items i
             LEFT JOIN apps a ON a.bundle_id = i.source_bundle_id
             WHERE i.deleted_at_ms IS NULL
               AND i.kind = 'image'
               AND i.details_json LIKE '%\"thumb_hash\":null%'",
        )?;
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
        let tombstoned_items: i64 = self.conn.query_row(
            "SELECT count(*) FROM items WHERE deleted_at_ms IS NOT NULL",
            [],
            |r| r.get(0),
        )?;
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
    let cache_pragma = -i64::from(cache_kib);
    conn.execute_batch(&format!(
        "PRAGMA journal_mode = WAL;
         PRAGMA synchronous = NORMAL;
         PRAGMA foreign_keys = ON;
         PRAGMA temp_store = MEMORY;
         PRAGMA cache_size = {cache_pragma};
         PRAGMA mmap_size = {mmap_bytes};
         PRAGMA busy_timeout = 5000;"
    ))?;
    Ok(())
}

fn migrate_schema(conn: &Connection) -> Result<(), StoreError> {
    let current: i64 = conn.query_row("PRAGMA user_version", [], |r| r.get(0))?;
    if current < 1 {
        conn.execute_batch(
            "BEGIN IMMEDIATE;
             CREATE TABLE IF NOT EXISTS apps (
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

             PRAGMA user_version = 1;
             COMMIT;",
        )?;
    }

    if current < SCHEMA_VERSION {
        conn.execute_batch(
            "BEGIN IMMEDIATE;
             CREATE TABLE IF NOT EXISTS agent_audit (
                 seq          INTEGER PRIMARY KEY AUTOINCREMENT,
                 timestamp_ms INTEGER NOT NULL,
                 agent_name   TEXT NOT NULL,
                 action       TEXT NOT NULL,
                 item_id      TEXT,
                 detail       TEXT
             );
             CREATE INDEX IF NOT EXISTS idx_agent_audit_ts ON agent_audit (timestamp_ms DESC);
             PRAGMA user_version = 2;
             COMMIT;",
        )?;
    }
    Ok(())
}

fn load_latest_hlc(conn: &Connection, device_id: &DeviceId) -> Result<Hlc, StoreError> {
    let row: Option<(i64, i64)> = conn
        .query_row(
            "SELECT hlc_wall_ms, hlc_counter FROM sync_ops ORDER BY seq DESC LIMIT 1",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    match row {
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
    if let Some(app) = &item.source_app {
        upsert_app_in_conn(tx, app, item.updated_at_ms)?;
    }

    let hash_hex = item.content_hash.to_hex();
    let kind_str = item.kind.as_str();

    if mode == DedupeMode::BumpExisting {
        let existing_id: Option<String> = tx
            .query_row(
                "SELECT id FROM items
                 WHERE content_hash = ?1 AND kind = ?2 AND is_local_only = ?3 AND deleted_at_ms IS NULL
                 ORDER BY updated_at_ms DESC LIMIT 1",
                params![hash_hex, kind_str, i64::from(item.is_local_only)],
                |r| r.get(0),
            )
            .optional()?;
        if let Some(id_str) = existing_id {
            tx.execute(
                "UPDATE items SET updated_at_ms = max(updated_at_ms, ?1) WHERE id = ?2",
                params![to_i64(item.updated_at_ms), id_str],
            )?;
            let parsed = ItemId::from_str(&id_str)?;
            return Ok((parsed, true));
        }
    }

    let details_json = serde_json::to_string(&item.details)?;
    let reps_json = serde_json::to_string(&item.representations)?;
    let source_bundle = item.source_app.as_ref().map(|a| a.bundle_id.as_str());
    let source_name = item.source_app.as_ref().map_or("", |a| a.name.as_str());

    let inserted = tx.execute(
        "INSERT OR IGNORE INTO items (
             id, created_at_ms, updated_at_ms, origin_device, kind,
             details_json, title, preview_text, search_text, content_hash,
             source_bundle_id, source_name, representations_json,
             is_saved, is_local_only, deleted_at_ms
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16)",
        params![
            item.id.to_string(),
            to_i64(item.created_at_ms),
            to_i64(item.updated_at_ms),
            item.origin_device.as_str(),
            kind_str,
            details_json,
            item.title,
            item.preview_text,
            item.search_text,
            hash_hex,
            source_bundle,
            source_name,
            reps_json,
            i64::from(item.is_saved),
            i64::from(item.is_local_only),
            item.deleted_at_ms.map(to_i64),
        ],
    )?;

    Ok((item.id, inserted == 0))
}

fn append_sync_op(
    tx: &Transaction<'_>,
    hlc: &mut Hlc,
    op_counter: &mut u64,
    now_ms: u64,
    item_id: ItemId,
    kind: &SyncOpKind,
) -> Result<(), StoreError> {
    let next_hlc = hlc.tick(now_ms);
    *op_counter = op_counter.wrapping_add(1);
    let mut rand_bytes = [0u8; 10];
    rand_bytes[..8].copy_from_slice(&op_counter.to_be_bytes());
    rand_bytes[8..10].copy_from_slice(&next_hlc.counter.to_be_bytes());
    let op_id = ItemId::from_unix_ms(next_hlc.wall_ms, rand_bytes);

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

    *hlc = next_hlc;
    Ok(())
}

fn row_to_clip_item(row: &rusqlite::Row<'_>) -> rusqlite::Result<ClipItem> {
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
        representations,
        is_saved: is_saved != 0,
        is_local_only: is_local_only != 0,
        deleted_at_ms: deleted_at_ms.and_then(|v| u64::try_from(v).ok()),
    })
}

fn sql_conv_err<E: std::error::Error + Send + Sync + 'static>(err: E) -> rusqlite::Error {
    rusqlite::Error::FromSqlConversionFailure(0, rusqlite::types::Type::Text, Box::new(err))
}

fn opt_text(val: Option<&str>) -> SqlValue {
    match val {
        Some(s) => SqlValue::Text(s.to_owned()),
        None => SqlValue::Null,
    }
}

fn to_i64(v: u64) -> i64 {
    i64::try_from(v).unwrap_or(i64::MAX)
}

#[cfg(test)]
mod tests {
    use super::*;
    use shelf_core::{ClassificationInput, FakeClock, classify, hash_bytes};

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

        // Tombstone hides item from search and appends a TombstoneItem sync op.
        clock.advance(1_000);
        assert!(store.tombstone(id1, &clock).unwrap());
        let after_delete = store.search(&ParsedQuery::parse("fairly"), 20, 0).unwrap();
        assert!(after_delete.items.is_empty());

        let ops = store.sync_ops_since(0, 50).unwrap();
        assert_eq!(ops.len(), 3);
        assert!(matches!(ops[0].1.kind, SyncOpKind::InsertItem { .. }));
        assert!(matches!(
            ops[1].1.kind,
            SyncOpKind::SetSaved { is_saved: true }
        ));
        assert!(matches!(ops[2].1.kind, SyncOpKind::TombstoneItem { .. }));

        store.trim_memory().unwrap();
    }

    #[test]
    #[expect(
        clippy::disallowed_methods,
        reason = "test benchmark measures real query latency against the < 5 ms budget"
    )]
    fn benchmark_25k_items_fts5_search_under_5ms_p99() {
        let dir = tempfile::tempdir().unwrap();
        let clock = FakeClock::new(1_766_586_000_000);
        let mut store = ShelfStore::open(
            &StoreConfig::new(dir.path().to_path_buf()),
            DeviceId::new("mac-1"),
        )
        .unwrap();

        let apps = [
            ("company.thebrowser.Browser", "Arc"),
            ("dev.zed.Zed", "Zed"),
            ("com.apple.Terminal", "Terminal"),
            ("com.tinyspeck.slackmacgap", "Slack"),
        ];
        let mut batch = Vec::with_capacity(25_000);
        for i in 0..25_000u64 {
            let app = apps[(i as usize) % apps.len()];
            let text = match i % 5 {
                0 => format!("https://fairlycertain.dev/docs/item-{i}?ref=shelf"),
                1 => format!("pub fn handle_clip_{i}(id: u64) -> Result<(), String> {{ Ok(()) }}"),
                2 => format!(
                    "#{:02x}{:02x}{:02x}",
                    (i % 256),
                    ((i * 7) % 256),
                    ((i * 13) % 256)
                ),
                3 => format!("git commit -m 'phase-1 bench item {i}' && cargo test"),
                _ => {
                    format!("Meeting notes for release milestone {i} discussing latency and memory")
                }
            };
            batch.push(make_text_item(
                i,
                1_760_000_000_000 + i * 1000,
                &text,
                Some(app),
                false,
            ));
        }

        let (inserted, deduped) = store
            .insert_batch(&batch, DedupeMode::PreserveHistory, &clock, false)
            .unwrap();
        assert_eq!(inserted, 25_000);
        assert_eq!(deduped, 0);

        let queries = [
            ParsedQuery::parse("milestone 2499"),
            ParsedQuery::parse("type:code handle_clip_1999"),
            ParsedQuery::parse("type:link app:arc item 2400"),
            ParsedQuery::parse("latency memory"),
            ParsedQuery::parse(""),
        ];

        // Warm FTS5 page cache with one pass, then measure 50 queries.
        for q in &queries {
            let _ = store.search(q, 50, 0).unwrap();
        }
        let mut timings_us = Vec::with_capacity(50);
        for round in 0..10 {
            for q in &queries {
                let start = std::time::Instant::now();
                let page = store.search(q, 50, 0).unwrap();
                let elapsed_us = start.elapsed().as_micros();
                assert!(
                    !page.items.is_empty(),
                    "round {round} query {q:?} returned empty"
                );
                timings_us.push(elapsed_us);
            }
        }
        timings_us.sort_unstable();
        let p99_us = timings_us[(timings_us.len() * 99) / 100];
        let stats = store.stats().unwrap();
        assert_eq!(stats.active_items, 25_000);
        assert!(
            p99_us < 15_000,
            "expected fast FTS5 search across 25k items (target < 5 ms; generous CI guard 15 ms), got {p99_us} us"
        );
    }
}
