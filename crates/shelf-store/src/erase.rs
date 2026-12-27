//! Hiding, restoring and erasing clips.
//!
//! Hiding is instant and can be undone. Erasing leaves an ID and nothing else: the row, its index
//! entries, its journal entries and every file no other clip needs are gone. The database half
//! commits first together with a list of the files to remove, so a crash in between finishes the job
//! later instead of forgetting it.

use std::fmt;
use std::fs;
use std::io::{self, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
use std::str::FromStr;
use std::time::Duration;

use rusqlite::{Connection, OptionalExtension, Transaction, TransactionBehavior, params};
use serde::{Deserialize, Serialize};
use shelf_core::Clock;
use shelf_protocol::{ContentHash, ItemId, SyncOpKind};

use crate::StoreError;
use crate::blobs::BlobStore;
use crate::db::{ShelfStore, append_sync_op, lossy_text, to_i64};
use crate::schema::{ROLE_BLOB, ROLE_THUMB, is_rewrite_ahead, take_in_left_behind};
use crate::site_icons::forget_site;

/// Settings key storing the local history retention policy.
pub const SETTING_HISTORY_RETENTION: &str = "history_retention";

const DAY_MS: u64 = 86_400_000;

/// How long unsaved clips are kept locally before background retention pruning removes them.
///
/// Saved (starred) clips are always exempt, and retention pruning never emits sync tombstones so
/// paired machines keep their own longer archives.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum HistoryRetention {
    /// Keep unsaved clips for 7 days.
    Week,
    /// Keep unsaved clips for 30 days.
    Month,
    /// Keep unsaved clips for 180 days.
    SixMonths,
    /// Keep unsaved clips for 365 days.
    Year,
    /// Keep unsaved clips indefinitely.
    #[default]
    Forever,
}

impl HistoryRetention {
    /// All supported retention options in shortest-to-longest order.
    pub const ALL: [Self; 5] = [
        Self::Week,
        Self::Month,
        Self::SixMonths,
        Self::Year,
        Self::Forever,
    ];

    /// Stable setting value persisted under [`SETTING_HISTORY_RETENTION`].
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Week => "1w",
            Self::Month => "1m",
            Self::SixMonths => "6m",
            Self::Year => "1y",
            Self::Forever => "forever",
        }
    }

    /// Parses a stored retention string (case-insensitive, trimmed), falling back to
    /// [`Self::Forever`] for unknown values.
    #[must_use]
    pub fn from_setting(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "1w" => Self::Week,
            "1m" => Self::Month,
            "6m" => Self::SixMonths,
            "1y" => Self::Year,
            _ => Self::Forever,
        }
    }

    /// Human-readable label for UI pickers.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Week => "1 week",
            Self::Month => "1 month",
            Self::SixMonths => "6 months",
            Self::Year => "1 year",
            Self::Forever => "Forever",
        }
    }

    /// Maximum age in milliseconds for unsaved clips, or `None` for [`Self::Forever`].
    #[must_use]
    pub const fn max_age_ms(self) -> Option<u64> {
        match self {
            Self::Week => Some(7 * DAY_MS),
            Self::Month => Some(30 * DAY_MS),
            Self::SixMonths => Some(180 * DAY_MS),
            Self::Year => Some(365 * DAY_MS),
            Self::Forever => None,
        }
    }

    /// Timestamp cutoff strictly older than which unsaved clips expire, or `None` for
    /// [`Self::Forever`].
    #[must_use]
    pub const fn cutoff_ms(self, now_ms: u64) -> Option<u64> {
        match self.max_age_ms() {
            Some(age) => Some(now_ms.saturating_sub(age)),
            None => None,
        }
    }
}

/// Held by whoever is rewriting the history file.
pub(crate) const REWRITE_LOCK: &str = "rewrite.lock";
/// How long emptying the write-ahead log waits for other connections to finish reading.
const READERS_WAIT: Duration = Duration::from_secs(1);

impl ShelfStore {
    /// Hides an item at once while keeping everything needed to bring it back with
    /// [`Self::restore_item`]. Nothing is sent to other devices until [`Self::erase_item`].
    pub fn hide_item(&mut self, id: ItemId, clock: &dyn Clock) -> Result<bool, StoreError> {
        let changed = self.conn.execute(
            "UPDATE items SET deleted_at_ms = ?1 WHERE id = ?2 AND deleted_at_ms IS NULL",
            params![to_i64(clock.now_unix_ms()), id.to_string()],
        )?;
        if changed > 0 {
            drop(self.sync_cached_settings());
            if self.mirror_latest_dir.is_some() {
                self.mirror_unlink_items(&[id]);
            }
        }
        Ok(changed > 0)
    }

    /// Brings back an item hidden by [`Self::hide_item`] and not yet erased.
    ///
    /// Sync may have gone past the item's news while it was hidden, so they take their turn again,
    /// unchanged. A device that already has them makes nothing of it.
    pub fn restore_item(&mut self, id: ItemId) -> Result<bool, StoreError> {
        let id_str = id.to_string();
        let tx = self.conn.transaction()?;
        let changed = tx.execute(
            "UPDATE items SET deleted_at_ms = NULL WHERE id = ?1 AND deleted_at_ms IS NOT NULL",
            params![id_str],
        )?;
        if changed > 0 {
            // Replacing a row gives it the next number in the journal.
            tx.execute(
                "INSERT OR REPLACE INTO sync_ops (op_id, hlc_wall_ms, hlc_counter, hlc_device,
                     item_id, op_kind, payload_json, created_at_ms)
                 SELECT op_id, hlc_wall_ms, hlc_counter, hlc_device,
                     item_id, op_kind, payload_json, created_at_ms
                 FROM sync_ops WHERE item_id = ?1 ORDER BY seq",
                params![id_str],
            )?;
        }
        tx.commit()?;
        if changed > 0 {
            drop(self.sync_cached_settings());
            if self.mirror_latest_dir.is_some()
                && let Ok(Some(item)) = self.get_item(id)
            {
                self.mirror_item_best_effort(&item);
            }
        }
        Ok(changed > 0)
    }

    /// Removes an item for good, hidden or not, and records the deletion for other devices.
    /// [`EraseReport::erased`] is `0` when there is no such item. An error means nothing was erased.
    pub fn erase_item(&mut self, id: ItemId, clock: &dyn Clock) -> Result<EraseReport, StoreError> {
        self.erase_items(&[id], clock)
    }

    /// Erases every item hidden at or before `cutoff_ms`, and finishes any erase that was cut
    /// short. Call it when the app starts, for clips whose undo window ended with the app closed,
    /// and on a timer after that, sooner when [`EraseReport::unfinished`] says something is left.
    pub fn erase_hidden_older_than(
        &mut self,
        cutoff_ms: u64,
        clock: &dyn Clock,
    ) -> Result<EraseReport, StoreError> {
        let ids: Vec<String> = self
            .conn
            .prepare_cached(
                "SELECT id FROM items INDEXED BY idx_items_hidden WHERE deleted_at_ms <= ?1",
            )?
            .query_map(params![to_i64(cutoff_ms)], |r| lossy_text(r, 0))?
            .collect::<Result<_, _>>()?;
        let ids: Vec<ItemId> = ids.iter().filter_map(|id| id.parse().ok()).collect();
        self.erase_items(&ids, clock)
    }

    /// When the item that has been hidden longest was hidden.
    pub fn oldest_hidden_ms(&self) -> Result<Option<u64>, StoreError> {
        let oldest: Option<i64> = self
            .conn
            .prepare_cached(
                "SELECT min(deleted_at_ms) FROM items INDEXED BY idx_items_hidden
                 WHERE deleted_at_ms IS NOT NULL",
            )?
            .query_row([], |r| r.get(0))?;
        Ok(oldest.map(|ms| u64::try_from(ms).unwrap_or(0)))
    }

    /// Erases those of `ids` that were hidden at or before `cutoff_ms`, and no other hidden item.
    pub fn erase_hidden_of(
        &mut self,
        ids: &[ItemId],
        cutoff_ms: u64,
        clock: &dyn Clock,
    ) -> Result<EraseReport, StoreError> {
        let mut is_due = self.conn.prepare_cached(
            "SELECT EXISTS(SELECT 1 FROM items WHERE id = ?1 AND deleted_at_ms <= ?2)",
        )?;
        let mut due = Vec::new();
        for id in ids {
            if is_due.query_row(params![id.to_string(), to_i64(cutoff_ms)], |r| r.get(0))? {
                due.push(*id);
            }
        }
        drop(is_due);
        self.erase_items(&due, clock)
    }

    fn erase_items(
        &mut self,
        ids: &[ItemId],
        clock: &dyn Clock,
    ) -> Result<EraseReport, StoreError> {
        let mut erased = 0;
        if !ids.is_empty() {
            drop(self.sync_cached_settings());
            let now = clock.now_unix_ms();
            let tx = self.begin_erase()?;
            let mut mirror_erased = Vec::new();
            for id in ids {
                let Some(row) = erase_in_tx(&tx, *id, now)? else {
                    continue;
                };
                erased += 1;
                mirror_erased.push(*id);
                if !row.is_local_only && !row.others_were_told {
                    let op = SyncOpKind::TombstoneItem { deleted_at_ms: now };
                    append_sync_op(&tx, &self.device_id, now, *id, op)?;
                }
            }
            tx.commit()?;
            if !mirror_erased.is_empty() {
                self.mirror_unlink_items(&mirror_erased);
            }
        }
        Ok(EraseReport {
            erased,
            unfinished: self.finish_erasing(),
        })
    }

    /// Loads the local [`HistoryRetention`] policy from `settings`, defaulting to
    /// [`HistoryRetention::Forever`].
    pub fn load_history_retention(&self) -> Result<HistoryRetention, StoreError> {
        Ok(self
            .get_setting::<String>(SETTING_HISTORY_RETENTION)?
            .map(|raw| HistoryRetention::from_setting(&raw))
            .unwrap_or_default())
    }

    /// Persists the local [`HistoryRetention`] policy into `settings`.
    pub fn save_history_retention(&self, retention: HistoryRetention) -> Result<(), StoreError> {
        self.set_setting(SETTING_HISTORY_RETENTION, &retention.as_str())
    }

    /// Counts active unsaved clips strictly older than `cutoff_ms`.
    pub fn count_expired_for_retention(&self, cutoff_ms: u64) -> Result<u64, StoreError> {
        let count: i64 = self
            .conn
            .prepare_cached(
                "SELECT count(*) FROM items
                 WHERE deleted_at_ms IS NULL AND is_saved = 0 AND updated_at_ms < ?1",
            )?
            .query_row(params![to_i64(cutoff_ms)], |r| r.get(0))?;
        Ok(u64::try_from(count).unwrap_or(0))
    }

    /// Locally erases up to `batch_limit.max(1)` oldest active unsaved clips strictly older than
    /// `cutoff_ms`, without recording `TombstoneItem` sync ops so paired devices keep their own
    /// longer archives.
    ///
    /// A local tombstone is still written so the pruned ID does not resurrect on this device.
    pub fn erase_expired_locally(
        &mut self,
        cutoff_ms: u64,
        batch_limit: usize,
        clock: &dyn Clock,
    ) -> Result<EraseReport, StoreError> {
        let limit = i64::try_from(batch_limit.max(1)).unwrap_or(i64::MAX);
        // Select candidates inside the IMMEDIATE write transaction so a concurrent connection
        // cannot star, hide, or refresh an item between selection and erase.
        let tx = self.begin_erase()?;
        let raw_ids: Vec<String> = tx
            .prepare_cached(
                "SELECT id FROM items
                 WHERE deleted_at_ms IS NULL AND is_saved = 0 AND updated_at_ms < ?1
                 ORDER BY updated_at_ms ASC
                 LIMIT ?2",
            )?
            .query_map(params![to_i64(cutoff_ms), limit], |r| lossy_text(r, 0))?
            .collect::<Result<_, _>>()?;
        let mut ids = Vec::with_capacity(raw_ids.len());
        for raw_id in raw_ids {
            match ItemId::from_str(&raw_id) {
                Ok(id) => ids.push(id),
                Err(err) => {
                    drop(writeln!(
                        io::stderr().lock(),
                        "shelf-store: skipping malformed item id '{raw_id}' during local retention erase: {err}"
                    ));
                }
            }
        }
        if ids.is_empty() {
            drop(tx);
            return Ok(EraseReport {
                erased: 0,
                unfinished: self.finish_erasing(),
            });
        }
        let now = clock.now_unix_ms();
        let mut erased = 0;
        let mut mirror_erased = Vec::new();
        for id in ids {
            if erase_in_tx(&tx, id, now)?.is_some() {
                erased += 1;
                mirror_erased.push(id);
            }
        }
        tx.commit()?;
        if !mirror_erased.is_empty() {
            self.mirror_unlink_items(&mirror_erased);
        }
        Ok(EraseReport {
            erased,
            unfinished: self.finish_erasing(),
        })
    }

    /// Starts a transaction that may remove clips or files. An older Shelf that is still running adds
    /// clips without saying which files they need, so that is found out first.
    pub(crate) fn begin_erase(&self) -> Result<Transaction<'_>, StoreError> {
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        take_in_left_behind(&tx, &self.blobs)?;
        Ok(tx)
    }

    /// Removes the files of erased clips and the old database pages that held their text. Whatever
    /// could not be removed stays queued for the next call.
    pub(crate) fn finish_erasing(&mut self) -> Option<Unfinished> {
        self.work_through_queue()
            .unwrap_or_else(|err| Some(err.into()))
    }

    fn work_through_queue(&mut self) -> Result<Option<Unfinished>, StoreError> {
        let mut queue: Vec<(String, String)> = self
            .conn
            .prepare_cached("SELECT kind, target FROM pending_erase")?
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<Result<_, _>>()?;
        if queue.is_empty() {
            return Ok(None);
        }

        // Capture writes its files and its row under this same lock, so a file cannot be removed
        // just as a new clip starts to need it.
        let tx = self.begin_erase()?;
        let mut stuck = self
            .blobs
            .clear_unfinished(&tx)
            .map_err(Unfinished::from)
            .err();
        for (kind, target) in &queue {
            let removed = match kind.as_str() {
                "blob" => remove_unneeded(&tx, &self.blobs, target, ROLE_BLOB),
                "thumb" => remove_unneeded(&tx, &self.blobs, target, ROLE_THUMB),
                "files" => {
                    let root = self.db_path.parent().unwrap_or_else(|| Path::new("."));
                    remove_named_after(root, target).map_err(StoreError::from)
                }
                _ => continue,
            };
            match removed {
                Ok(()) => forget(&tx, kind, target)?,
                // One file that cannot go must not keep the rest.
                Err(err) => stuck = Some(err.into()),
            }
        }
        if queue.iter().any(|(kind, _)| kind == "pages") && index_has_lost_words(&tx)? {
            tx.execute(
                "INSERT OR IGNORE INTO pending_erase
                 SELECT 'index', target FROM pending_erase WHERE kind = 'pages'",
                [],
            )?;
        }
        tx.commit()?;

        // The rewrite of the whole file after an upgrade, or of the index now and then. The log is
        // emptied whether or not this works.
        if is_rewrite_ahead(&self.conn)? {
            match self.rewrite_file() {
                // Only the log is left to empty.
                Ok(done) => queue.extend(done.into_iter().map(|(_, t)| ("pages".to_owned(), t))),
                Err(err) => stuck = Some(err.into()),
            }
        }
        // The write-ahead log still holds the pages as they were before the erase.
        if !self.empty_the_log()? {
            // Another connection is still reading them.
            return Ok(Some(stuck.unwrap_or(Unfinished::InUse)));
        }
        // Only what was queued before the log was emptied. Another process may have erased since.
        for (kind, target) in &queue {
            if kind == "pages" {
                forget(&self.conn, kind, target)?;
            }
        }
        Ok(stuck)
    }

    /// Rewrites the index, and the whole file if that was asked for, unless another process has done
    /// so since the queue was read. Returns the requests this answers. SQLite would let several wait
    /// their turn to do it again, each holding up every copy for seconds, so this takes a lock. It is
    /// on a file of its own, because the app holds the folder's for as long as it runs. It goes with
    /// the process, however that ends.
    #[expect(
        clippy::disallowed_methods,
        reason = "home(files): an empty file that is only ever locked"
    )]
    pub(crate) fn rewrite_file(&self) -> Result<Vec<(String, String)>, StoreError> {
        let turn = fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .open(self.db_path.with_file_name(REWRITE_LOCK))?;
        match turn.try_lock() {
            Ok(()) => {}
            Err(fs::TryLockError::WouldBlock) => return Err(StoreError::Busy),
            Err(fs::TryLockError::Error(err)) => return Err(err.into()),
        }
        let asked: Vec<(String, String)> = self
            .conn
            .prepare_cached(
                "SELECT kind, target FROM pending_erase WHERE kind IN ('vacuum', 'index')",
            )?
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<Result<_, _>>()?;
        if !asked.is_empty() {
            self.conn
                .execute_batch("INSERT INTO items_fts(items_fts) VALUES ('rebuild')")?;
        }
        if asked.iter().any(|(kind, _)| kind == "vacuum") {
            self.conn.execute_batch("VACUUM")?;
        }
        // One made since is for a clip erased since, whose words this may have copied.
        for (kind, target) in &asked {
            self.conn.execute(
                "UPDATE OR REPLACE pending_erase SET kind = 'pages'
                 WHERE kind = ?1 AND target = ?2",
                params![kind, target],
            )?;
        }
        Ok(asked)
    }

    /// Returns `false` when another connection was still reading. SQLite holds every writer up while
    /// it waits for readers, so it does not wait for long however patient this connection is.
    fn empty_the_log(&self) -> Result<bool, StoreError> {
        let patience: u64 = self
            .conn
            .query_row("PRAGMA busy_timeout", [], |r| r.get(0))?;
        self.conn.busy_timeout(READERS_WAIT)?;
        let in_use = self
            .conn
            .query_row("PRAGMA main.wal_checkpoint(TRUNCATE)", [], |r| {
                r.get::<_, bool>(0)
            });
        self.conn.busy_timeout(Duration::from_millis(patience))?;
        Ok(!in_use?)
    }

    /// Runs `write` only while the clip is live, and keeps it from being erased until `write`
    /// returns. Use it to put a copy of a clip in Shelf's folder under a name starting with its ID:
    /// an erase then either comes first, and nothing is written, or finds the copy and removes it.
    pub fn while_kept<T>(
        &self,
        id: ItemId,
        write: impl FnOnce() -> T,
    ) -> Result<Option<T>, StoreError> {
        let _lock = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        let live: bool = self
            .conn
            .prepare_cached(
                "SELECT EXISTS(SELECT 1 FROM items WHERE id = ?1 AND deleted_at_ms IS NULL)",
            )?
            .query_row(params![id.to_string()], |r| r.get(0))?;
        Ok(live.then(write))
    }
}

/// What an erase did.
#[must_use = "`unfinished` says whether the content is really gone"]
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct EraseReport {
    /// Clips erased. They are gone from every list and search, and other devices will be told.
    pub erased: u64,
    /// Why traces of erased clips, from this call or an earlier one, are still on disk. They stay
    /// queued: call [`ShelfStore::erase_hidden_older_than`] again until this is `None`.
    pub unfinished: Option<Unfinished>,
}

/// Why an erase has not finished cleaning up.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Unfinished {
    /// Another Shelf process was using the history. Trying again in a moment is enough.
    InUse,
    /// The disk refused, with a reason fit to show a person.
    Failed(String),
}

impl From<StoreError> for Unfinished {
    fn from(err: StoreError) -> Self {
        match err {
            StoreError::Busy => Self::InUse,
            err => Self::Failed(err.to_string()),
        }
    }
}

impl fmt::Display for Unfinished {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InUse => f.write_str("another Shelf process is using the history"),
            Self::Failed(reason) => f.write_str(reason),
        }
    }
}

/// Whether the index still holds a word, or the start of one, that no clip has any more.
///
/// FTS5 takes an erased clip's words out of its pages, but not out of `items_fts_idx`, which says
/// where each page starts: usually by the first letters of a word, now and then by all of it. Only
/// building the index again removes those.
fn index_has_lost_words(tx: &Transaction<'_>) -> Result<bool, StoreError> {
    tx.execute_batch(
        "CREATE VIRTUAL TABLE IF NOT EXISTS temp.index_words
             USING fts5vocab('main', 'items_fts', 'instance')",
    )?;
    let mut next_word = tx.prepare_cached(
        "SELECT CAST(term AS BLOB) FROM temp.index_words WHERE term >= CAST(?1 AS TEXT) LIMIT 1",
    )?;
    // The first byte says which index an entry is for: all words, or their first few letters.
    let starts: Vec<Vec<u8>> = tx
        .prepare_cached(
            "SELECT DISTINCT substr(term, 2) FROM items_fts_idx WHERE length(term) > 1 ORDER BY 1",
        )?
        .query_map([], |r| r.get(0))?
        .collect::<Result<_, _>>()?;
    let mut word: Vec<u8> = Vec::new();
    for start in starts {
        // In this order, one word often answers for several.
        if !word.starts_with(&start) {
            let next = next_word.query_row(params![start], |r| r.get(0));
            word = next.optional()?.unwrap_or_default();
            if !word.starts_with(&start) {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

fn forget(conn: &Connection, kind: &str, target: &str) -> Result<(), StoreError> {
    conn.prepare_cached("DELETE FROM pending_erase WHERE kind = ?1 AND target = ?2")?
        .execute(params![kind, target])?;
    Ok(())
}

fn remove_unneeded(
    tx: &Transaction<'_>,
    blobs: &BlobStore,
    hash: &str,
    role: i64,
) -> Result<(), StoreError> {
    let hash = ContentHash::from_str(hash)?;
    if !is_referenced(tx, hash, role)? {
        if role == ROLE_BLOB {
            tx.prepare_cached("DELETE FROM inline_blobs WHERE hash = ?1")?
                .execute(params![hash.0])?;
        }
        gone(fs::remove_file(if role == ROLE_BLOB {
            blobs.blob_path(hash)
        } else {
            blobs.thumb_path(hash)
        }))?;
    }
    Ok(())
}

/// What [`erase_in_tx`] removed.
pub(crate) struct ErasedRow {
    is_local_only: bool,
    /// A deletion for this item is already in the journal.
    others_were_told: bool,
}

/// Replaces an item with its ID in `tombstones` and queues its files for removal. Returns `None`
/// when there is no such item. Follow the commit with [`ShelfStore::finish_erasing`].
pub(crate) fn erase_in_tx(
    tx: &Transaction<'_>,
    id: ItemId,
    now_ms: u64,
) -> Result<Option<ErasedRow>, StoreError> {
    let id_str = id.to_string();
    let row: Option<(i64, bool, Option<String>)> = tx
        .prepare_cached("SELECT seq, is_local_only, site FROM items WHERE id = ?1")?
        .query_row(params![id_str], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
        .optional()?;
    let Some((seq, is_local_only, site)) = row else {
        return Ok(None);
    };

    tx.prepare_cached(
        "INSERT OR IGNORE INTO pending_erase
         SELECT CASE role WHEN 0 THEN 'blob' ELSE 'thumb' END, lower(hex(hash))
         FROM blob_refs WHERE item_seq = ?1",
    )?
    .execute(params![seq])?;
    tx.prepare_cached("INSERT OR IGNORE INTO pending_erase VALUES ('files', ?1), ('pages', ?1)")?
        .execute(params![id_str])?;
    tx.prepare_cached("DELETE FROM blob_refs WHERE item_seq = ?1")?
        .execute(params![seq])?;
    tx.prepare_cached("DELETE FROM item_context WHERE item_seq = ?1")?
        .execute(params![seq])?;
    tx.prepare_cached("DELETE FROM item_ocr WHERE item_seq = ?1 OR item_id = ?2")?
        .execute(params![seq, id_str])?;
    tx.prepare_cached("DELETE FROM item_vectors WHERE item_seq = ?1 OR item_id = ?2")?
        .execute(params![seq, id_str])?;
    tx.prepare_cached("DELETE FROM item_occurrences WHERE item_id = ?1")?
        .execute(params![id_str])?;
    tx.prepare_cached("DELETE FROM clip_events WHERE item_id = ?1")?
        .execute(params![id_str])?;
    tx.prepare_cached("DELETE FROM handoff_offers WHERE item_id = ?1")?
        .execute(params![id_str])?;
    tx.prepare_cached("DELETE FROM inbox_idempotency WHERE item_id = ?1")?
        .execute(params![id_str])?;
    tx.prepare_cached("DELETE FROM inbox_trigger_idempotency WHERE item_id = ?1")?
        .execute(params![id_str])?;
    tx.prepare_cached(
        "DELETE FROM clip_events WHERE kind = 'before_image' AND json_extract(detail, '$.before_item_id') = ?1",
    )?
    .execute(params![id_str])?;
    tx.prepare_cached("DELETE FROM items WHERE seq = ?1")?
        .execute(params![seq])?;
    if let Some(site) = site {
        forget_site(tx, &site)?;
    }
    tx.prepare_cached("DELETE FROM sync_ops WHERE item_id = ?1 AND op_kind <> 'tombstone_item'")?
        .execute(params![id_str])?;
    tx.prepare_cached("DELETE FROM item_sync_state WHERE item_id = ?1")?
        .execute(params![id_str])?;
    tx.prepare_cached("UPDATE agent_audit SET detail = NULL WHERE item_id = ?1")?
        .execute(params![id_str])?;
    remember_tombstone(tx, &id_str, now_ms)?;

    let others_were_told = tx
        .prepare_cached("SELECT EXISTS(SELECT 1 FROM sync_ops WHERE item_id = ?1)")?
        .query_row(params![id_str], |r| r.get(0))?;
    Ok(Some(ErasedRow {
        is_local_only,
        others_were_told,
    }))
}

pub(crate) fn remember_tombstone(
    conn: &Connection,
    id: &str,
    erased_at_ms: u64,
) -> Result<(), StoreError> {
    conn.prepare_cached(
        "INSERT OR IGNORE INTO tombstones (item_id, erased_at_ms) VALUES (?1, ?2)",
    )?
    .execute(params![id, to_i64(erased_at_ms)])?;
    Ok(())
}

/// Whether this ID was erased, here or on another device. Such an ID never comes back.
pub(crate) fn is_erased(conn: &Connection, id: &str) -> Result<bool, StoreError> {
    Ok(conn
        .prepare_cached("SELECT EXISTS(SELECT 1 FROM tombstones WHERE item_id = ?1)")?
        .query_row(params![id], |r| r.get(0))?)
}

/// Whether a clip, or an app's or a site's icon, still needs this file.
pub(crate) fn is_referenced(
    conn: &Connection,
    hash: ContentHash,
    role: i64,
) -> Result<bool, StoreError> {
    Ok(conn
        .prepare_cached(
            "SELECT EXISTS(SELECT 1 FROM blob_refs WHERE hash = ?1 AND role = ?2)
                 OR (?2 = 1 AND (EXISTS(SELECT 1 FROM apps WHERE icon_hash = ?3)
                     OR EXISTS(SELECT 1 FROM site_icons WHERE icon_hash = ?3)))",
        )?
        .query_row(params![hash.0, role, hash.to_hex()], |r| r.get(0))?)
}

/// Removes the copies named after an item: files fetched for it in `files/<id>/`, downloads cut
/// short as `partial/<id>.*`, and what was handed to an agent as `exports/<id>*`.
fn remove_named_after(root: &Path, id: &str) -> io::Result<()> {
    gone(fs::remove_dir_all(root.join("files").join(id)))?;
    for folder in ["partial", "exports"] {
        let entries = match fs::read_dir(root.join(folder)) {
            Ok(entries) => entries,
            Err(err) if err.kind() == io::ErrorKind::NotFound => continue,
            Err(err) => return Err(err),
        };
        for entry in entries {
            let entry = entry?;
            if entry.file_name().to_string_lossy().starts_with(id) {
                gone(fs::remove_file(entry.path()))?;
            }
        }
    }
    Ok(())
}

/// Treats a file that is already missing as removed.
fn gone(result: io::Result<()>) -> io::Result<()> {
    match result {
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
        other => other,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tests::{capture, files_containing, open, png, rep, text, try_capture};
    use crate::{IngestOptions, IngestOutcome, embed_input_for_item, embed_text_hash};
    use shelf_core::FakeClock;

    #[test]
    fn retention_parsing_and_cutoffs() {
        assert_eq!(HistoryRetention::default(), HistoryRetention::Forever);
        assert_eq!(HistoryRetention::ALL.len(), 5);

        let expected = [
            (HistoryRetention::Week, "1w", "1 week", Some(7 * DAY_MS)),
            (HistoryRetention::Month, "1m", "1 month", Some(30 * DAY_MS)),
            (
                HistoryRetention::SixMonths,
                "6m",
                "6 months",
                Some(180 * DAY_MS),
            ),
            (HistoryRetention::Year, "1y", "1 year", Some(365 * DAY_MS)),
            (HistoryRetention::Forever, "forever", "Forever", None),
        ];
        let now = 2_000_000_000_000;
        for (variant, raw, label, max_age) in expected {
            assert_eq!(variant.as_str(), raw);
            assert_eq!(variant.label(), label);
            assert_eq!(variant.max_age_ms(), max_age);
            assert_eq!(HistoryRetention::from_setting(raw), variant);
            assert_eq!(
                HistoryRetention::from_setting(&format!("  {} \n", raw.to_ascii_uppercase())),
                variant
            );
            assert_eq!(variant.cutoff_ms(now), max_age.map(|age| now - age));
        }

        // Unknown values fall back safely to Forever.
        assert_eq!(
            HistoryRetention::from_setting("bogus"),
            HistoryRetention::Forever
        );
        assert_eq!(
            HistoryRetention::from_setting(""),
            HistoryRetention::Forever
        );
        // Saturating subtraction prevents underflow on very small timestamps.
        assert_eq!(HistoryRetention::Week.cutoff_ms(10), Some(0));

        // Load/save round-trip and fallback when stored setting is invalid.
        let dir = tempfile::tempdir().unwrap();
        let store = open(dir.path(), "mac");
        assert_eq!(
            store.load_history_retention().unwrap(),
            HistoryRetention::Forever
        );
        store
            .save_history_retention(HistoryRetention::SixMonths)
            .unwrap();
        assert_eq!(
            store.load_history_retention().unwrap(),
            HistoryRetention::SixMonths
        );
        store
            .set_setting(SETTING_HISTORY_RETENTION, &"not-a-retention")
            .unwrap();
        assert_eq!(
            store.load_history_retention().unwrap(),
            HistoryRetention::Forever
        );
    }

    #[test]
    fn local_retention_erase_protects_saved_clips_emits_no_sync_tombstone_and_scrubs_canary() {
        const CANARY: &str = "retention-canary-obsidian-9482";
        const OCR_CANARY: &str = "retention-ocr-canary-cobalt-3317";

        let dir = tempfile::tempdir().unwrap();
        let mut store = open(dir.path(), "mac");
        let now = 1_766_586_000_000;
        let old_clock = FakeClock::new(now - 40 * DAY_MS);
        let saved_clock = FakeClock::new(now - 45 * DAY_MS);
        let recent_clock = FakeClock::new(now - 2 * DAY_MS);
        let cutoff = HistoryRetention::Month.cutoff_ms(now).unwrap();

        // Old unsaved image with canary in title, OCR text, and an attached vector.
        let picture = png(42);
        let old_unsaved = match try_capture(
            &mut store,
            &[vec![rep("public.png", &picture)]],
            None,
            &old_clock,
            &IngestOptions {
                title_override: Some(format!("secret {CANARY}")),
                ..Default::default()
            },
        )
        .unwrap()
        {
            IngestOutcome::Stored { item, .. } => *item,
            other => panic!("expected stored image, got {other:?}"),
        };
        let row_hash: String = store
            .conn
            .query_row(
                "SELECT content_hash FROM items WHERE id = ?1",
                params![old_unsaved.id.to_string()],
                |r| r.get(0),
            )
            .unwrap();
        assert!(
            store
                .set_item_ocr(
                    old_unsaved.id,
                    &row_hash,
                    "test-ocr",
                    "v1",
                    OCR_CANARY,
                    old_clock.now_unix_ms(),
                )
                .unwrap()
        );
        let (title, search_text): (Option<String>, String) = store
            .conn
            .query_row(
                "SELECT title, search_text FROM items WHERE id = ?1",
                params![old_unsaved.id.to_string()],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        let text_hash = embed_text_hash(&embed_input_for_item(title.as_deref(), &search_text));
        let vec_canary: Vec<u8> = (0..64u8)
            .map(|i| i.wrapping_mul(3).wrapping_add(17))
            .collect();
        assert!(
            store
                .set_item_vector(
                    old_unsaved.id,
                    &text_hash,
                    "test-embed",
                    "v1",
                    64,
                    1.0,
                    &vec_canary,
                    old_clock.now_unix_ms(),
                )
                .unwrap()
        );

        // Old saved clip (must be protected).
        let old_saved = capture(
            &mut store,
            &[vec![text("keep this old starred clip")]],
            None,
            &saved_clock,
        );
        assert!(
            store
                .set_saved(old_saved.id, true, &FakeClock::new(now - 44 * DAY_MS))
                .unwrap()
        );

        // Recent unsaved clip (must be kept).
        let recent = capture(
            &mut store,
            &[vec![text("keep this recent clip")]],
            None,
            &recent_clock,
        );

        assert_eq!(store.count_expired_for_retention(cutoff).unwrap(), 1);

        let report = store
            .erase_expired_locally(cutoff, 50, &FakeClock::new(now))
            .unwrap();
        assert_eq!(report.erased, 1);
        assert_eq!(report.unfinished, None);
        assert_eq!(store.count_expired_for_retention(cutoff).unwrap(), 0);

        assert_eq!(store.get_item(old_unsaved.id).unwrap(), None);
        assert!(store.get_item(old_saved.id).unwrap().is_some());
        assert!(store.get_item(recent.id).unwrap().is_some());

        // OCR and vector rows for the erased clip must be gone too.
        let ocr_left: i64 = store
            .conn
            .query_row(
                "SELECT count(*) FROM item_ocr WHERE item_id = ?1",
                params![old_unsaved.id.to_string()],
                |r| r.get(0),
            )
            .unwrap();
        let vec_left: i64 = store
            .conn
            .query_row(
                "SELECT count(*) FROM item_vectors WHERE item_id = ?1",
                params![old_unsaved.id.to_string()],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(ocr_left, 0);
        assert_eq!(vec_left, 0);

        // Local tombstone exists so it cannot resurrect, while NO sync TombstoneItem is emitted.
        assert!(is_erased(&store.conn, &old_unsaved.id.to_string()).unwrap());
        let tombstone_ops: i64 = store
            .conn
            .query_row(
                "SELECT count(*) FROM sync_ops WHERE op_kind = 'tombstone_item'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(tombstone_ops, 0);

        // Every file under the store directory must be free of canary text and vector bytes.
        let needles = vec![
            CANARY.as_bytes().to_vec(),
            OCR_CANARY.as_bytes().to_vec(),
            vec_canary,
        ];
        let hits = files_containing(dir.path(), &needles);
        assert!(hits.is_empty(), "canary still readable in {hits:?}");
    }

    #[test]
    fn local_retention_erase_respects_batch_limit() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = open(dir.path(), "mac");
        let now = 1_766_586_000_000;
        let cutoff = HistoryRetention::Week.cutoff_ms(now).unwrap();

        let mut inserted = Vec::new();
        for i in 0..5u64 {
            let clip_clock = FakeClock::new(now - (20 - i) * DAY_MS);
            let item = capture(
                &mut store,
                &[vec![text(&format!("expired batch clip {i}"))]],
                None,
                &clip_clock,
            );
            inserted.push(item.id);
        }
        assert_eq!(store.count_expired_for_retention(cutoff).unwrap(), 5);

        let report = store
            .erase_expired_locally(cutoff, 2, &FakeClock::new(now))
            .unwrap();
        assert_eq!(report.erased, 2);
        assert_eq!(report.unfinished, None);
        assert_eq!(store.count_expired_for_retention(cutoff).unwrap(), 3);

        // The two oldest clips were erased first; the three newer ones remain.
        assert_eq!(store.get_item(inserted[0]).unwrap(), None);
        assert_eq!(store.get_item(inserted[1]).unwrap(), None);
        assert!(store.get_item(inserted[2]).unwrap().is_some());
        assert!(store.get_item(inserted[3]).unwrap().is_some());
        assert!(store.get_item(inserted[4]).unwrap().is_some());

        let tombstone_ops: i64 = store
            .conn
            .query_row(
                "SELECT count(*) FROM sync_ops WHERE op_kind = 'tombstone_item'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(tombstone_ops, 0);
    }

    #[test]
    #[expect(
        clippy::disallowed_methods,
        reason = "two-connection regression test joins the spawned thread and waits briefly for BEGIN IMMEDIATE contention"
    )]
    fn local_retention_erase_two_connections_never_erases_concurrently_starred_clip() {
        let dir = tempfile::tempdir().unwrap();
        let store1 = open(dir.path(), "mac");
        let now = 1_766_586_000_000;
        let old_clock = FakeClock::new(now - 40 * DAY_MS);
        let cutoff = HistoryRetention::Month.cutoff_ms(now).unwrap();

        let mut writer = store1;
        let old_clip = capture(
            &mut writer,
            &[vec![text("concurrently starred clip")]],
            None,
            &old_clock,
        );
        let mut eraser = open(dir.path(), "mac");

        // Hold the SQLite write lock on connection 1 while connection 2 enters
        // `erase_expired_locally`. Because candidate selection must happen inside `begin_erase()`,
        // connection 2 blocks before reading candidates and observes `is_saved = 1` once committed.
        let tx1 = Transaction::new_unchecked(&writer.conn, TransactionBehavior::Immediate).unwrap();
        let handle = std::thread::spawn(move || {
            eraser.erase_expired_locally(cutoff, 50, &FakeClock::new(now))
        });

        std::thread::sleep(Duration::from_millis(75));
        assert!(
            !handle.is_finished(),
            "eraser should block on begin_erase() write lock before selecting candidates"
        );

        tx1.execute(
            "UPDATE items SET is_saved = 1 WHERE id = ?1",
            params![old_clip.id.to_string()],
        )
        .unwrap();
        tx1.commit().unwrap();

        let report = handle.join().unwrap().unwrap();
        assert_eq!(report.erased, 0);
        assert_eq!(report.unfinished, None);

        let kept = writer
            .get_item(old_clip.id)
            .unwrap()
            .expect("concurrently starred clip must survive retention erase");
        assert!(kept.is_saved);
    }
}
