//! Schema steps 6 and 7: shared recency ordering, blob references, erasing, inline tiny blobs,
//! code language filter column, local-only source context, and clip lifecycle events.
//!
//! `items.recency` is the time a clip was last used in Unix milliseconds, nudged forward to the next
//! free value when two clips share one. It is also the clip's row number in the search index, so a
//! search walks matches newest first and stops at one page instead of sorting every match.

use std::borrow::Cow;
use std::collections::HashSet;
use std::time::Duration;

use rusqlite::{Connection, Transaction, TransactionBehavior, params};
use shelf_protocol::{ContentHash, ItemDetails, RepresentationMeta};

use crate::StoreError;
use crate::address::{digest_without_address, page_address, site_of};
use crate::blobs::BlobStore;
use crate::db::{item_id_or_digest, lossy_text, migrate_schema, set_used};
use crate::erase::is_referenced;
use crate::ingest::capture_id;

/// Schema revision this build writes.
pub(crate) const SCHEMA_VERSION: i64 = 14;
/// How long a write waits for another process before giving up.
pub(crate) const BUSY_WAIT: Duration = Duration::from_secs(5);
/// The same while the upgrade, or the one rewrite of the file that follows it, may be running. On
/// a large history each takes longer than [`BUSY_WAIT`], and a capture that gave up would be lost.
const UPGRADE_WAIT: Duration = Duration::from_secs(120);
/// `blob_refs.role` for a representation in `blobs/`.
pub(crate) const ROLE_BLOB: i64 = 0;
/// `blob_refs.role` for a preview in `thumbs/`.
pub(crate) const ROLE_THUMB: i64 = 1;
/// What an older Shelf that is still running leaves behind: clips it added, and clips it moved up by
/// their time alone. The last times there are cannot all have a `recency` of their own that is later,
/// so those say nothing.
const LEFT_BEHIND: &str =
    "(recency IS NULL OR (recency < updated_at_ms AND updated_at_ms < 4611686018427387904))";

/// Compact partial covering indexes for filtered searches, created idempotently for both new
/// stores and existing schema-7 stores. Plain text clips (the majority of history and live
/// captures) are excluded from the kind, saved, and lang indexes so capture write cost stays flat.
const FILTER_INDEXES: &[&str] = &[
    "idx_items_kind_recency",
    "idx_items_saved_recency",
    "idx_items_app_recency",
    "idx_items_lang_recency",
];

/// Starts a write that must not be lost. While the file is about to be rewritten or is being rewritten
/// it waits for that, and otherwise no longer than any write.
pub(crate) fn begin_capture(
    conn: &Connection,
    busy_wait: Duration,
) -> Result<Transaction<'_>, StoreError> {
    let begin = || Transaction::new_unchecked(conn, TransactionBehavior::Immediate);
    match begin().map_err(StoreError::from) {
        Err(StoreError::Busy) if is_rewrite_ahead(conn)? => {
            conn.busy_timeout(UPGRADE_WAIT)?;
            let tx = begin();
            conn.busy_timeout(busy_wait)?;
            Ok(tx?)
        }
        begun => begun,
    }
}

pub(crate) fn is_rewrite_ahead(conn: &Connection) -> Result<bool, StoreError> {
    Ok(conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM pending_erase WHERE kind IN ('vacuum', 'index'))",
        [],
        |r| r.get(0),
    )?)
}

pub(crate) fn user_version(conn: &Connection) -> Result<i64, StoreError> {
    Ok(conn.query_row("PRAGMA user_version", [], |r| r.get(0))?)
}

/// Applies every step still missing in one transaction, so processes that open an old or new store
/// together cannot repeat each other's steps, then takes in what an older Shelf left running across the
/// upgrade has done since. The clips it added must not be lost.
pub(crate) fn upgrade(conn: &mut Connection, blobs: &BlobStore) -> Result<(), StoreError> {
    if user_version(conn)? < SCHEMA_VERSION {
        // The first process to open an old store takes seconds over it. The rest wait for it.
        conn.busy_timeout(UPGRADE_WAIT)?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        // Another process may have upgraded while this one waited for the lock.
        let found = user_version(&tx)?;
        if found < 6 {
            migrate_schema(&tx)?;
            apply_step_6(&tx, blobs)?;
            blobs.clear_unfinished_by_older_versions();
        }
        if found < 7 {
            apply_step_7(&tx)?;
        }
        if found < 8 {
            apply_step_8(&tx)?;
        }
        if found < 9 {
            apply_step_9(&tx)?;
        }
        if found < 10 {
            apply_step_10(&tx)?;
        }
        if found < 11 {
            apply_step_11(&tx)?;
        }
        if found < 12 {
            apply_step_12(&tx)?;
        }
        if found < 13 {
            apply_step_13(&tx)?;
        }
        if found < 14 {
            apply_step_14(&tx)?;
        }
        tx.commit()?;
    } else if is_any_left_behind(conn)?
        || has_missing_filter_indexes(conn)?
        || has_missing_inbox_erase_indexes(conn)?
    {
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        if is_any_left_behind(&tx)? {
            take_in_left_behind(&tx, blobs)?;
        }
        ensure_filter_indexes(&tx)?;
        ensure_inbox_erase_indexes(&tx)?;
        tx.commit()?;
    }
    conn.busy_timeout(BUSY_WAIT)?;
    Ok(())
}

pub(crate) fn apply_step_6(tx: &Transaction<'_>, blobs: &BlobStore) -> Result<(), StoreError> {
    tx.execute_batch(
        "DROP TRIGGER items_ai;
         DROP TRIGGER items_ad;
         DROP TRIGGER items_au;
         DROP TABLE items_fts;
         DROP INDEX idx_items_active_updated;
         DROP INDEX idx_items_kind_updated;
         DROP INDEX idx_items_saved_updated;
         -- Each clip has its own clock now, so nothing looks for the latest of all.
         DROP INDEX idx_sync_ops_hlc;
         DROP INDEX idx_item_sync_state_hlc;

         ALTER TABLE items ADD COLUMN recency INTEGER;
         ALTER TABLE items ADD COLUMN source_url TEXT;
         -- The site in `source_url`, when that is a page others can open: `Page::site`.
         ALTER TABLE items ADD COLUMN site TEXT;
         -- Whether the clip came from another device. Its paths then say nothing about files here.
         ALTER TABLE items ADD COLUMN received INTEGER NOT NULL DEFAULT 0;

         -- Holds everything a filter looks at, so skipping clips never reads their text.
         CREATE INDEX idx_items_recency ON items
             (recency, deleted_at_ms, is_local_only, kind, is_saved, source_bundle_id, site);
         -- Clips waiting for undo to run out. Nearly always empty.
         CREATE INDEX idx_items_hidden ON items (deleted_at_ms) WHERE deleted_at_ms IS NOT NULL;

         CREATE VIRTUAL TABLE items_fts USING fts5(
             title,
             search_text,
             source_name,
             content='items',
             content_rowid='recency',
             prefix='1 2 3',
             tokenize='unicode61 remove_diacritics 2'
         );
         -- Without this, a deleted clip's words stay readable in the index file.
         INSERT INTO items_fts(items_fts, rank) VALUES ('secure-delete', 1);

         -- Which clips need which file in blobs/ (role 0) and thumbs/ (role 1).
         CREATE TABLE blob_refs (
             hash     BLOB NOT NULL,
             role     INTEGER NOT NULL,
             item_seq INTEGER NOT NULL,
             PRIMARY KEY (hash, role, item_seq)
         ) WITHOUT ROWID;
         CREATE INDEX idx_blob_refs_item ON blob_refs (item_seq);

         -- What was said about a clip before the clip itself arrived. Its own row counts after that.
         ALTER TABLE item_sync_state ADD COLUMN early_saved INTEGER NOT NULL DEFAULT 0;
         ALTER TABLE item_sync_state ADD COLUMN early_used_ms INTEGER NOT NULL DEFAULT 0;

         -- What became of asking a site for its icon. A site is here only while a clip is from it.
         CREATE TABLE site_icons (
             site        TEXT PRIMARY KEY,
             icon_hash   TEXT,
             retry_at_ms INTEGER,
             -- Its name leads nowhere that everyone can go.
             is_private  INTEGER NOT NULL DEFAULT 0
         ) WITHOUT ROWID;

         -- All that is left of an erased clip.
         CREATE TABLE tombstones (
             item_id      TEXT PRIMARY KEY,
             erased_at_ms INTEGER NOT NULL
         ) WITHOUT ROWID;

         -- Cleaning up after an erase that has been promised but not finished: the clip's files,
         -- old copies of it in the log ('pages'), and what takes a rewrite of the search index
         -- ('index') or of the whole file ('vacuum').
         CREATE TABLE pending_erase (
             kind   TEXT NOT NULL,
             target TEXT NOT NULL,
             PRIMARY KEY (kind, target)
         ) WITHOUT ROWID;
         -- What agents searched for used to be kept, and would outlive the clips it found.
         UPDATE agent_audit SET detail = NULL WHERE action IN ('search', 'list');
         -- Older versions did not blank freed space, so old copies of deleted text may be in it.
         INSERT INTO pending_erase SELECT 'vacuum', '' WHERE EXISTS (SELECT 1 FROM items);",
    )?;
    adopt_rows(tx, blobs)?;
    drop_unusable_icons(tx, blobs)?;
    queue_files_of_no_clip(tx, blobs)?;
    tx.execute_batch(&format!(
        "CREATE INDEX idx_items_left_behind ON items (updated_at_ms) WHERE {LEFT_BEHIND};
         -- All that schema 4 kept of a delete that came before its clip.
         INSERT OR IGNORE INTO tombstones SELECT item_id, last_hlc_wall FROM item_sync_state
             WHERE item_id NOT IN (SELECT id FROM items);"
    ))?;
    // One rebuild is much quicker than having the triggers index each row as it is adopted.
    tx.execute_batch(
        "INSERT INTO items_fts(items_fts) VALUES ('rebuild');

         CREATE TRIGGER items_ai AFTER INSERT ON items WHEN new.recency IS NOT NULL BEGIN
             INSERT INTO items_fts(rowid, title, search_text, source_name)
             VALUES (new.recency, new.title, new.search_text, new.source_name);
         END;
         CREATE TRIGGER items_ad AFTER DELETE ON items WHEN old.recency IS NOT NULL BEGIN
             INSERT INTO items_fts(items_fts, rowid, title, search_text, source_name)
             VALUES ('delete', old.recency, old.title, old.search_text, old.source_name);
         END;
         CREATE TRIGGER items_au AFTER UPDATE OF title, search_text, source_name, recency ON items
         BEGIN
             INSERT INTO items_fts(items_fts, rowid, title, search_text, source_name)
             SELECT 'delete', old.recency, old.title, old.search_text, old.source_name
             WHERE old.recency IS NOT NULL;
             INSERT INTO items_fts(rowid, title, search_text, source_name)
             SELECT new.recency, new.title, new.search_text, new.source_name
             WHERE new.recency IS NOT NULL;
         END;",
    )?;
    tx.pragma_update(None, "user_version", 6)?;
    Ok(())
}

/// Applies schema step 7 idempotently inside `tx`: adds `items.lang` (backfilled from code
/// details), widens `idx_items_recency` to cover all filter columns, and creates local-only
/// `item_context`, `clip_events`, and `inline_blobs` tables.
pub(crate) fn apply_step_7(tx: &Transaction<'_>) -> Result<(), StoreError> {
    let has_lang: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM pragma_table_info('items') WHERE name = 'lang')",
        [],
        |r| r.get(0),
    )?;
    if !has_lang {
        tx.execute_batch("ALTER TABLE items ADD COLUMN lang TEXT;")?;
    }
    tx.execute_batch(
        "UPDATE items SET lang = json_extract(details_json, '$.language')
         WHERE kind = 'code' AND lang IS NULL AND json_valid(details_json);

         DROP INDEX IF EXISTS idx_items_recency;
         CREATE INDEX idx_items_recency ON items
             (recency, deleted_at_ms, is_local_only, kind, is_saved, source_bundle_id, site, lang, origin_device);

         -- Local-only capture context (never synced, never exposed to agents by default).
         -- Kept as a standard rowid table (`INTEGER PRIMARY KEY` aliases rowid) so deletes
         -- zero pages cleanly under `PRAGMA secure_delete = ON`.
         CREATE TABLE IF NOT EXISTS item_context (
             item_seq      INTEGER PRIMARY KEY REFERENCES items(seq) ON DELETE CASCADE,
             window_title  TEXT,
             document_path TEXT,
             git_repo      TEXT,
             git_branch    TEXT,
             page_title    TEXT
         );

         -- Local append-only lifecycle trail for paste counts, destinations, and search misses.
         CREATE TABLE IF NOT EXISTS clip_events (
             seq           INTEGER PRIMARY KEY AUTOINCREMENT,
             at_ms         INTEGER NOT NULL,
             item_id       TEXT,
             kind          TEXT NOT NULL,
             app_bundle_id TEXT,
             app_name      TEXT,
             detail        TEXT
         );
         CREATE INDEX IF NOT EXISTS idx_clip_events_item ON clip_events (item_id, at_ms DESC);

         -- Raw tiny representations (<= 4096 bytes) kept inside SQLite to avoid tiny files and
         -- extra F_FULLFSYNC calls on capture. Stored as a rowid table (not WITHOUT ROWID) so
         -- random BLAKE3 hash inserts never split/rebalance payload bytes into unallocated index
         -- gaps where deleted text could survive `PRAGMA secure_delete = ON`.
         CREATE TABLE IF NOT EXISTS inline_blobs (
             hash  BLOB PRIMARY KEY,
             bytes BLOB NOT NULL
         );",
    )?;
    ensure_filter_indexes(tx)?;
    tx.pragma_update(None, "user_version", 7)?;
    Ok(())
}

/// Applies schema step 8 idempotently inside `tx`: adds rowid-safe honest provenance and versioned
/// digest columns to `items`, plus the append-only rowid `item_occurrences` table so a second actor
/// never overwrites the first actor's provenance while sharing content-addressed blobs.
pub(crate) fn apply_step_8(tx: &Transaction<'_>) -> Result<(), StoreError> {
    let existing_cols: HashSet<String> = tx
        .prepare("SELECT name FROM pragma_table_info('items')")?
        .query_map([], |r| r.get::<_, String>(0))?
        .collect::<Result<_, _>>()?;
    for (col, decl) in [
        ("actor_kind", "TEXT"),
        ("actor_attestation", "TEXT"),
        ("actor_name", "TEXT"),
        ("provenance_json", "TEXT"),
        ("primary_digest", "TEXT"),
        ("rep_set_hash", "TEXT"),
    ] {
        if !existing_cols.contains(col) {
            tx.execute_batch(&format!("ALTER TABLE items ADD COLUMN {col} {decl};"))?;
        }
    }
    tx.execute_batch(
        "-- Append-only provenance occurrences (rowid table, never WITHOUT ROWID, so deletes
         -- zero pages cleanly under PRAGMA secure_delete = ON).
         CREATE TABLE IF NOT EXISTS item_occurrences (
             seq               INTEGER PRIMARY KEY AUTOINCREMENT,
             item_seq          INTEGER NOT NULL REFERENCES items(seq) ON DELETE CASCADE,
             item_id           TEXT NOT NULL,
             at_ms             INTEGER NOT NULL,
             origin_device     TEXT NOT NULL,
             actor_kind        TEXT NOT NULL,
             actor_attestation TEXT NOT NULL,
             actor_name        TEXT,
             actor_bundle_id   TEXT,
             provenance_json   TEXT
         );
         CREATE INDEX IF NOT EXISTS idx_item_occurrences_item
             ON item_occurrences (item_id, at_ms DESC, seq DESC);",
    )?;
    tx.pragma_update(None, "user_version", 8)?;
    Ok(())
}

/// Applies schema step 9 idempotently inside `tx`: adds per-field `title` HLC clock and early-title
/// columns to `item_sync_state`, deduplicates any duplicate `op_id` rows in `sync_ops`, and ensures
/// a unique index on `sync_ops(op_id)` for idempotent 3-device relay.
pub(crate) fn apply_step_9(tx: &Transaction<'_>) -> Result<(), StoreError> {
    let existing_cols: HashSet<String> = tx
        .prepare("SELECT name FROM pragma_table_info('item_sync_state')")?
        .query_map([], |r| r.get::<_, String>(0))?
        .collect::<Result<_, _>>()?;
    for (col, decl) in [
        ("title_hlc_wall", "INTEGER NOT NULL DEFAULT 0"),
        ("title_hlc_counter", "INTEGER NOT NULL DEFAULT 0"),
        ("title_hlc_device", "TEXT NOT NULL DEFAULT ''"),
        ("early_title", "TEXT"),
        ("early_title_set", "INTEGER NOT NULL DEFAULT 0"),
    ] {
        if !existing_cols.contains(col) {
            tx.execute_batch(&format!(
                "ALTER TABLE item_sync_state ADD COLUMN {col} {decl};"
            ))?;
        }
    }
    let has_unique_op_id: bool = tx.query_row(
        "SELECT EXISTS(
             SELECT 1
             FROM pragma_index_list('sync_ops') il
             WHERE il.\"unique\" = 1
               AND (SELECT count(*) FROM pragma_index_info(il.name)) = 1
               AND EXISTS(
                   SELECT 1 FROM pragma_index_info(il.name) ii WHERE ii.name = 'op_id'
               )
         )",
        [],
        |r| r.get(0),
    )?;
    if !has_unique_op_id {
        tx.execute_batch(
            "DELETE FROM sync_ops
             WHERE seq NOT IN (SELECT MIN(seq) FROM sync_ops GROUP BY op_id);
             CREATE UNIQUE INDEX IF NOT EXISTS idx_sync_ops_op_id ON sync_ops(op_id);",
        )?;
    }
    tx.pragma_update(None, "user_version", 9)?;
    Ok(())
}

/// Applies schema step 10 idempotently inside `tx`: creates the rowid-safe `item_ocr` sidecar
/// table for on-demand OCR text cache keyed by `(item_seq, content_hash, model_name, model_version)`.
/// Kept as a standard rowid table (`INTEGER PRIMARY KEY`, never `WITHOUT ROWID`) so erased clip
/// OCR bytes are zeroed cleanly under `PRAGMA secure_delete = ON`.
pub(crate) fn apply_step_10(tx: &Transaction<'_>) -> Result<(), StoreError> {
    tx.execute_batch(
        "CREATE TABLE IF NOT EXISTS item_ocr (
             item_seq         INTEGER PRIMARY KEY REFERENCES items(seq) ON DELETE CASCADE,
             item_id          TEXT NOT NULL,
             content_hash     TEXT NOT NULL,
             model_name       TEXT NOT NULL,
             model_version    TEXT NOT NULL,
             base_search_text TEXT NOT NULL,
             ocr_text         TEXT NOT NULL,
             word_count       INTEGER NOT NULL DEFAULT 0,
             indexed_at_ms    INTEGER NOT NULL
         );
         CREATE INDEX IF NOT EXISTS idx_item_ocr_item_id ON item_ocr (item_id);",
    )?;
    tx.pragma_update(None, "user_version", 10)?;
    Ok(())
}

/// Applies schema step 11 idempotently inside `tx`: creates the local-only rowid-safe
/// `item_vectors` sidecar table for quantised `int8` semantic embeddings keyed by
/// `(item_seq, content_hash, model_name, model_version, dim)`. Kept as a standard rowid table
/// (`INTEGER PRIMARY KEY`, never `WITHOUT ROWID`) so erased clip vector bytes are zeroed cleanly
/// under `PRAGMA secure_delete = ON`.
pub(crate) fn apply_step_11(tx: &Transaction<'_>) -> Result<(), StoreError> {
    tx.execute_batch(
        "CREATE TABLE IF NOT EXISTS item_vectors (
             item_seq      INTEGER PRIMARY KEY REFERENCES items(seq) ON DELETE CASCADE,
             item_id       TEXT NOT NULL,
             content_hash  TEXT NOT NULL,
             model_name    TEXT NOT NULL,
             model_version TEXT NOT NULL,
             dim           INTEGER NOT NULL,
             scale         REAL NOT NULL,
             vec           BLOB NOT NULL,
             indexed_at_ms INTEGER NOT NULL
         );
         CREATE INDEX IF NOT EXISTS idx_item_vectors_item_id ON item_vectors (item_id);",
    )?;
    tx.pragma_update(None, "user_version", 11)?;
    Ok(())
}

/// Applies schema step 12 idempotently inside `tx`: creates standard rowid tables for
/// SQLite-persisted inbox idempotency keys, per-token privacy-safe audit logs (no raw queries,
/// headers, or clip body text), and target-owned handoff offers. Standard rowid tables keep
/// erased rows cleanly zeroed under `PRAGMA secure_delete = ON`.
pub(crate) fn apply_step_12(tx: &Transaction<'_>) -> Result<(), StoreError> {
    tx.execute_batch(
        "CREATE TABLE IF NOT EXISTS inbox_idempotency (
             seq                INTEGER PRIMARY KEY AUTOINCREMENT,
             token_id           TEXT NOT NULL,
             idempotency_key    TEXT NOT NULL,
             payload_digest_hex TEXT NOT NULL,
             item_id            TEXT NOT NULL,
             kind               TEXT NOT NULL,
             byte_size          INTEGER NOT NULL,
             created_at_ms      INTEGER NOT NULL,
             UNIQUE(token_id, idempotency_key)
         );
         CREATE INDEX IF NOT EXISTS idx_inbox_idempotency_created
             ON inbox_idempotency (created_at_ms);

         CREATE TABLE IF NOT EXISTS inbox_audit (
             seq         INTEGER PRIMARY KEY AUTOINCREMENT,
             at_ms       INTEGER NOT NULL,
             token_id    TEXT NOT NULL,
             device_name TEXT NOT NULL,
             route       TEXT NOT NULL,
             method      TEXT NOT NULL,
             status_code INTEGER NOT NULL,
             item_id     TEXT
         );
         CREATE INDEX IF NOT EXISTS idx_inbox_audit_token_seq
             ON inbox_audit (token_id, seq);

         CREATE TABLE IF NOT EXISTS handoff_offers (
             seq           INTEGER PRIMARY KEY AUTOINCREMENT,
             offer_id      TEXT NOT NULL UNIQUE,
             item_id       TEXT NOT NULL,
             from_device   TEXT NOT NULL,
             to_device     TEXT NOT NULL,
             status        TEXT NOT NULL,
             created_at_ms INTEGER NOT NULL,
             updated_at_ms INTEGER NOT NULL,
             expires_at_ms INTEGER NOT NULL
         );
         CREATE INDEX IF NOT EXISTS idx_handoff_offers_target_status
             ON handoff_offers (to_device, status, expires_at_ms);",
    )?;
    ensure_inbox_erase_indexes(tx)?;
    tx.pragma_update(None, "user_version", 12)?;
    Ok(())
}

/// Applies schema step 13 idempotently inside `tx`: creates the standard rowid
/// `trigger_listeners` registry table so active listeners are visible across processes and erased
/// rows zero cleanly under `PRAGMA secure_delete = ON`.
pub(crate) fn apply_step_13(tx: &Transaction<'_>) -> Result<(), StoreError> {
    tx.execute_batch(
        "CREATE TABLE IF NOT EXISTS trigger_listeners (
             seq              INTEGER PRIMARY KEY AUTOINCREMENT,
             listener_id      TEXT NOT NULL UNIQUE,
             name             TEXT NOT NULL,
             actions_json     TEXT,
             pid              INTEGER,
             host             TEXT,
             registered_at_ms INTEGER NOT NULL,
             heartbeat_at_ms  INTEGER NOT NULL,
             expires_at_ms    INTEGER NOT NULL
         );
         CREATE INDEX IF NOT EXISTS idx_trigger_listeners_expires
             ON trigger_listeners (expires_at_ms);",
    )?;
    tx.pragma_update(None, "user_version", 13)?;
    Ok(())
}

/// Applies schema step 14 idempotently inside `tx`: creates the standard rowid
/// `inbox_trigger_idempotency` table so caller-supplied `request_id` values on `POST /trigger`
/// deduplicate durably across restarts and conflicts return `409 Conflict`.
pub(crate) fn apply_step_14(tx: &Transaction<'_>) -> Result<(), StoreError> {
    tx.execute_batch(
        "CREATE TABLE IF NOT EXISTS inbox_trigger_idempotency (
             seq                INTEGER PRIMARY KEY AUTOINCREMENT,
             token_id           TEXT NOT NULL,
             request_id         TEXT NOT NULL,
             payload_digest_hex TEXT NOT NULL,
             event_seq          INTEGER NOT NULL,
             event_id           TEXT NOT NULL,
             action             TEXT NOT NULL,
             item_id            TEXT,
             at_ms              INTEGER NOT NULL,
             created_at_ms      INTEGER NOT NULL,
             UNIQUE(token_id, request_id)
         );
         CREATE INDEX IF NOT EXISTS idx_inbox_trigger_idempotency_created
             ON inbox_trigger_idempotency (created_at_ms);
         CREATE INDEX IF NOT EXISTS idx_inbox_trigger_idempotency_item_id
             ON inbox_trigger_idempotency (item_id);",
    )?;
    tx.pragma_update(None, "user_version", SCHEMA_VERSION)?;
    Ok(())
}

const INBOX_ERASE_INDEXES: &[&str] = &[
    "idx_handoff_offers_item_id",
    "idx_inbox_idempotency_item_id",
];

fn has_missing_inbox_erase_indexes(conn: &Connection) -> Result<bool, StoreError> {
    let mut exists = conn.prepare_cached(
        "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type = 'index' AND name = ?1)",
    )?;
    for name in INBOX_ERASE_INDEXES {
        if !exists.query_row(params![name], |r| r.get::<_, bool>(0))? {
            return Ok(true);
        }
    }
    Ok(false)
}

fn ensure_inbox_erase_indexes(tx: &Transaction<'_>) -> Result<(), StoreError> {
    tx.execute_batch(
        "CREATE INDEX IF NOT EXISTS idx_handoff_offers_item_id
             ON handoff_offers (item_id);
         CREATE INDEX IF NOT EXISTS idx_inbox_idempotency_item_id
             ON inbox_idempotency (item_id);",
    )?;
    Ok(())
}

fn has_missing_filter_indexes(conn: &Connection) -> Result<bool, StoreError> {
    let mut exists = conn.prepare_cached(
        "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type = 'index' AND name = ?1)",
    )?;
    for name in FILTER_INDEXES {
        if !exists.query_row(params![name], |r| r.get::<_, bool>(0))? {
            return Ok(true);
        }
    }
    Ok(false)
}

fn ensure_filter_indexes(tx: &Transaction<'_>) -> Result<(), StoreError> {
    tx.execute_batch(
        "CREATE INDEX IF NOT EXISTS idx_items_kind_recency ON items
             (kind, recency DESC, deleted_at_ms, is_local_only)
             WHERE deleted_at_ms IS NULL AND kind != 'text';
         CREATE INDEX IF NOT EXISTS idx_items_saved_recency ON items
             (recency DESC, deleted_at_ms, is_local_only, kind, source_bundle_id, site, lang, origin_device)
             WHERE deleted_at_ms IS NULL AND is_saved = 1;
         CREATE INDEX IF NOT EXISTS idx_items_app_recency ON items
             (source_bundle_id, recency DESC, deleted_at_ms, is_local_only)
             WHERE deleted_at_ms IS NULL AND source_bundle_id IS NOT NULL;
         CREATE INDEX IF NOT EXISTS idx_items_lang_recency ON items
             (lang, recency DESC, deleted_at_ms, is_local_only)
             WHERE deleted_at_ms IS NULL AND lang IS NOT NULL;",
    )?;
    Ok(())
}

fn is_any_left_behind(conn: &Connection) -> Result<bool, StoreError> {
    let sql = format!(
        "SELECT EXISTS(SELECT 1 FROM items INDEXED BY idx_items_left_behind WHERE {LEFT_BEHIND})"
    );
    Ok(conn.query_row(&sql, [], |r| r.get(0))?)
}

/// Adopts the clips an older Shelf added since the upgrade, and puts those it copied again or starred
/// where that use belongs. Until then nobody knows which files the new ones need.
pub(crate) fn take_in_left_behind(
    tx: &Transaction<'_>,
    blobs: &BlobStore,
) -> Result<(), StoreError> {
    if !is_any_left_behind(tx)? {
        return Ok(());
    }
    adopt_rows(tx, blobs)?;
    let rows: Vec<(i64, i64)> = tx
        .prepare(&format!(
            "SELECT seq, updated_at_ms FROM items WHERE {LEFT_BEHIND} ORDER BY updated_at_ms, seq"
        ))?
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<Result<_, _>>()?;
    for (seq, used_ms) in rows {
        set_used(tx, seq, used_ms)?;
    }
    Ok(())
}

/// Gives every row that lacks them a `recency`, an index entry, blob references and a source URL.
///
/// Older versions stored clips whose files never came, so only a file that is on disk is counted as
/// the clip's own. That goes for clips captured here too: one whose file was lost is asked for on the
/// other devices, or copied again, and has it from then on.
///
/// A file being on disk is not enough for a received clip when a clip kept to this device names it
/// too: the file is that clip's, and the other device only said that it had the same. The received
/// clip can be fetched from there.
fn adopt_rows(tx: &Transaction<'_>, blobs: &BlobStore) -> Result<(), StoreError> {
    // SQLite keeps whatever it is given, and a number that is not one would stop whoever reads it. A
    // clip whose time is lost goes by when it was made, and one that may be private stays here.
    tx.execute(
        "UPDATE items SET
             created_at_ms = CAST(created_at_ms AS INTEGER),
             updated_at_ms = CAST(iif(typeof(updated_at_ms) = 'integer', updated_at_ms,
                 created_at_ms) AS INTEGER),
             deleted_at_ms = CAST(deleted_at_ms AS INTEGER),
             is_saved = CAST(is_saved AS INTEGER),
             is_local_only = iif(typeof(is_local_only) = 'integer', is_local_only, 1)
         WHERE recency IS NULL AND (typeof(created_at_ms) <> 'integer'
             OR typeof(updated_at_ms) <> 'integer' OR typeof(is_saved) <> 'integer'
             OR typeof(is_local_only) <> 'integer'
             OR typeof(deleted_at_ms) NOT IN ('integer', 'null'))",
        [],
    )?;
    let rows: Vec<(i64, i64)> = tx
        .prepare(
            "SELECT seq, updated_at_ms FROM items WHERE recency IS NULL
             ORDER BY updated_at_ms, seq",
        )?
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<Result<_, _>>()?;
    let private: Vec<String> = tx
        .prepare("SELECT representations_json, details_json FROM items WHERE is_local_only")?
        .query_map([], |r| {
            Ok(format!("{} {}", lossy_text(r, 0)?, lossy_text(r, 1)?))
        })?
        .collect::<Result<_, _>>()?;
    let private: HashSet<ContentHash> = private.iter().flat_map(|json| digests_in(json)).collect();
    // Older versions journalled every clip captured here, and sent no clip but captured ones. One
    // that was captured and is not in the journal therefore came from another device, and one that
    // was not captured was imported here.
    let mut read = tx.prepare(
        "SELECT representations_json, details_json, id, content_hash, max(created_at_ms, 0),
             NOT is_local_only AND NOT EXISTS (SELECT 1 FROM sync_ops o
                 WHERE o.item_id = items.id AND o.op_kind = 'insert_item')
         FROM items WHERE seq = ?1",
    )?;
    let mut know_by = tx.prepare("UPDATE items SET content_hash = ?1 WHERE seq = ?2")?;
    let mut write = tx.prepare(
        "UPDATE items SET recency = ?1, source_url = ?2, received = ?3, site = ?5 WHERE seq = ?4",
    )?;
    let old_id = "(SELECT id FROM items WHERE seq = ?2)";
    let mut rename = [
        tx.prepare(&format!(
            "UPDATE OR IGNORE item_sync_state SET item_id = ?1 WHERE item_id = {old_id}"
        ))?,
        tx.prepare(&format!(
            "UPDATE sync_ops SET item_id = ?1 WHERE item_id = {old_id}"
        ))?,
        tx.prepare("UPDATE OR IGNORE items SET id = ?1 WHERE seq = ?2")?,
    ];
    let mut last = i64::MIN;
    for (seq, updated_at_ms) in rows {
        let (reps_json, details_json, id, digest, is_received) =
            read.query_row(params![seq], |r| {
                let (id, content_hash) = (lossy_text(r, 2)?, lossy_text(r, 3)?);
                let (created_at_ms, is_untold): (u64, bool) = (r.get(4)?, r.get(5)?);
                let digest = content_hash.parse::<ContentHash>().ok();
                let was_captured =
                    digest.is_some_and(|hash| capture_id(hash, created_at_ms).to_string() == id);
                Ok((
                    lossy_text(r, 0)?,
                    lossy_text(r, 1)?,
                    id,
                    digest,
                    is_untold && was_captured,
                ))
            })?;
        // A clip whose ID cannot be read is known by another from now on, so it can be deleted.
        let readable_id = id
            .parse()
            .unwrap_or_else(|_| item_id_or_digest(&format!("{seq} {id}")))
            .to_string();
        if readable_id != id {
            for table in &mut rename {
                table.execute(params![readable_id, seq])?;
            }
        }
        let is_here = |hash: ContentHash, role| {
            blobs.has(hash, role) && !(is_received && private.contains(&hash))
        };
        let reps: Result<Vec<RepresentationMeta>, _> = serde_json::from_str(&reps_json);
        let details: Result<ItemDetails, _> = serde_json::from_str(&details_json);
        // A row this build cannot read keeps its place, its text and every file it names.
        let unread = [
            reps.is_err().then_some(&reps_json),
            details.is_err().then_some(&details_json),
        ];
        for digest in unread
            .into_iter()
            .flatten()
            .flat_map(|json| digests_in(json))
        {
            for role in [ROLE_BLOB, ROLE_THUMB] {
                if is_here(digest, role) {
                    add_ref(tx, seq, digest, role)?;
                }
            }
        }
        let (reps, details) = (reps.unwrap_or_default(), details.ok());
        let source_url = page_address(
            reps.iter().map(|rep| (rep.uti.as_str(), rep.blob_hash)),
            |hash| {
                let bytes = is_here(hash, ROLE_BLOB).then(|| blobs.get_blob(hash).ok().flatten());
                bytes.flatten().map(Cow::Owned)
            },
        );
        let site = source_url.as_deref().and_then(site_of);
        // Copying the same thing from another page is not another clip.
        if let Some(digest) = digest.and_then(|old| digest_without_address(old, &reps)) {
            know_by.execute(params![digest.to_hex(), seq])?;
        }
        last = free_recency(tx, updated_at_ms.max(last.saturating_add(1)))?;
        write.execute(params![last, source_url, is_received, seq, site])?;
        add_refs(tx, seq, &reps, details.as_ref(), is_here)?;
    }
    Ok(())
}

/// Forgets app icons that never came, so that the next device to have one can supply it, and any that
/// is a clip's preview. Older versions took another device's word for which file is an icon, and an
/// icon outlives every clip.
fn drop_unusable_icons(tx: &Transaction<'_>, blobs: &BlobStore) -> Result<(), StoreError> {
    let icons: Vec<String> = tx
        .prepare("SELECT DISTINCT icon_hash FROM apps WHERE icon_hash IS NOT NULL")?
        .query_map([], |r| lossy_text(r, 0))?
        .collect::<Result<_, _>>()?;
    for icon in icons {
        let is_usable = match icon.parse::<ContentHash>() {
            Ok(hash) => blobs.has(hash, ROLE_THUMB) && !is_a_preview(tx, hash)?,
            Err(_) => false,
        };
        if !is_usable {
            tx.execute(
                "UPDATE apps SET icon_hash = NULL WHERE icon_hash = ?1",
                params![icon],
            )?;
        }
    }
    Ok(())
}

fn is_a_preview(conn: &Connection, hash: ContentHash) -> Result<bool, StoreError> {
    Ok(conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM blob_refs WHERE hash = ?1 AND role = ?2)",
        params![hash.0, ROLE_THUMB],
        |r| r.get(0),
    )?)
}

/// Queues the removal of files that belong to nothing. Older versions wrote them before the clip, so
/// a copy that then failed left its content where nobody can see it or delete it. A clip too damaged
/// to say which files it had may have had any of them, and then all of them stay.
fn queue_files_of_no_clip(tx: &Transaction<'_>, blobs: &BlobStore) -> Result<(), StoreError> {
    let is_any_damaged: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM items
             WHERE NOT json_valid(representations_json) OR NOT json_valid(details_json))",
        [],
        |r| r.get(0),
    )?;
    if is_any_damaged {
        return Ok(());
    }
    let unneeded = blobs.settled_content(|hash, role| Ok(!is_referenced(tx, hash, role)?))?;
    for (hash, role) in unneeded {
        let kind = if role == ROLE_BLOB { "blob" } else { "thumb" };
        tx.execute(
            "INSERT OR IGNORE INTO pending_erase VALUES (?1, ?2)",
            params![kind, hash.to_hex()],
        )?;
    }
    Ok(())
}

/// Finds the content digests in JSON of any shape, complete or not: 64 hex digits, or the array of 32
/// numbers that [`ContentHash`] is stored as.
fn digests_in(json: &str) -> impl Iterator<Item = ContentHash> {
    let hex = json
        .split(|c: char| !c.is_ascii_hexdigit())
        .filter_map(|word| word.parse().ok());
    let arrays = json.split('[').filter_map(|rest| {
        let numbers = rest.split(']').next()?.split(',');
        let bytes: Option<Vec<u8>> = numbers.map(|n| n.trim().parse().ok()).collect();
        bytes?.try_into().ok().map(ContentHash)
    });
    hex.chain(arrays)
}

/// The first unused `recency` at or after `wanted_ms`, or the nearest before it when there is none.
/// Call inside a write transaction.
pub(crate) fn free_recency(conn: &Connection, wanted_ms: i64) -> Result<i64, StoreError> {
    let mut taken = conn.prepare_cached("SELECT EXISTS(SELECT 1 FROM items WHERE recency = ?1)")?;
    for step in [1, -1] {
        let mut slot = Some(wanted_ms);
        while let Some(at) = slot {
            if !taken.query_row(params![at], |r| r.get::<_, bool>(0))? {
                return Ok(at);
            }
            slot = at.checked_add(step);
        }
    }
    Err(rusqlite::Error::IntegralValueOutOfRange(0, wanted_ms).into())
}

/// Records which of the files it names clip `item_seq` has. They are then kept for as long as the
/// clip is, and are its own to hand out, so naming a file is not enough: `is_here` says whether it
/// is on disk, or came with this same transaction, for this clip. A clip that claimed more would
/// pass on, and keep from being erased, whatever another clip brings in later.
pub(crate) fn add_refs(
    conn: &Connection,
    item_seq: i64,
    representations: &[RepresentationMeta],
    details: Option<&ItemDetails>,
    is_here: impl Fn(ContentHash, i64) -> bool,
) -> Result<(), StoreError> {
    let blobs = representations.iter().map(|rep| (rep.blob_hash, ROLE_BLOB));
    let thumb = details.and_then(ItemDetails::thumb_hash);
    for (hash, role) in blobs.chain(thumb.map(|hash| (hash, ROLE_THUMB))) {
        if is_here(hash, role) {
            add_ref(conn, item_seq, hash, role)?;
        }
    }
    Ok(())
}

pub(crate) fn add_ref(
    conn: &Connection,
    item_seq: i64,
    hash: ContentHash,
    role: i64,
) -> Result<(), StoreError> {
    conn.prepare_cached(
        "INSERT OR IGNORE INTO blob_refs (hash, role, item_seq) VALUES (?1, ?2, ?3)",
    )?
    .execute(params![hash.0, role, item_seq])?;
    Ok(())
}

/// Whether this file arrived for clip `item_seq` or was captured with it.
pub(crate) fn has_ref(
    conn: &Connection,
    item_seq: i64,
    hash: ContentHash,
    role: i64,
) -> Result<bool, StoreError> {
    Ok(conn
        .prepare_cached(
            "SELECT EXISTS(SELECT 1 FROM blob_refs WHERE hash = ?1 AND role = ?2 AND item_seq = ?3)",
        )?
        .query_row(params![hash.0, role, item_seq], |r| r.get(0))?)
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};

    use super::*;
    use crate::address::SOURCE_URL_UTI;
    use crate::db::item_seq;
    use crate::tests::{capture, capture_local_only, erase, rep, text};
    use crate::transfer::LEGACY_ORIGIN;
    use crate::{ContentPart, PartialAccess, ShelfStore, StoreConfig, Unavailable};
    use shelf_core::{Clock, FakeClock, ParsedQuery, classify_text, hash_bytes};
    use shelf_protocol::{
        DeviceId, FileEntry, FileMeta, Hlc, ImageFormat, ImageMeta, ItemId, ItemPresence, SyncOp,
        SyncOpKind,
    };

    const CANARY: &str = "zebrafinch7731";
    const ON_MAC: bool = cfg!(target_os = "macos");
    /// What a paired device with the other system went by, before it had a key and after.
    const OTHER_LEGACY: &str = if ON_MAC { "local:linux" } else { "local:mac" };
    const OTHER: &str = if ON_MAC {
        "linux:00112233445566ff"
    } else {
        "mac:00112233445566ff"
    };
    /// A paired device with the same system as this one.
    const TWIN: &str = if ON_MAC {
        "mac:77889900aabbccdd"
    } else {
        "linux:77889900aabbccdd"
    };

    #[expect(
        clippy::disallowed_methods,
        reason = "home(sqlite): the test writes as an older Shelf did"
    )]
    fn raw(dir: &Path) -> Connection {
        Connection::open(dir.join("history.sqlite")).unwrap()
    }

    fn open(dir: &Path) -> ShelfStore {
        ShelfStore::open(&StoreConfig::new(dir.to_path_buf()), DeviceId::new("mac")).unwrap()
    }

    #[expect(
        clippy::disallowed_methods,
        reason = "home(files): thousands of files that need not survive a crash"
    )]
    fn put(path: &Path, bytes: &[u8]) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, bytes).unwrap();
    }

    fn text_rep(hash: ContentHash) -> String {
        let rep = RepresentationMeta {
            uti: "public.utf8-plain-text".into(),
            mime: "text/plain".into(),
            blob_hash: hash,
            byte_size: 3,
            item_index: 0,
        };
        serde_json::to_string(&[rep]).unwrap()
    }

    fn set(conn: &Connection, seq: i64, column: &str, value: &str) {
        conn.execute(
            &format!("UPDATE items SET {column} = ?1 WHERE seq = ?2"),
            params![value, seq],
        )
        .unwrap();
    }

    fn id_of(conn: &Connection, seq: i64) -> ItemId {
        let sql = "SELECT id FROM items WHERE seq = ?1";
        let id: String = conn.query_row(sql, [seq], |r| r.get(0)).unwrap();
        id.parse().unwrap()
    }

    /// Makes clip `seq` one that `origin` captured and sent, and about which `by` spoke last. As
    /// [`insert_as_v4`] leaves them, clips are like imported ones.
    fn received(conn: &Connection, seq: i64, origin: &str, by: &str) {
        let sql = "SELECT content_hash, created_at_ms FROM items WHERE seq = ?1";
        let (hash, at_ms): (String, u64) = conn
            .query_row(sql, [seq], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap();
        let id = capture_id(hash.parse().unwrap(), at_ms);
        set(conn, seq, "id", &id.to_string());
        heard_from(conn, seq, origin, by);
    }

    /// Makes clip `seq` one that says it is from `origin`, and about which `by` spoke last.
    fn heard_from(conn: &Connection, seq: i64, origin: &str, by: &str) {
        set(conn, seq, "origin_device", origin);
        conn.execute(
            "INSERT INTO item_sync_state VALUES (?1, 9, 0, ?2)",
            params![id_of(conn, seq).to_string(), by],
        )
        .unwrap();
    }

    /// Adds what schema 4 journalled when clip `seq` was starred here.
    fn star(conn: &Connection, seq: i64) {
        let op = SyncOp {
            op_id: ItemId::from_unix_ms(9, [seq as u8; 10]),
            hlc: Hlc::new(9, 0, DeviceId::new("mac")),
            item_id: id_of(conn, seq),
            kind: SyncOpKind::SetSaved { is_saved: true },
        };
        conn.execute(
            "INSERT INTO sync_ops (op_id, hlc_wall_ms, hlc_counter, hlc_device, item_id,
                 op_kind, payload_json, created_at_ms)
             VALUES (?1, 9, 0, 'mac', ?2, 'set_saved', ?3, 9)",
            params![
                op.op_id.to_string(),
                op.item_id.to_string(),
                serde_json::to_string(&op).unwrap()
            ],
        )
        .unwrap();
    }

    /// Adds a clip with the statement schema 4 builds used.
    fn insert_as_v4(conn: &Connection, blobs: &BlobStore, i: u64) -> ItemId {
        let id = ItemId::from_unix_ms(1_760_000_000_000 + i, [7; 10]);
        let word = if i == 5 { CANARY } else { "note" };
        let cls = classify_text(&format!("the {word} number {i} {}", "words ".repeat(40)));
        let hash = hash_bytes(&i.to_be_bytes());
        let meta = |uti: &str, blob_hash| RepresentationMeta {
            uti: uti.into(),
            mime: "text/plain".into(),
            blob_hash,
            byte_size: 9,
            item_index: 0,
        };
        let mut reps = vec![meta("public.utf8-plain-text", hash)];
        let mut details = cls.details;
        let content = blobs.stage_blob(&i.to_be_bytes()).unwrap();
        put(&content.path, &content.bytes);
        if i.is_multiple_of(50) {
            let page = blobs.stage_blob(format!("https://page/{i}").as_bytes());
            let page = page.unwrap();
            put(&page.path, &page.bytes);
            put(&blobs.thumb_path(hash), b"picture");
            reps.push(meta(SOURCE_URL_UTI, page.hash));
            details = ItemDetails::Image(ImageMeta {
                width: 1,
                height: 1,
                format: ImageFormat::Png,
                byte_size: 9,
                thumb_hash: Some(hash),
            });
        }
        conn.execute(
            "INSERT OR IGNORE INTO items (
                 id, created_at_ms, updated_at_ms, origin_device, kind,
                 details_json, title, preview_text, search_text, content_hash,
                 source_bundle_id, source_name, representations_json,
                 is_saved, is_local_only, deleted_at_ms
             ) VALUES (?1, ?2, ?3, 'mac', ?4, ?5, ?6, ?7, ?8, ?9, 'app.zed', 'Zed', ?10, ?11, 0, ?12)",
            params![
                id.to_string(),
                i,
                // Several clips share a time, and later rows are not always later in time. A few
                // have the last time there is.
                if i % 1_000 == 7 {
                    i64::MAX
                } else {
                    i64::try_from((i / 3 * 7919) % 100_000).unwrap()
                },
                details.kind().as_str(),
                serde_json::to_string(&details).unwrap(),
                cls.title,
                cls.preview_text,
                cls.search_text,
                hash.to_hex(),
                serde_json::to_string(&reps).unwrap(),
                i.is_multiple_of(10),
                (i == 5).then_some(1),
            ],
        )
        .unwrap();
        id
    }

    /// A store as schema 4 left it, without `secure_delete` and with a deleted clip's text inside.
    fn build_v4(dir: &Path, rows: u64) {
        let blobs = BlobStore::open(dir).unwrap();
        let conn = raw(dir);
        conn.pragma_update(None, "journal_mode", "WAL").unwrap();
        migrate_schema(&conn).unwrap();
        conn.execute_batch(
            "DROP TABLE fetched_files;
             ALTER TABLE sync_peers DROP COLUMN approved_at_ms;
             ALTER TABLE sync_peers DROP COLUMN last_error;
             INSERT INTO sync_peers (endpoint_id, name, addrs_json, last_pulled_seq, created_at_ms)
             VALUES ('live', 'maybe', '[]', 41, 7);
             INSERT INTO agent_audit (timestamp_ms, agent_name, action, detail)
             VALUES (1, 'claude', 'search', 'after:today -dull zebrafinch7731'),
                    (2, 'claude', 'list', 'zebrafinch7731'), (3, 'claude', 'put', 'copy=true');
             PRAGMA user_version = 4;",
        )
        .unwrap();
        conn.execute("INSERT INTO apps VALUES ('app.zed', 'Zed', 1, NULL, 1)", [])
            .unwrap();
        conn.execute_batch("BEGIN").unwrap();
        for i in 0..rows {
            insert_as_v4(&conn, &blobs, i);
        }
        // A long title since replaced: its pages are free now, and still say what they said.
        for title in [format!("{CANARY} ").repeat(200_000), "short".to_owned()] {
            conn.execute("UPDATE items SET title = ?1 WHERE seq = 6", [title])
                .unwrap();
        }
        conn.execute_batch("COMMIT").unwrap();
    }

    /// Every column schema 4 had, for every row.
    fn dump_v4_columns(conn: &Connection) -> Vec<String> {
        conn.prepare(
            "SELECT json_array(seq, id, created_at_ms, updated_at_ms, origin_device, kind,
                 details_json, title, preview_text, search_text, content_hash, source_bundle_id,
                 source_name, representations_json, is_saved, is_local_only, deleted_at_ms)
             FROM items ORDER BY seq",
        )
        .unwrap()
        .query_map([], |r| r.get(0))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap()
    }

    fn schema(conn: &Connection) -> String {
        conn.query_row("SELECT group_concat(sql) FROM sqlite_schema", [], |r| {
            r.get(0)
        })
        .unwrap()
    }

    fn check_index(conn: &Connection) {
        conn.execute(
            "INSERT INTO items_fts(items_fts, rank) VALUES ('integrity-check', 1)",
            [],
        )
        .unwrap();
        let ok: String = conn
            .query_row("PRAGMA integrity_check", [], |r| r.get(0))
            .unwrap();
        assert_eq!(ok, "ok");
    }

    #[test]
    fn upgrading_from_schema_4_keeps_every_row_and_reopening_changes_nothing() {
        const ROWS: u64 = 3_000;
        let dir = tempfile::tempdir().unwrap();
        build_v4(dir.path(), ROWS);
        let before = dump_v4_columns(&raw(dir.path()));

        let store = open(dir.path());
        assert_eq!(user_version(&store.conn).unwrap(), SCHEMA_VERSION);
        assert_eq!(dump_v4_columns(&store.conn), before);
        check_index(&store.conn);
        // The pair that was already syncing stays approved and does not start over.
        let peers = store.list_sync_peers(false).unwrap();
        assert_eq!(peers.len(), 1);
        assert_eq!(peers[0].approved_at_ms, Some(7));
        assert_eq!(peers[0].last_pulled_seq, 41);
        // The log still says who did what and when, without the words.
        let audit = store.recent_agent_audit(10).unwrap();
        let audit: Vec<_> = audit
            .iter()
            .map(|e| (e.timestamp_ms, e.action.as_str(), e.detail.as_deref()))
            .collect();
        assert_eq!(
            audit,
            [
                (3, "put", Some("copy=true")),
                (2, "list", None),
                (1, "search", None)
            ]
        );
        let one = |sql: &str| -> i64 { store.conn.query_row(sql, [], |r| r.get(0)).unwrap() };
        assert_eq!(
            one("SELECT count(DISTINCT recency) FROM items"),
            ROWS as i64
        );
        assert_eq!(
            one("SELECT count(*) FROM blob_refs WHERE role = 0"),
            ROWS as i64 + 60
        );
        assert_eq!(one("SELECT count(*) FROM blob_refs WHERE role = 1"), 60);
        assert_eq!(one("SELECT count(source_url) FROM items"), 60);
        let found = store.search(&ParsedQuery::parse("site:page"), 100, 0);
        assert_eq!(found.unwrap().items.len(), 60);

        // Same order as schema 4 gave, for a word every clip holds.
        let expected: Vec<String> = store
            .conn
            .prepare(
                // Clips with the last time there is can only be told apart downwards from it.
                "SELECT id FROM items WHERE deleted_at_ms IS NULL
                 ORDER BY updated_at_ms DESC, iif(updated_at_ms = 9223372036854775807, seq, -seq)",
            )
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        let found = store.search(&ParsedQuery::parse("the"), 5_000, 0).unwrap();
        let found: Vec<String> = found.items.iter().map(|i| i.id.to_string()).collect();
        assert_eq!(found, expected);

        let (recency, first) = (
            one("SELECT sum(recency % 1000003) FROM items"),
            schema(&store.conn),
        );
        drop(store);
        let again = open(dir.path());
        assert_eq!(dump_v4_columns(&again.conn), before);
        assert_eq!(schema(&again.conn), first);
        let sum: i64 = again
            .conn
            .query_row("SELECT sum(recency % 1000003) FROM items", [], |r| r.get(0))
            .unwrap();
        assert_eq!(sum, recency);
    }

    #[test]
    fn processes_that_open_an_old_store_together_all_get_the_upgraded_one() {
        let dir = tempfile::tempdir().unwrap();
        build_v4(dir.path(), 500);
        let before = dump_v4_columns(&raw(dir.path()));
        std::thread::scope(|scope| {
            for _ in 0..8 {
                scope.spawn(|| assert_eq!(open(dir.path()).count_items(None).unwrap(), 499));
            }
        });
        let store = open(dir.path());
        assert_eq!(user_version(&store.conn).unwrap(), SCHEMA_VERSION);
        assert_eq!(dump_v4_columns(&store.conn), before);
        check_index(&store.conn);
    }

    #[test]
    fn a_crash_half_way_through_leaves_schema_4_usable() {
        let dir = tempfile::tempdir().unwrap();
        build_v4(dir.path(), 800);
        let before = dump_v4_columns(&raw(dir.path()));
        let first = schema(&raw(dir.path()));

        // Everything but the commit, with the changed pages already written out.
        let mut conn = raw(dir.path());
        let blobs = BlobStore::open(dir.path()).unwrap();
        let tx = conn.transaction().unwrap();
        migrate_schema(&tx).unwrap();
        apply_step_6(&tx, &blobs).unwrap();
        tx.cache_flush().unwrap();
        let crashed = tempfile::tempdir().unwrap();
        let wal = "history.sqlite-wal";
        for name in ["history.sqlite", wal] {
            let bytes = std::fs::read(dir.path().join(name)).unwrap();
            assert!(
                name != wal || bytes.len() > 500_000,
                "nothing had been written"
            );
            crate::durable::write_atomic(&crashed.path().join(name), &bytes).unwrap();
        }
        drop(tx);

        let conn = raw(crashed.path());
        assert_eq!(user_version(&conn).unwrap(), 4);
        assert_eq!(schema(&conn), first);
        assert_eq!(dump_v4_columns(&conn), before);
        let hits: i64 = conn
            .query_row(
                "SELECT count(*) FROM items_fts f JOIN items i ON i.seq = f.rowid
                 WHERE items_fts MATCH '\"note\"'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(hits, 799);
        drop(conn);

        let store = open(crashed.path());
        assert_eq!(dump_v4_columns(&store.conn), before);
        check_index(&store.conn);
    }

    /// Rows as another version, or a damaged disk, might have left them.
    #[test]
    fn clips_this_build_cannot_read_are_listed_and_keep_their_files() {
        let dir = tempfile::tempdir().unwrap();
        build_v4(dir.path(), 40);
        let blobs = BlobStore::open(dir.path()).unwrap();
        let conn = raw(dir.path());
        let keep = |body: &str| -> ContentHash {
            let staged = blobs.stage_blob(body.as_bytes()).unwrap();
            crate::durable::write_atomic(&staged.path, &staged.bytes).unwrap();
            staged.hash
        };
        let set = |seq, column, value: &str| set(&conn, seq, column, value);
        let numbers = |hash: ContentHash| serde_json::to_string(&hash).unwrap();
        let shared = [keep("one"), keep("two"), keep("three")];
        // Another clip needs each of the files too.
        for (i, hash) in shared.iter().enumerate() {
            set(20 + i as i64, "representations_json", &text_rep(*hash));
        }
        set(10, "details_json", r#"{"kind":"hologram","depth":3}"#);
        set(
            10,
            "representations_json",
            &format!(
                r#"[{{"format":"new","blob_hash":"{}"}}]"#,
                shared[0].to_hex()
            ),
        );
        set(11, "kind", "hologram");
        let half = format!(
            r#"[{{"uti":"a","blob_hash":{},"byte_si"#,
            numbers(shared[1])
        );
        set(11, "representations_json", &half);
        set(
            12,
            "details_json",
            &format!("{{\"thumb_hash\":{}", numbers(shared[2])),
        );
        set(12, "representations_json", "");
        set(13, "content_hash", "?");
        conn.execute(
            "UPDATE items SET preview_text = CAST(x'6869ff' AS TEXT) WHERE seq = 13",
            [],
        )
        .unwrap();
        set(14, "id", "not an id");
        conn.execute(
            "INSERT INTO sync_ops (op_id, hlc_wall_ms, hlc_counter, hlc_device, item_id, op_kind,
                 payload_json, created_at_ms)
             VALUES ('x', 1, 1, 'mac', 'x', 'new_kind', '{', 1),
                    ('y', 1, 1, 'mac', 'y', 'new_kind', '{\"op\":1}', 1),
                    ('z', 1, 1, 'mac', 'not an id', 'insert_item', '{\"text\":1}', 1)",
            [],
        )
        .unwrap();
        drop(conn);

        let mut store = open(dir.path());
        let all = store.search(&ParsedQuery::default(), 100, 0).unwrap().items;
        assert_eq!(all.len(), 39);
        let clock = FakeClock::new(1_766_586_000_000);
        for seq in 10..15 {
            let id: String = store
                .conn
                .query_row("SELECT id FROM items WHERE seq = ?1", [seq], |r| r.get(0))
                .unwrap();
            let item = all.iter().find(|item| item.id.to_string() == id).unwrap();
            assert!(item.search_text.contains("note number"));
            assert!(!item.preview_text.is_empty());
            let found = store.search(&ParsedQuery::parse(&format!("{}", seq - 1)), 50, 0);
            assert!(found.unwrap().items.contains(item));
        }
        // What cannot be read is not sent, and does not stop what can be. A clip read only in part is
        // not passed off as the whole one.
        for seq in [10, 11, 12, 13, 30] {
            let id = id_of(&store.conn, seq);
            assert!(store.set_saved(id, true, &clock).unwrap());
            let last = store.sync_ops_since(0, 10).unwrap().pop().unwrap().1;
            assert_eq!(last.item_id, id);
            let announced = matches!(last.kind, SyncOpKind::InsertItem { .. });
            assert_eq!(announced, seq == 30, "{seq}");
        }

        let erase = |store: &mut ShelfStore, seq: i64| {
            let report = store.erase_item(id_of(&store.conn, seq), &clock).unwrap();
            assert_eq!((report.erased, report.unfinished), (1, None));
        };
        let journalled = |store: &ShelfStore| -> i64 {
            let sql = "SELECT count(*) FROM sync_ops WHERE payload_json LIKE '%text%'";
            store.conn.query_row(sql, [], |r| r.get(0)).unwrap()
        };
        let before = journalled(&store);
        erase(&mut store, 14);
        assert_eq!(journalled(&store), before - 1);
        for (i, hash) in shared.into_iter().enumerate() {
            erase(&mut store, 20 + i as i64);
            assert!(store.blobs().has_blob(hash), "{i}");
            erase(&mut store, 10 + i as i64);
            assert!(!store.blobs().has_blob(hash), "{i}");
        }
    }

    /// Schema 4 kept nothing that says outright where a clip came from.
    #[test]
    fn an_upgraded_store_knows_which_clips_came_from_another_device() {
        let dirs = [tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap()];
        build_v4(dirs[0].path(), 20);
        let conn = raw(dirs[0].path());
        // Imported and then starred here, with the importer's own names for either system.
        for (seq, origin) in [(10, LEGACY_ORIGIN), (11, OTHER_LEGACY)] {
            heard_from(&conn, seq, origin, "mac");
            star(&conn, seq);
        }
        // Received, and received and then starred here.
        received(&conn, 12, OTHER, OTHER);
        received(&conn, 13, OTHER_LEGACY, "mac");
        star(&conn, 13);
        // Received from a machine that went by the same name as this one.
        received(&conn, 14, LEGACY_ORIGIN, TWIN);
        let ids = [10, 11, 12, 13, 14].map(|seq| id_of(&conn, seq));
        drop(conn);

        let mut store = open(dirs[0].path());
        let clock = FakeClock::new(1_766_586_000_000);
        for id in ids {
            store.set_saved(id, false, &clock).unwrap();
            store.set_saved(id, true, &clock).unwrap();
        }
        let ops = store.sync_ops_since(0, 100).unwrap();
        let announced: Vec<ItemId> = ops
            .iter()
            .filter(|(_, op)| matches!(op.kind, SyncOpKind::InsertItem { .. }))
            .map(|(_, op)| op.item_id)
            .collect();
        assert_eq!(announced, ids[..2]);
        let config = StoreConfig::new(dirs[1].path().to_path_buf());
        let mut other = ShelfStore::open(&config, DeviceId::new("linux")).unwrap();
        other
            .apply_remote_sync_ops_batch(&ops, &[], &clock)
            .unwrap();
        let there = other.get_item(ids[0]).unwrap();
        assert!(there.is_some_and(|item| item.is_saved));
    }

    /// A clip taken for another device's has no files of its own here, so a wrong guess leaves one
    /// that was imported here impossible to paste, and nobody to fetch it from.
    #[test]
    fn files_imported_here_can_still_be_pasted_after_the_upgrade() {
        let path = "/Users/me/report.pdf";
        let file = ItemDetails::File(FileMeta {
            entries: vec![FileEntry {
                path: path.into(),
                file_name: "report.pdf".into(),
                extension: None,
                is_dir: false,
                byte_size: Some(5),
                modified_at_ms: None,
            }],
            thumb_hash: None,
        });
        let file = serde_json::to_string(&file).unwrap();
        // Where it says it is from, who spoke of it last, whether it was starred here, and whether
        // it was imported here.
        let clips = [
            (LEGACY_ORIGIN, "mac", true, true),
            // Imported under the importer's name for the other system.
            (OTHER_LEGACY, "mac", true, true),
            // Imported with `--device-id`.
            ("from-paste", "mac", true, true),
            // Imported on both devices and starred on the other.
            ("from-paste", OTHER, false, true),
            (LEGACY_ORIGIN, OTHER, false, true),
            (OTHER_LEGACY, OTHER_LEGACY, false, false),
            (OTHER_LEGACY, "mac", true, false),
            (OTHER, OTHER, false, false),
            (OTHER, "mac", true, false),
            (LEGACY_ORIGIN, TWIN, false, false),
        ];
        let dir = tempfile::tempdir().unwrap();
        build_v4(dir.path(), 20);
        let conn = raw(dir.path());
        for (seq, (origin, by, is_starred, is_ours)) in (10..).zip(clips) {
            set(&conn, seq, "kind", "file");
            set(&conn, seq, "details_json", &file);
            if is_ours {
                heard_from(&conn, seq, origin, by);
            } else {
                received(&conn, seq, origin, by);
            }
            if is_starred {
                star(&conn, seq);
            }
        }
        drop(conn);

        let store = open(dir.path());
        for (seq, (origin, by, _, is_ours)) in (10..).zip(clips) {
            let item = store.get_item(id_of(&store.conn, seq)).unwrap().unwrap();
            let is_here = store.item_presence(&item) == ItemPresence::Here;
            assert_eq!(is_here, is_ours, "{origin} {by}");
            let paths = store.local_file_paths(&item);
            assert_eq!(paths == [Path::new(path)], is_ours, "{origin} {by}");
        }
    }

    /// Schema 4 had rows whose files never came: large pictures from another device, and what a
    /// failed disk lost.
    #[test]
    fn the_upgrade_does_not_take_a_clips_word_for_what_is_here() {
        let dir = tempfile::tempdir().unwrap();
        build_v4(dir.path(), 20);
        let secrets = ["one secret", "two secret", "three secret"];
        let hash = |i: usize| hash_bytes(secrets[i].as_bytes());
        let conn = raw(dir.path());
        set(&conn, 10, "representations_json", &text_rep(hash(0)));
        received(&conn, 10, OTHER, OTHER);
        // Captured here.
        set(&conn, 11, "representations_json", &text_rep(hash(1)));
        // Only partly readable.
        let half = text_rep(hash(2)).replace("byte_size", "size");
        set(&conn, 12, "representations_json", &half);
        conn.execute("UPDATE apps SET icon_hash = ?1", [hash(0).to_hex()])
            .unwrap();
        let ids = [10, 11, 12].map(|seq| id_of(&conn, seq));
        drop(conn);

        let mut store = open(dir.path());
        let clock = FakeClock::new(1_766_586_000_000);
        for (i, id) in ids.into_iter().enumerate() {
            let private = capture_local_only(&mut store, secrets[i], &clock);
            assert!(store.has_stored_blob(hash(i)).unwrap());
            let grant = store.grant(id, ContentPart::Blob(hash(i))).unwrap();
            assert_eq!(grant, Err(Unavailable::Elsewhere), "{i}");
            let item = store.get_item(id).unwrap().unwrap();
            assert_eq!(item.source_app.as_ref().unwrap().icon_hash, None);
            if i < 2 {
                let missing_bytes = 3;
                let away = ItemPresence::Remote { missing_bytes };
                assert_eq!(store.item_presence(&item), away, "{i}");
            }
            erase(&mut store, private.id, &clock);
            assert!(!store.has_stored_blob(hash(i)).unwrap(), "{i}");
        }

        // Each can still be fetched, and then it is the clip's own.
        for i in 0..2 {
            let part = ContentPart::Blob(hash(i));
            let PartialAccess::Open(partial) = store.open_partial(ids[i], part).unwrap() else {
                panic!("not to be fetched");
            };
            let mut partial = partial.read().unwrap();
            partial.append(secrets[i].as_bytes()).unwrap();
            assert!(store.publish(ids[i], &partial.finish().unwrap()).unwrap());
            let item = store.get_item(ids[i]).unwrap().unwrap();
            assert_eq!(store.item_presence(&item), ItemPresence::Here);
        }
    }

    /// The file is there because of a clip kept to this device. Another device named the same.
    #[test]
    fn a_received_clip_does_not_get_the_file_of_a_private_one() {
        let dir = tempfile::tempdir().unwrap();
        build_v4(dir.path(), 60);
        let blobs = BlobStore::open(dir.path()).unwrap();
        let conn = raw(dir.path());
        // Clip 51 is a picture that was copied from a page. Clip 10 names all of its files, clip 11
        // does so in a form this build cannot read, and an app's icon is said to be its preview.
        for column in ["representations_json", "details_json"] {
            let sql = format!(
                "UPDATE items SET {column} = (SELECT {column} FROM items
                WHERE seq = 51) WHERE seq IN (10, 11)"
            );
            conn.execute(&sql, []).unwrap();
        }
        let sql = "SELECT representations_json FROM items WHERE seq = 51";
        let json: String = conn.query_row(sql, [], |r| r.get(0)).unwrap();
        set(
            &conn,
            11,
            "representations_json",
            &json.replace("byte_size", "size"),
        );
        for seq in [10, 11] {
            received(&conn, seq, OTHER, OTHER);
        }
        conn.execute("UPDATE items SET is_local_only = 1 WHERE seq = 51", [])
            .unwrap();
        let reps: Vec<RepresentationMeta> = serde_json::from_str(&json).unwrap();
        let (content, page) = (reps[0].blob_hash, reps[1].blob_hash);
        conn.execute("UPDATE apps SET icon_hash = ?1", [content.to_hex()])
            .unwrap();
        let [theirs, unread, private] = [10, 11, 51].map(|seq| id_of(&conn, seq));
        drop(conn);

        let mut store = open(dir.path());
        for id in [theirs, unread] {
            for hash in [content, page] {
                let grant = store.grant(id, ContentPart::Blob(hash)).unwrap();
                assert_eq!(grant, Err(Unavailable::Elsewhere));
            }
            assert!(!store.has_preview(id, content).unwrap());
            let item = store.get_item(id).unwrap().unwrap();
            assert_eq!(item.source_url, None);
            assert_eq!(item.source_app.unwrap().icon_hash, None);
        }
        // It still has them itself, and they go when it does.
        let item = store.get_item(private).unwrap().unwrap();
        assert_eq!(store.item_presence(&item), ItemPresence::Here);
        assert_eq!(item.source_url.as_deref(), Some("https://page/50"));
        erase(&mut store, private, &FakeClock::new(1_766_586_000_000));
        assert!(!store.blobs().has_blob(content) && !store.blobs().has_blob(page));
        assert!(!blobs.thumb_path(content).exists());
    }

    /// SQLite stores text in a column of numbers, and bytes that are not text in one of text.
    #[test]
    fn no_damaged_value_keeps_the_rest_from_opening_syncing_or_being_erased() {
        for (column, value) in [
            ("updated_at_ms", "'x'"),
            ("updated_at_ms", "1.5"),
            ("updated_at_ms", "-5"),
            ("updated_at_ms", "-9223372036854775808"),
            ("created_at_ms", "'x'"),
            ("created_at_ms", "-5"),
            ("deleted_at_ms", "'x'"),
            ("is_saved", "'x'"),
            ("is_local_only", "'x'"),
            ("representations_json", "x'ff'"),
            ("content_hash", "x'ff'"),
            ("title", "x'ff'"),
            ("id", "x'ff'"),
            ("id", "CAST(x'61ff62' AS TEXT)"),
        ] {
            let what = format!("{column} = {value}");
            let dir = tempfile::tempdir().unwrap();
            build_v4(dir.path(), 20);
            let conn = raw(dir.path());
            // Two such clips, one live and one deleted, and another deleted one.
            conn.execute(
                "UPDATE items SET deleted_at_ms = 5 WHERE seq IN (9, 12)",
                [],
            )
            .unwrap();
            for (seq, value) in [(8, value), (9, &value.replace("61ff62", "61fe62"))] {
                let sql =
                    format!("UPDATE OR IGNORE items SET {column} = {value} WHERE seq = {seq}");
                conn.execute(&sql, []).unwrap();
            }
            drop(conn);

            let mut store = open(dir.path());
            let clock = FakeClock::new(1_766_586_000_000);
            // Clip 6 was deleted already.
            let live = if column == "deleted_at_ms" { 16 } else { 17 };
            let listed = store.search(&ParsedQuery::default(), 100, 0).unwrap();
            assert_eq!(listed.items.len(), live, "{what}");
            let id = id_of(&store.conn, 8);
            let starred = SyncOp {
                op_id: ItemId::from_unix_ms(1, [1; 10]),
                hlc: Hlc::new(clock.now_unix_ms(), 0, DeviceId::new(OTHER)),
                item_id: id,
                kind: SyncOpKind::SetSaved { is_saved: true },
            };
            store.apply_remote_sync_op(&starred, &clock).unwrap();
            // What may have been private is taken to be.
            let is_told = store.get_item(id).unwrap().unwrap().is_saved;
            assert_eq!(is_told, column != "is_local_only", "{what}");
            let report = store.erase_hidden_older_than(1_000, &clock).unwrap();
            assert_eq!(
                (report.erased, report.unfinished),
                (20 - live as u64, None),
                "{what}"
            );
        }
    }

    /// An app left running across the upgrade: schema 4's own statement for copying something again.
    #[test]
    fn a_clip_an_older_shelf_used_after_the_upgrade_moves_to_the_top() {
        let dir = tempfile::tempdir().unwrap();
        build_v4(dir.path(), 20);
        drop(open(dir.path()));
        let conn = raw(dir.path());
        for (seq, at_ms) in [(9, 1_900_000_000_000_i64), (4, 1_900_000_000_001)] {
            conn.execute(
                "UPDATE items SET updated_at_ms = max(updated_at_ms, ?1) WHERE seq = ?2",
                params![at_ms, seq],
            )
            .unwrap();
        }
        let used = [4, 9].map(|seq| id_of(&conn, seq));
        for _ in 0..2 {
            let store = open(dir.path());
            // Clip 8 has the last time there is.
            let top = store.search(&ParsedQuery::default(), 3, 0).unwrap().items;
            assert_eq!([top[1].id, top[2].id], used);
            assert!(!is_any_left_behind(&store.conn).unwrap());
            check_index(&store.conn);
        }
    }

    /// What a disk that failed leaves: a file that is empty, cut short, or full of zeros.
    #[test]
    fn copying_something_again_repairs_its_damaged_file() {
        // Larger than INLINE_BLOB_MAX_BYTES so it lives on disk in blobs/.
        let whole = "enough words to make a file of some length ".repeat(110);
        let hash = hash_bytes(whole.as_bytes());
        for keep in 0..3 {
            let dir = tempfile::tempdir().unwrap();
            build_v4(dir.path(), 20);
            let staged = BlobStore::open(dir.path()).unwrap();
            let staged = staged.stage_blob(whole.as_bytes()).unwrap();
            let damaged = match keep {
                0 => Vec::new(),
                1 => staged.bytes[..9].to_vec(),
                _ => vec![0; staged.bytes.len()],
            };
            put(&staged.path, &damaged);
            let conn = raw(dir.path());
            set(&conn, 10, "representations_json", &text_rep(hash));
            let id = id_of(&conn, 10);
            drop(conn);

            let mut store = open(dir.path());
            let clock = FakeClock::new(1_766_586_000_000);
            let item = store.get_item(id).unwrap().unwrap();
            // Nothing is in an empty one, so another device is asked. The others look right until
            // they are read.
            let is_here = store.item_presence(&item) == ItemPresence::Here;
            assert_eq!(is_here, keep > 0);
            assert_eq!(store.blobs().get_blob(hash).is_ok(), keep == 0);
            capture(&mut store, &[vec![text(&whole)]], None, &clock);
            let read = store.blobs().get_blob(hash).unwrap().unwrap();
            assert_eq!(read, whole.as_bytes());
        }
    }

    /// Schema 4 wrote the files first, and a busy database could then refuse the clip.
    #[test]
    fn files_that_no_clip_ever_had_go_after_the_upgrade() {
        for is_damaged in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            build_v4(dir.path(), 60);
            let blobs = BlobStore::open(dir.path()).unwrap();
            let before = crate::tests::files_under(&dir.path().join("blobs")).len();
            let [old, new] = ["refused", "just now"].map(|body| {
                let staged = blobs.stage_blob(body.as_bytes()).unwrap();
                put(&staged.path, &staged.bytes);
                staged.path
            });
            let thumb = blobs.thumb_path(hash_bytes(b"refused"));
            put(&thumb, b"picture");
            let conn = raw(dir.path());
            if is_damaged {
                set(&conn, 10, "representations_json", "[{");
            }
            // Everything but the new file is from long ago, as it will be.
            for path in crate::tests::files_under(dir.path()) {
                if path != new && path.extension().is_some_and(|ext| ext != "sqlite") {
                    let file = std::fs::File::open(path).unwrap();
                    file.set_modified(std::time::UNIX_EPOCH).unwrap();
                }
            }
            drop(conn);

            let mut store = open(dir.path());
            assert!(old.exists());
            let report = store.erase_hidden_older_than(0, &FakeClock::new(1_000));
            assert_eq!(report.unwrap(), crate::EraseReport::default());
            assert_eq!([old.exists(), thumb.exists()], [is_damaged; 2]);
            // An older Shelf may be about to add the clip for this one.
            assert!(new.exists());
            let left = crate::tests::files_under(&dir.path().join("blobs")).len();
            assert_eq!(left, before + 1 + usize::from(is_damaged));
        }
    }

    #[test]
    fn a_delete_schema_4_heard_of_before_its_clip_still_counts() {
        let dirs = [tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap()];
        let clock = FakeClock::new(1_766_586_000_000);
        let other = StoreConfig::new(dirs[0].path().to_path_buf());
        let mut other = ShelfStore::open(&other, DeviceId::new(OTHER)).unwrap();
        let clip = capture(&mut other, &[vec![text("deleted there")]], None, &clock);
        build_v4(dirs[1].path(), 20);
        raw(dirs[1].path())
            .execute(
                "INSERT INTO item_sync_state VALUES (?1, 9, 0, ?2)",
                params![clip.id.to_string(), OTHER],
            )
            .unwrap();
        let mut store = open(dirs[1].path());
        let ops = other.sync_ops_since(0, 10).unwrap();
        store
            .apply_remote_sync_ops_batch(&ops, &[], &clock)
            .unwrap();
        assert_eq!(store.get_item(clip.id).unwrap(), None);
        assert_eq!(store.stats().unwrap().tombstoned_items, 1);
    }

    #[test]
    fn files_an_old_version_left_half_written_go_with_the_upgrade() {
        let dir = tempfile::tempdir().unwrap();
        build_v4(dir.path(), 60);
        let shard = dir.path().join("blobs").join("ab");
        let old = shard.join(".abcd.zst.7.0.tmp");
        let new = shard.join(".abce.zst.7.1.tmp");
        for path in [&old, &new] {
            crate::durable::write_atomic(path, CANARY.as_bytes()).unwrap();
        }
        std::fs::File::open(&old)
            .unwrap()
            .set_modified(std::time::UNIX_EPOCH)
            .unwrap();
        let store = open(dir.path());
        assert!(!old.exists());
        // Another process may be at work on this one.
        assert!(new.exists());
        assert!(store.blobs().has_blob(hash_bytes(b"https://page/50")));
    }

    #[test]
    fn a_clip_added_by_an_older_shelf_after_the_upgrade_is_adopted() {
        let dir = tempfile::tempdir().unwrap();
        build_v4(dir.path(), 20);
        drop(open(dir.path()));
        let blobs = BlobStore::open(dir.path()).unwrap();
        let id = insert_as_v4(&raw(dir.path()), &blobs, 50);

        let store = open(dir.path());
        let found = store
            .search(&ParsedQuery::parse("n number 50"), 5, 0)
            .unwrap();
        assert_eq!(found.items[0].id, id);
        assert_eq!(
            found.items[0].source_url.as_deref(),
            Some("https://page/50")
        );
        check_index(&store.conn);
    }

    /// The older one may add a clip at any time, and says nothing of the files that clip needs.
    #[test]
    fn an_erase_knows_the_files_of_a_clip_an_older_shelf_has_just_added() {
        let dir = tempfile::tempdir().unwrap();
        build_v4(dir.path(), 20);
        let mut store = open(dir.path());
        let clock = FakeClock::new(1_766_586_000_000);
        let hash = hash_bytes(&50_u64.to_be_bytes());
        let first = capture(
            &mut store,
            &[vec![rep("public.data", 50_u64.to_be_bytes())]],
            None,
            &clock,
        );
        let blobs = BlobStore::open(dir.path()).unwrap();
        let id = insert_as_v4(&raw(dir.path()), &blobs, 50);
        erase(&mut store, first.id, &clock);
        assert!(store.blobs().has_blob(hash));
        let item = store.get_item(id).unwrap().unwrap();
        assert_eq!(store.item_presence(&item), ItemPresence::Here);

        let hash = hash_bytes(&100_u64.to_be_bytes());
        let id = insert_as_v4(&raw(dir.path()), &blobs, 100);
        assert!(store.blobs().has_blob(hash));
        erase(&mut store, id, &clock);
        assert!(!store.blobs().has_blob(hash));
    }

    #[test]
    fn a_clip_that_counted_its_page_in_is_the_same_clip_from_another_page() {
        let dir = tempfile::tempdir().unwrap();
        build_v4(dir.path(), 3);
        let blobs = BlobStore::open(dir.path()).unwrap();
        let conn = raw(dir.path());
        let kept = |uti: &str, content: &str| {
            let staged = blobs.stage_blob(content.as_bytes()).unwrap();
            crate::durable::write_atomic(&staged.path, &staged.bytes).unwrap();
            RepresentationMeta {
                uti: uti.into(),
                mime: "text/plain".into(),
                blob_hash: staged.hash(),
                byte_size: content.len() as u64,
                item_index: 0,
            }
        };
        let old = format!("https://{CANARY}.example/{CANARY}");
        // What the first Shelf to know of addresses made of words, and of an address copied by itself
        // on the page it leads to.
        let clips = [("fish and chips", "text", 2), (old.as_str(), "link", 3)];
        for (words, kind, seq) in clips {
            let formats = [
                kept("public.utf8-plain-text", words),
                kept(SOURCE_URL_UTI, &old),
            ];
            let parts: Vec<u8> = formats.iter().flat_map(|rep| rep.blob_hash.0).collect();
            conn.execute(
                "UPDATE items SET content_hash = ?1, representations_json = ?2, kind = ?3 WHERE seq = ?4",
                params![
                    hash_bytes(&parts).to_hex(),
                    serde_json::to_string(&formats).unwrap(),
                    kind,
                    seq
                ],
            )
            .unwrap();
        }
        drop(conn);

        let mut store = open(dir.path());
        let clock = FakeClock::new(1_766_586_000_000);
        let page = "https://docs.example/two";
        for (words, kind, seq) in clips {
            let copy = [vec![text(words), rep(SOURCE_URL_UTI, page)]];
            let item = capture(&mut store, &copy, None, &clock);
            let id = item.id.to_string();
            assert_eq!(item_seq(&store.conn, &id).unwrap(), Some(seq));
            assert_eq!(item.kind.as_str(), kind);
            assert_eq!(item.source_url.as_deref(), Some(page));
            assert_eq!(item.representations.len(), 1);
            let kept = store.blobs().get_blob(item.representations[0].blob_hash);
            assert_eq!(kept.unwrap().unwrap(), words.as_bytes());
        }
        // The clip that is that address still has it.
        assert!(store.blobs().has_blob(hash_bytes(old.as_bytes())));
        check_index(&store.conn);
    }

    #[test]
    fn text_deleted_before_the_upgrade_is_erased_from_the_file_too() {
        let dir = tempfile::tempdir().unwrap();
        build_v4(dir.path(), 300);
        let files = || -> Vec<PathBuf> {
            let name = |suffix: &str| dir.path().join(format!("history.sqlite{suffix}"));
            vec![name(""), name("-wal")]
        };
        let readable = || {
            files().iter().any(|path| {
                std::fs::read(path)
                    .is_ok_and(|bytes| bytes.windows(CANARY.len()).any(|w| w == CANARY.as_bytes()))
            })
        };
        assert!(readable());
        let mut store = open(dir.path());
        let report = store.erase_hidden_older_than(1_000, &FakeClock::new(1_000));
        assert_eq!(report.unwrap().unfinished, None);
        assert!(!readable());
        assert_eq!(store.count_items(None).unwrap(), 299);
        check_index(&store.conn);
    }

    #[test]
    fn a_store_from_a_newer_shelf_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        drop(open(dir.path()));
        raw(dir.path())
            .pragma_update(None, "user_version", 99)
            .unwrap();
        let config = StoreConfig::new(dir.path().to_path_buf());
        let refused = ShelfStore::open(&config, DeviceId::new("mac"));
        assert!(matches!(
            refused,
            Err(StoreError::NewerSchema { found: 99, .. })
        ));
    }

    #[test]
    fn upgrading_from_schema_6_to_7_preserves_rows_and_backfills_lang() {
        let dir = tempfile::tempdir().unwrap();
        let blobs = BlobStore::open(dir.path()).unwrap();
        build_v4(dir.path(), 50);
        let mut conn = raw(dir.path());
        let tx = conn.transaction().unwrap();
        migrate_schema(&tx).unwrap();
        apply_step_6(&tx, &blobs).unwrap();
        tx.execute(
            "UPDATE items SET kind = 'code', details_json = ?1 WHERE seq = 10",
            [r#"{"kind":"code","language":"rust","line_count":3,"char_count":42}"#],
        )
        .unwrap();
        tx.commit().unwrap();
        assert_eq!(user_version(&conn).unwrap(), 6);
        let before = dump_v4_columns(&conn);
        let peers_before: i64 = conn
            .query_row("SELECT count(*) FROM sync_peers", [], |r| r.get(0))
            .unwrap();
        let refs_before: i64 = conn
            .query_row("SELECT count(*) FROM blob_refs", [], |r| r.get(0))
            .unwrap();
        drop(conn);

        let store = open(dir.path());
        assert_eq!(user_version(&store.conn).unwrap(), SCHEMA_VERSION);
        assert_eq!(dump_v4_columns(&store.conn), before);
        let peers_after: i64 = store
            .conn
            .query_row("SELECT count(*) FROM sync_peers", [], |r| r.get(0))
            .unwrap();
        let refs_after: i64 = store
            .conn
            .query_row("SELECT count(*) FROM blob_refs", [], |r| r.get(0))
            .unwrap();
        assert_eq!(peers_after, peers_before);
        assert_eq!(refs_after, refs_before);
        let lang: Option<String> = store
            .conn
            .query_row("SELECT lang FROM items WHERE seq = 10", [], |r| r.get(0))
            .unwrap();
        assert_eq!(lang.as_deref(), Some("rust"));
        let other_lang: Option<String> = store
            .conn
            .query_row("SELECT lang FROM items WHERE seq = 11", [], |r| r.get(0))
            .unwrap();
        assert_eq!(other_lang, None);
        // Re-running step 7 directly is idempotent.
        let mut conn = raw(dir.path());
        let tx = conn.transaction().unwrap();
        apply_step_7(&tx).unwrap();
        tx.commit().unwrap();
        // New tables and partial filter indexes exist and are usable.
        for table in ["item_context", "clip_events", "inline_blobs"] {
            let exists: bool = store
                .conn
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type = 'table' AND name = ?1)",
                    [table],
                    |r| r.get(0),
                )
                .unwrap();
            assert!(exists, "{table} missing");
        }
        assert!(!has_missing_filter_indexes(&store.conn).unwrap());
        check_index(&store.conn);
    }

    #[test]
    fn upgrading_from_schema_7_to_8_adds_provenance_columns_and_occurrences_table() {
        let dir = tempfile::tempdir().unwrap();
        let blobs = BlobStore::open(dir.path()).unwrap();
        build_v4(dir.path(), 10);
        let mut conn = raw(dir.path());
        let tx = conn.transaction().unwrap();
        migrate_schema(&tx).unwrap();
        apply_step_6(&tx, &blobs).unwrap();
        apply_step_7(&tx).unwrap();
        tx.commit().unwrap();
        assert_eq!(user_version(&conn).unwrap(), 7);
        drop(conn);

        let store = open(dir.path());
        assert_eq!(user_version(&store.conn).unwrap(), SCHEMA_VERSION);
        for col in [
            "actor_kind",
            "actor_attestation",
            "actor_name",
            "provenance_json",
            "primary_digest",
            "rep_set_hash",
        ] {
            let exists: bool = store
                .conn
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM pragma_table_info('items') WHERE name = ?1)",
                    [col],
                    |r| r.get(0),
                )
                .unwrap();
            assert!(exists, "column {col} missing");
        }
        let has_occurrences: bool = store
            .conn
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type = 'table' AND name = 'item_occurrences')",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert!(has_occurrences);

        // Re-running step 8 directly is idempotent.
        let mut conn = raw(dir.path());
        let tx = conn.transaction().unwrap();
        apply_step_8(&tx).unwrap();
        tx.commit().unwrap();
        check_index(&store.conn);
    }

    #[test]
    fn upgrading_from_schema_8_to_9_adds_title_clock_and_op_id_index() {
        let dir = tempfile::tempdir().unwrap();
        let blobs = BlobStore::open(dir.path()).unwrap();
        build_v4(dir.path(), 10);
        let mut conn = raw(dir.path());
        let tx = conn.transaction().unwrap();
        migrate_schema(&tx).unwrap();
        apply_step_6(&tx, &blobs).unwrap();
        apply_step_7(&tx).unwrap();
        apply_step_8(&tx).unwrap();
        tx.commit().unwrap();
        assert_eq!(user_version(&conn).unwrap(), 8);
        drop(conn);

        let store = open(dir.path());
        assert_eq!(user_version(&store.conn).unwrap(), SCHEMA_VERSION);
        for col in [
            "title_hlc_wall",
            "title_hlc_counter",
            "title_hlc_device",
            "early_title",
            "early_title_set",
        ] {
            let exists: bool = store
                .conn
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM pragma_table_info('item_sync_state') WHERE name = ?1)",
                    [col],
                    |r| r.get(0),
                )
                .unwrap();
            assert!(exists, "column {col} missing");
        }
        store
            .conn
            .execute(
                "INSERT INTO sync_ops (
                     op_id, hlc_wall_ms, hlc_counter, hlc_device,
                     item_id, op_kind, payload_json, created_at_ms
                 ) VALUES ('dup-op-id', 1, 0, 'mac', 'item-1', 'set_saved', '{}', 1)",
                [],
            )
            .unwrap();
        let ignored = store
            .conn
            .execute(
                "INSERT OR IGNORE INTO sync_ops (
                     op_id, hlc_wall_ms, hlc_counter, hlc_device,
                     item_id, op_kind, payload_json, created_at_ms
                 ) VALUES ('dup-op-id', 2, 0, 'linux', 'item-1', 'set_saved', '{}', 2)",
                [],
            )
            .unwrap();
        assert_eq!(ignored, 0);
        let dup_count: i64 = store
            .conn
            .query_row(
                "SELECT count(*) FROM sync_ops WHERE op_id = 'dup-op-id'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(dup_count, 1);
        assert!(
            store
                .conn
                .execute(
                    "INSERT INTO sync_ops (
                         op_id, hlc_wall_ms, hlc_counter, hlc_device,
                         item_id, op_kind, payload_json, created_at_ms
                     ) VALUES ('dup-op-id', 3, 0, 'phone', 'item-1', 'set_saved', '{}', 3)",
                    [],
                )
                .is_err()
        );

        // Re-running step 9 directly is idempotent.
        let mut conn = raw(dir.path());
        let tx = conn.transaction().unwrap();
        apply_step_9(&tx).unwrap();
        tx.commit().unwrap();
        check_index(&store.conn);
    }

    #[test]
    fn upgrading_from_schema_9_to_10_adds_item_ocr_table() {
        let dir = tempfile::tempdir().unwrap();
        let blobs = BlobStore::open(dir.path()).unwrap();
        build_v4(dir.path(), 10);
        let mut conn = raw(dir.path());
        let tx = conn.transaction().unwrap();
        migrate_schema(&tx).unwrap();
        apply_step_6(&tx, &blobs).unwrap();
        apply_step_7(&tx).unwrap();
        apply_step_8(&tx).unwrap();
        apply_step_9(&tx).unwrap();
        tx.commit().unwrap();
        assert_eq!(user_version(&conn).unwrap(), 9);
        drop(conn);

        let store = open(dir.path());
        assert_eq!(user_version(&store.conn).unwrap(), SCHEMA_VERSION);
        let ddl: String = store
            .conn
            .query_row(
                "SELECT sql FROM sqlite_schema WHERE type = 'table' AND name = 'item_ocr'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert!(
            !ddl.to_ascii_uppercase().contains("WITHOUT ROWID"),
            "item_ocr must remain a standard rowid table: {ddl}"
        );
        let has_idx: bool = store
            .conn
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type = 'index' AND name = 'idx_item_ocr_item_id')",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert!(has_idx);

        // Re-running step 10 directly is idempotent.
        let mut conn = raw(dir.path());
        let tx = conn.transaction().unwrap();
        apply_step_10(&tx).unwrap();
        tx.commit().unwrap();
        check_index(&store.conn);
    }

    #[test]
    fn upgrading_from_schema_10_to_11_adds_item_vectors_table() {
        let dir = tempfile::tempdir().unwrap();
        let blobs = BlobStore::open(dir.path()).unwrap();
        build_v4(dir.path(), 10);
        let mut conn = raw(dir.path());
        let tx = conn.transaction().unwrap();
        migrate_schema(&tx).unwrap();
        apply_step_6(&tx, &blobs).unwrap();
        apply_step_7(&tx).unwrap();
        apply_step_8(&tx).unwrap();
        apply_step_9(&tx).unwrap();
        apply_step_10(&tx).unwrap();
        tx.commit().unwrap();
        assert_eq!(user_version(&conn).unwrap(), 10);
        drop(conn);

        let store = open(dir.path());
        assert_eq!(user_version(&store.conn).unwrap(), SCHEMA_VERSION);
        let ddl: String = store
            .conn
            .query_row(
                "SELECT sql FROM sqlite_schema WHERE type = 'table' AND name = 'item_vectors'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert!(
            !ddl.to_ascii_uppercase().contains("WITHOUT ROWID"),
            "item_vectors must remain a standard rowid table: {ddl}"
        );
        let has_idx: bool = store
            .conn
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type = 'index' AND name = 'idx_item_vectors_item_id')",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert!(has_idx);

        // Re-running step 11 directly is idempotent.
        let mut conn = raw(dir.path());
        let tx = conn.transaction().unwrap();
        apply_step_11(&tx).unwrap();
        tx.commit().unwrap();
        check_index(&store.conn);
    }

    #[test]
    fn upgrades_v11_to_v12_with_rowid_safe_inbox_tables() {
        let dir = tempfile::tempdir().unwrap();
        let blobs = BlobStore::open(dir.path()).unwrap();
        build_v4(dir.path(), 11);
        let mut conn = raw(dir.path());
        let tx = conn.transaction().unwrap();
        migrate_schema(&tx).unwrap();
        apply_step_6(&tx, &blobs).unwrap();
        apply_step_7(&tx).unwrap();
        apply_step_8(&tx).unwrap();
        apply_step_9(&tx).unwrap();
        apply_step_10(&tx).unwrap();
        apply_step_11(&tx).unwrap();
        tx.commit().unwrap();
        assert_eq!(user_version(&conn).unwrap(), 11);
        drop(conn);

        let store = open(dir.path());
        assert_eq!(user_version(&store.conn).unwrap(), SCHEMA_VERSION);
        for table in ["inbox_idempotency", "inbox_audit", "handoff_offers"] {
            let ddl: String = store
                .conn
                .query_row(
                    "SELECT sql FROM sqlite_schema WHERE type = 'table' AND name = ?1",
                    params![table],
                    |r| r.get(0),
                )
                .unwrap();
            assert!(
                !ddl.to_ascii_uppercase().contains("WITHOUT ROWID"),
                "{table} must remain a standard rowid table: {ddl}"
            );
        }
        for index in [
            "idx_inbox_idempotency_created",
            "idx_inbox_idempotency_item_id",
            "idx_inbox_audit_token_seq",
            "idx_handoff_offers_target_status",
            "idx_handoff_offers_item_id",
        ] {
            let has_idx: bool = store
                .conn
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type = 'index' AND name = ?1)",
                    params![index],
                    |r| r.get(0),
                )
                .unwrap();
            assert!(has_idx, "missing index {index}");
        }

        // Re-running step 12 directly is idempotent.
        let mut conn = raw(dir.path());
        let tx = conn.transaction().unwrap();
        apply_step_12(&tx).unwrap();
        tx.commit().unwrap();
        assert_eq!(user_version(&conn).unwrap(), 12);
        check_index(&store.conn);
    }

    #[test]
    fn upgrades_v12_to_v13_with_rowid_trigger_listeners_table() {
        let dir = tempfile::tempdir().unwrap();
        let blobs = BlobStore::open(dir.path()).unwrap();
        build_v4(dir.path(), 12);
        let mut conn = raw(dir.path());
        let tx = conn.transaction().unwrap();
        migrate_schema(&tx).unwrap();
        apply_step_6(&tx, &blobs).unwrap();
        apply_step_7(&tx).unwrap();
        apply_step_8(&tx).unwrap();
        apply_step_9(&tx).unwrap();
        apply_step_10(&tx).unwrap();
        apply_step_11(&tx).unwrap();
        apply_step_12(&tx).unwrap();
        tx.commit().unwrap();
        assert_eq!(user_version(&conn).unwrap(), 12);
        drop(conn);

        let store = open(dir.path());
        assert_eq!(user_version(&store.conn).unwrap(), SCHEMA_VERSION);
        let ddl: String = store
            .conn
            .query_row(
                "SELECT sql FROM sqlite_schema WHERE type = 'table' AND name = 'trigger_listeners'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert!(
            !ddl.to_ascii_uppercase().contains("WITHOUT ROWID"),
            "trigger_listeners must remain a standard rowid table: {ddl}"
        );
        let has_idx: bool = store
            .conn
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type = 'index' AND name = 'idx_trigger_listeners_expires')",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert!(has_idx, "missing index idx_trigger_listeners_expires");

        // Re-running step 13 directly is idempotent.
        let mut conn = raw(dir.path());
        let tx = conn.transaction().unwrap();
        apply_step_13(&tx).unwrap();
        tx.commit().unwrap();
        assert_eq!(user_version(&conn).unwrap(), 13);
        check_index(&store.conn);
    }

    #[test]
    fn upgrades_v13_to_v14_with_rowid_inbox_trigger_idempotency_table() {
        let dir = tempfile::tempdir().unwrap();
        let blobs = BlobStore::open(dir.path()).unwrap();
        build_v4(dir.path(), 13);
        let mut conn = raw(dir.path());
        let tx = conn.transaction().unwrap();
        migrate_schema(&tx).unwrap();
        apply_step_6(&tx, &blobs).unwrap();
        apply_step_7(&tx).unwrap();
        apply_step_8(&tx).unwrap();
        apply_step_9(&tx).unwrap();
        apply_step_10(&tx).unwrap();
        apply_step_11(&tx).unwrap();
        apply_step_12(&tx).unwrap();
        apply_step_13(&tx).unwrap();
        tx.commit().unwrap();
        assert_eq!(user_version(&conn).unwrap(), 13);
        drop(conn);

        let store = open(dir.path());
        assert_eq!(user_version(&store.conn).unwrap(), SCHEMA_VERSION);
        let ddl: String = store
            .conn
            .query_row(
                "SELECT sql FROM sqlite_schema WHERE type = 'table' AND name = 'inbox_trigger_idempotency'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert!(
            !ddl.to_ascii_uppercase().contains("WITHOUT ROWID"),
            "inbox_trigger_idempotency must remain a standard rowid table: {ddl}"
        );
        for index in [
            "idx_inbox_trigger_idempotency_created",
            "idx_inbox_trigger_idempotency_item_id",
        ] {
            let has_idx: bool = store
                .conn
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type = 'index' AND name = ?1)",
                    params![index],
                    |r| r.get(0),
                )
                .unwrap();
            assert!(has_idx, "missing index {index}");
        }

        // Re-running step 14 directly is idempotent.
        let mut conn = raw(dir.path());
        let tx = conn.transaction().unwrap();
        apply_step_14(&tx).unwrap();
        tx.commit().unwrap();
        assert_eq!(user_version(&conn).unwrap(), SCHEMA_VERSION);
        check_index(&store.conn);
    }
}
