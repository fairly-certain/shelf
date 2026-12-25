//! Schema step 6: an order of use that both the table and the search index share, blob references,
//! and what erasing needs.
//!
//! `items.recency` is the time a clip was last used in Unix milliseconds, nudged forward to the next
//! free value when two clips share one. It is also the clip's row number in the search index, so a
//! search walks matches newest first and stops at one page instead of sorting every match.

use std::borrow::Cow;
use std::time::Duration;

use rusqlite::{Connection, Transaction, TransactionBehavior, params};
use shelf_protocol::{ContentHash, ItemDetails, RepresentationMeta};

use crate::StoreError;
use crate::address::{digest_without_address, page_address, site_of};
use crate::blobs::BlobStore;
use crate::db::{item_id_or_digest, lossy_text, migrate_schema};
use crate::transfer::LEGACY_ORIGIN;

/// Schema revision this build writes.
pub(crate) const SCHEMA_VERSION: i64 = 6;
/// How long a write waits for another process before giving up.
pub(crate) const BUSY_WAIT: Duration = Duration::from_secs(5);
/// The same while the upgrade, or the one rewrite of the file that follows it, may be running. On
/// a large history each takes longer than [`BUSY_WAIT`], and a capture that gave up would be lost.
const UPGRADE_WAIT: Duration = Duration::from_secs(120);
/// `blob_refs.role` for a representation in `blobs/`.
pub(crate) const ROLE_BLOB: i64 = 0;
/// `blob_refs.role` for a preview in `thumbs/`.
pub(crate) const ROLE_THUMB: i64 = 1;

/// Starts a write that must not be lost. While the file is about to be rewritten or is being rewritten
/// it waits for that, and otherwise no longer than any write.
pub(crate) fn begin_capture(conn: &Connection) -> Result<Transaction<'_>, StoreError> {
    let begin = || Transaction::new_unchecked(conn, TransactionBehavior::Immediate);
    match begin().map_err(StoreError::from) {
        Err(StoreError::Busy) if is_rewrite_ahead(conn)? => {
            conn.busy_timeout(UPGRADE_WAIT)?;
            let tx = begin();
            conn.busy_timeout(BUSY_WAIT)?;
            Ok(tx?)
        }
        begun => begun,
    }
}

fn is_rewrite_ahead(conn: &Connection) -> Result<bool, StoreError> {
    Ok(conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM pending_erase WHERE kind = 'vacuum')",
        [],
        |r| r.get(0),
    )?)
}

pub(crate) fn user_version(conn: &Connection) -> Result<i64, StoreError> {
    Ok(conn.query_row("PRAGMA user_version", [], |r| r.get(0))?)
}

/// Applies every step still missing in one transaction, so processes that open an old or new store
/// together cannot repeat each other's steps, then adopts any clip an older Shelf added since. An app left
/// running across the upgrade writes rows without a `recency`, and those must not be lost.
pub(crate) fn upgrade(conn: &mut Connection, blobs: &BlobStore) -> Result<(), StoreError> {
    if user_version(conn)? < SCHEMA_VERSION {
        // The first process to open an old store takes seconds over it. The rest wait for it.
        conn.busy_timeout(UPGRADE_WAIT)?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        // Another process may have upgraded while this one waited for the lock.
        if user_version(&tx)? < SCHEMA_VERSION {
            migrate_schema(&tx)?;
            apply_step_6(&tx, blobs)?;
            blobs.clear_unfinished_by_older_versions();
        }
        tx.commit()?;
    } else if has_unadopted_rows(conn)? {
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        adopt_rows(&tx, blobs)?;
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

         -- Cleaning up after an erase that has been promised but not finished.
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
    tx.pragma_update(None, "user_version", SCHEMA_VERSION)?;
    Ok(())
}

fn has_unadopted_rows(conn: &Connection) -> Result<bool, StoreError> {
    Ok(conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM items WHERE recency IS NULL)",
        [],
        |r| r.get(0),
    )?)
}

/// Gives every row that lacks them a `recency`, an index entry, blob references and a source URL.
fn adopt_rows(tx: &Transaction<'_>, blobs: &BlobStore) -> Result<(), StoreError> {
    let rows: Vec<(i64, i64)> = tx
        .prepare(
            "SELECT seq, updated_at_ms FROM items WHERE recency IS NULL
             ORDER BY updated_at_ms, seq",
        )?
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<Result<_, _>>()?;
    let mut read = tx.prepare(
        "SELECT representations_json, details_json, id, content_hash FROM items WHERE seq = ?1",
    )?;
    let mut know_by = tx.prepare("UPDATE items SET content_hash = ?1 WHERE seq = ?2")?;
    // Older versions journalled every clip captured here, and wrote `item_sync_state` for every clip
    // that came from elsewhere. Imported clips have neither until they are starred.
    let mut write = tx.prepare(
        "UPDATE items SET recency = ?1, source_url = ?2, site = ?5, received = NOT is_local_only
             AND EXISTS (SELECT 1 FROM item_sync_state s WHERE s.item_id = items.id)
             AND NOT EXISTS (SELECT 1 FROM sync_ops o
                 WHERE o.item_id = items.id AND (o.op_kind = 'insert_item' OR origin_device = ?4))
         WHERE seq = ?3",
    )?;
    let mut rename = [
        tx.prepare("UPDATE OR IGNORE items SET id = ?1 WHERE id = ?2")?,
        tx.prepare("UPDATE OR IGNORE item_sync_state SET item_id = ?1 WHERE item_id = ?2")?,
        tx.prepare("UPDATE sync_ops SET item_id = ?1 WHERE item_id = ?2")?,
    ];
    let mut last = i64::MIN;
    for (seq, updated_at_ms) in rows {
        let (reps_json, details_json, id, digest) = read.query_row(params![seq], |r| {
            let text = |column| lossy_text(r, column);
            Ok((text(0)?, text(1)?, text(2)?, text(3)?))
        })?;
        // A clip whose ID cannot be read is known by another from now on, so it can be deleted.
        let readable_id = item_id_or_digest(&id).to_string();
        if readable_id != id {
            for table in &mut rename {
                table.execute(params![readable_id, id])?;
            }
        }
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
            add_ref(tx, seq, digest, ROLE_BLOB)?;
            add_ref(tx, seq, digest, ROLE_THUMB)?;
        }
        let (reps, details) = (reps.unwrap_or_default(), details.ok());
        let source_url = page_address(
            reps.iter().map(|rep| (rep.uti.as_str(), rep.blob_hash)),
            |hash| blobs.get_blob(hash).ok().flatten().map(Cow::Owned),
        );
        let site = source_url.as_deref().and_then(site_of);
        // Copying the same thing from another page is not another clip.
        let digest = digest.parse().ok();
        if let Some(digest) = digest.and_then(|old| digest_without_address(old, &reps)) {
            know_by.execute(params![digest.to_hex(), seq])?;
        }
        last = free_recency(tx, updated_at_ms.max(last.saturating_add(1)))?;
        write.execute(params![last, source_url, seq, LEGACY_ORIGIN, site])?;
        add_refs(tx, seq, &reps, details.as_ref())?;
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

/// Records that clip `item_seq` needs these files, and that they are its own to hand out. Call in
/// the same transaction that adds the clip or its files.
pub(crate) fn add_refs(
    conn: &Connection,
    item_seq: i64,
    representations: &[RepresentationMeta],
    details: Option<&ItemDetails>,
) -> Result<(), StoreError> {
    for rep in representations {
        add_ref(conn, item_seq, rep.blob_hash, ROLE_BLOB)?;
    }
    if let Some(thumb) = details.and_then(ItemDetails::thumb_hash) {
        add_ref(conn, item_seq, thumb, ROLE_THUMB)?;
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

/// Whether this blob arrived for clip `item_seq` or was captured with it.
pub(crate) fn has_ref(
    conn: &Connection,
    item_seq: i64,
    hash: ContentHash,
) -> Result<bool, StoreError> {
    Ok(conn
        .prepare_cached(
            "SELECT EXISTS(SELECT 1 FROM blob_refs WHERE hash = ?1 AND role = ?2 AND item_seq = ?3)",
        )?
        .query_row(params![hash.0, ROLE_BLOB, item_seq], |r| r.get(0))?)
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};

    use super::*;
    use crate::address::SOURCE_URL_UTI;
    use crate::db::item_seq;
    use crate::tests::{capture, rep, text};
    use crate::{ShelfStore, StoreConfig};
    use shelf_core::{FakeClock, ParsedQuery, classify_text, hash_bytes};
    use shelf_protocol::{DeviceId, Hlc, ImageFormat, ImageMeta, ItemId, SyncOp, SyncOpKind};

    const CANARY: &str = "zebrafinch7731";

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
        if i.is_multiple_of(50) {
            let page = blobs.stage_blob(format!("https://page/{i}").as_bytes());
            let page = page.unwrap();
            crate::durable::write_atomic(&page.path, &page.bytes).unwrap();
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
        let set = |seq: i64, column: &str, value: &str| {
            conn.execute(
                &format!("UPDATE items SET {column} = ?1 WHERE seq = ?2"),
                params![value, seq],
            )
            .unwrap();
        };
        let numbers = |hash: ContentHash| serde_json::to_string(&hash).unwrap();
        let shared = [keep("one"), keep("two"), keep("three")];
        // Another clip needs each of the files too.
        for (i, hash) in shared.iter().enumerate() {
            let rep = RepresentationMeta {
                uti: "public.utf8-plain-text".into(),
                mime: "text/plain".into(),
                blob_hash: *hash,
                byte_size: 3,
                item_index: 0,
            };
            let reps = serde_json::to_string(&[rep]).unwrap();
            set(20 + i as i64, "representations_json", &reps);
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
        let id_of = |store: &ShelfStore, seq: i64| -> ItemId {
            let id: String = store
                .conn
                .query_row("SELECT id FROM items WHERE seq = ?1", [seq], |r| r.get(0))
                .unwrap();
            id.parse().unwrap()
        };
        for seq in [10, 11, 12, 13, 30] {
            let id = id_of(&store, seq);
            assert!(store.set_saved(id, true, &clock).unwrap());
            let last = store.sync_ops_since(0, 10).unwrap().pop().unwrap().1;
            assert_eq!(last.item_id, id);
            let announced = matches!(last.kind, SyncOpKind::InsertItem { .. });
            assert_eq!(announced, seq == 30, "{seq}");
        }

        let erase = |store: &mut ShelfStore, seq: i64| {
            let report = store.erase_item(id_of(store, seq), &clock).unwrap();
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
        let id_of = |seq: i64| -> ItemId {
            let sql = "SELECT id FROM items WHERE seq = ?1";
            let id: String = conn.query_row(sql, [seq], |r| r.get(0)).unwrap();
            id.parse().unwrap()
        };
        let state = |seq: i64, origin: &str, by: &str| {
            let id = id_of(seq).to_string();
            conn.execute(
                "UPDATE items SET origin_device = ?1 WHERE seq = ?2",
                params![origin, seq],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO item_sync_state VALUES (?1, 9, 0, ?2)",
                params![id, by],
            )
            .unwrap();
        };
        let star = |seq: i64| {
            let op = SyncOp {
                op_id: ItemId::from_unix_ms(9, [seq as u8; 10]),
                hlc: Hlc::new(9, 0, DeviceId::new("mac")),
                item_id: id_of(seq),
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
        };
        // Imported and then starred here, received, and received and then starred here.
        state(10, LEGACY_ORIGIN, "mac");
        star(10);
        state(12, "linux:1", "linux:1");
        state(13, "linux:1", "mac");
        star(13);
        // Received from a machine that went by the same name as this one.
        state(14, LEGACY_ORIGIN, "mac:2");
        let ids = [10, 12, 13, 14].map(id_of);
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
        assert_eq!(announced, [ids[0]]);
        let config = StoreConfig::new(dirs[1].path().to_path_buf());
        let mut other = ShelfStore::open(&config, DeviceId::new("linux")).unwrap();
        other
            .apply_remote_sync_ops_batch(&ops, &[], &clock)
            .unwrap();
        let there = other.get_item(ids[0]).unwrap();
        assert!(there.is_some_and(|item| item.is_saved));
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
}
