//! On-demand OCR cache (`item_ocr`) sidecar API.
//!
//! Keeps original `items.search_text` in `base_search_text` so OCR text can be swapped, upgraded
//! to a newer model, or cleared cleanly while keeping `items_fts` updated atomically via the
//! existing `items_au` trigger. Capture never reads or writes `item_ocr`.

use std::fs::File;
use std::io::{BufRead, BufReader, Read};

use rusqlite::{OptionalExtension, TransactionBehavior, params};
use serde::{Deserialize, Serialize};
use shelf_core::hash_bytes;
use shelf_protocol::{ContentHash, ItemId, RepresentationMeta};

use crate::StoreError;
use crate::blobs::ZSTD_MAGIC;
use crate::db::{ShelfStore, lossy_text, to_i64};

/// Maximum UTF-8 byte length persisted per clip in `item_ocr.ocr_text`.
pub const MAX_OCR_TEXT_BYTES: usize = 64 * 1024;
/// Maximum decompressed or raw image blob size returned by [`ShelfStore::read_image_blob_bytes`].
pub const MAX_IMAGE_BLOB_BYTES: usize = 64 * 1024 * 1024;

/// Cached OCR text and model metadata for a single image clip.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OcrRecord {
    pub item_id: ItemId,
    pub content_hash: String,
    pub model_name: String,
    pub model_version: String,
    pub base_search_text: String,
    pub ocr_text: String,
    pub word_count: u32,
    pub indexed_at_ms: u64,
}

/// Active image clip awaiting OCR with its best locally available image representation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OcrPendingImage {
    pub item_id: ItemId,
    pub content_hash: String,
    pub blob_hash: ContentHash,
    pub uti: String,
    pub byte_size: u64,
    pub recency: i64,
}

/// Summary counts of OCR coverage for the active image corpus.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct OcrStats {
    pub total_images: u64,
    pub indexed_current_model: u64,
    pub indexed_other_model: u64,
    pub pending_local: u64,
    pub pending_remote: u64,
    pub total_words: u64,
}

fn image_rep_rank(rep: &RepresentationMeta) -> Option<u8> {
    let uti = rep.uti.to_ascii_lowercase();
    let mime = rep.mime.to_ascii_lowercase();
    if uti.contains("png") || mime == "image/png" {
        Some(0)
    } else if uti.contains("jpeg") || uti.contains("jpg") || mime == "image/jpeg" {
        Some(1)
    } else if uti.contains("webp") || mime == "image/webp" {
        Some(2)
    } else if uti.contains("tiff") || mime == "image/tiff" {
        Some(3)
    } else if uti.contains("bmp") || mime == "image/bmp" {
        Some(4)
    } else if uti.contains("gif") || mime == "image/gif" {
        Some(5)
    } else if mime.starts_with("image/")
        || uti.starts_with("public.heic")
        || uti.starts_with("public.heif")
    {
        Some(6)
    } else {
        None
    }
}

fn select_local_image_rep(
    store: &ShelfStore,
    representations_json: &str,
) -> Result<Option<RepresentationMeta>, StoreError> {
    let Ok(reps) = serde_json::from_str::<Vec<RepresentationMeta>>(representations_json) else {
        return Ok(None);
    };
    let mut ranked: Vec<(u8, &RepresentationMeta)> = reps
        .iter()
        .filter_map(|rep| image_rep_rank(rep).map(|rank| (rank, rep)))
        .collect();
    ranked.sort_by_key(|(rank, _)| *rank);
    for (_, rep) in ranked {
        if store.has_stored_blob(rep.blob_hash)? {
            return Ok(Some(rep.clone()));
        }
    }
    Ok(None)
}

fn bound_ocr_text(raw: &str) -> &str {
    let trimmed = raw.trim();
    if trimmed.len() <= MAX_OCR_TEXT_BYTES {
        return trimmed;
    }
    trimmed[..trimmed.floor_char_boundary(MAX_OCR_TEXT_BYTES)].trim_end()
}

impl ShelfStore {
    /// Lists up to `limit` active image clips (newest `recency` first, strictly older than
    /// `before_recency` when provided) that have a local image blob and do not yet have an
    /// `item_ocr` row matching `(content_hash, model_name, model_version)`.
    pub fn list_unindexed_images(
        &self,
        model_name: &str,
        model_version: &str,
        before_recency: Option<i64>,
        limit: usize,
    ) -> Result<Vec<OcrPendingImage>, StoreError> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        let mut stmt = self.conn.prepare_cached(
            "SELECT i.id, i.content_hash, i.representations_json, i.recency
             FROM items i
             LEFT JOIN item_ocr o ON o.item_seq = i.seq
             WHERE i.deleted_at_ms IS NULL
               AND i.kind = 'image'
               AND (?3 IS NULL OR i.recency < ?3)
               AND (
                   o.item_seq IS NULL
                   OR o.content_hash <> i.content_hash
                   OR o.model_name <> ?1
                   OR o.model_version <> ?2
               )
             ORDER BY i.recency DESC",
        )?;
        let mut rows = stmt.query(params![model_name, model_version, before_recency])?;
        let mut pending = Vec::new();
        while let Some(row) = rows.next()? {
            if pending.len() >= limit {
                break;
            }
            let id_str = lossy_text(row, 0)?;
            let Ok(item_id) = id_str.parse::<ItemId>() else {
                continue;
            };
            let content_hash = lossy_text(row, 1)?;
            let reps_json = lossy_text(row, 2)?;
            let recency: i64 = row.get(3)?;
            let Some(best) = select_local_image_rep(self, &reps_json)? else {
                continue;
            };
            pending.push(OcrPendingImage {
                item_id,
                content_hash,
                blob_hash: best.blob_hash,
                uti: best.uti,
                byte_size: best.byte_size,
                recency,
            });
        }
        Ok(pending)
    }

    /// Stores OCR text for an active image clip inside an `IMMEDIATE` transaction, updating
    /// `items.search_text` (and thus `items_fts` via trigger) while preserving `base_search_text`.
    ///
    /// Returns `Ok(false)` if the item is missing, erased, not an image, or its `content_hash`
    /// changed since the image was queued. Empty OCR output is still recorded so blank images or
    /// photos are not re-processed on every pass.
    pub fn set_item_ocr(
        &mut self,
        item_id: ItemId,
        content_hash: &str,
        model_name: &str,
        model_version: &str,
        ocr_text: &str,
        indexed_at_ms: u64,
    ) -> Result<bool, StoreError> {
        let id_str = item_id.to_string();
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let row: Option<(i64, String, String)> = tx
            .prepare_cached(
                "SELECT seq, search_text, content_hash
                 FROM items
                 WHERE id = ?1 AND deleted_at_ms IS NULL AND kind = 'image'",
            )?
            .query_row(params![id_str], |r| {
                Ok((r.get(0)?, lossy_text(r, 1)?, lossy_text(r, 2)?))
            })
            .optional()?;
        let Some((seq, current_search_text, row_hash)) = row else {
            return Ok(false);
        };
        if row_hash != content_hash {
            return Ok(false);
        }

        let existing_base: Option<String> = tx
            .prepare_cached("SELECT base_search_text FROM item_ocr WHERE item_seq = ?1")?
            .query_row(params![seq], |r| lossy_text(r, 0))
            .optional()?;
        let base_search_text = existing_base.unwrap_or_else(|| current_search_text.clone());

        let clean_ocr = bound_ocr_text(ocr_text);
        let word_count = i64::try_from(clean_ocr.split_whitespace().count()).unwrap_or(i64::MAX);

        tx.prepare_cached(
            "INSERT INTO item_ocr (
                 item_seq, item_id, content_hash, model_name, model_version,
                 base_search_text, ocr_text, word_count, indexed_at_ms
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
             ON CONFLICT(item_seq) DO UPDATE SET
                 item_id = excluded.item_id,
                 content_hash = excluded.content_hash,
                 model_name = excluded.model_name,
                 model_version = excluded.model_version,
                 base_search_text = excluded.base_search_text,
                 ocr_text = excluded.ocr_text,
                 word_count = excluded.word_count,
                 indexed_at_ms = excluded.indexed_at_ms",
        )?
        .execute(params![
            seq,
            id_str,
            content_hash,
            model_name,
            model_version,
            base_search_text,
            clean_ocr,
            word_count,
            to_i64(indexed_at_ms),
        ])?;

        let combined = if clean_ocr.is_empty() {
            base_search_text
        } else if base_search_text.trim().is_empty() {
            clean_ocr.to_owned()
        } else {
            format!("{base_search_text}\n{clean_ocr}")
        };
        if combined != current_search_text {
            tx.prepare_cached("UPDATE items SET search_text = ?1 WHERE seq = ?2")?
                .execute(params![combined, seq])?;
        }
        tx.commit()?;
        Ok(true)
    }

    /// Reads the cached OCR record for `item_id`, if any.
    pub fn get_item_ocr(&self, item_id: ItemId) -> Result<Option<OcrRecord>, StoreError> {
        let id_str = item_id.to_string();
        let row = self
            .conn
            .prepare_cached(
                "SELECT item_id, content_hash, model_name, model_version,
                        base_search_text, ocr_text, word_count, indexed_at_ms
                 FROM item_ocr
                 WHERE item_id = ?1",
            )?
            .query_row(params![id_str], |r| {
                let raw_id = lossy_text(r, 0)?;
                let parsed_id = raw_id.parse::<ItemId>().unwrap_or(item_id);
                let word_count_i64: i64 = r.get(6)?;
                let indexed_i64: i64 = r.get(7)?;
                Ok(OcrRecord {
                    item_id: parsed_id,
                    content_hash: lossy_text(r, 1)?,
                    model_name: lossy_text(r, 2)?,
                    model_version: lossy_text(r, 3)?,
                    base_search_text: lossy_text(r, 4)?,
                    ocr_text: lossy_text(r, 5)?,
                    word_count: u32::try_from(word_count_i64.max(0)).unwrap_or(u32::MAX),
                    indexed_at_ms: u64::try_from(indexed_i64.max(0)).unwrap_or(0),
                })
            })
            .optional()?;
        Ok(row)
    }

    /// Computes OCR coverage statistics across all active image clips.
    pub fn ocr_stats(&self, model_name: &str, model_version: &str) -> Result<OcrStats, StoreError> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT i.content_hash, i.representations_json,
                    o.content_hash, o.model_name, o.model_version, o.word_count
             FROM items i
             LEFT JOIN item_ocr o ON o.item_seq = i.seq
             WHERE i.deleted_at_ms IS NULL AND i.kind = 'image'",
        )?;
        let mut rows = stmt.query([])?;
        let mut stats = OcrStats::default();
        while let Some(row) = rows.next()? {
            stats.total_images += 1;
            let item_hash = lossy_text(row, 0)?;
            let reps_json = lossy_text(row, 1)?;
            let o_hash: Option<String> = row.get(2)?;
            let o_model: Option<String> = row.get(3)?;
            let o_version: Option<String> = row.get(4)?;
            let o_words: Option<i64> = row.get(5)?;

            let is_current = o_hash.as_deref() == Some(item_hash.as_str())
                && o_model.as_deref() == Some(model_name)
                && o_version.as_deref() == Some(model_version);
            if is_current {
                stats.indexed_current_model += 1;
                stats.total_words += u64::try_from(o_words.unwrap_or(0).max(0)).unwrap_or(0);
            } else {
                if o_hash.is_some() {
                    stats.indexed_other_model += 1;
                }
                if select_local_image_rep(self, &reps_json)?.is_some() {
                    stats.pending_local += 1;
                } else {
                    stats.pending_remote += 1;
                }
            }
        }
        Ok(stats)
    }

    /// Restores `items.search_text = base_search_text` and deletes matching rows from `item_ocr`
    /// in a single transaction, keeping `items_fts` clean via trigger.
    pub fn clear_ocr_cache(
        &mut self,
        only_model: Option<(&str, &str)>,
    ) -> Result<usize, StoreError> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let targets: Vec<(i64, String)> = match only_model {
            Some((model_name, model_version)) => tx
                .prepare_cached(
                    "SELECT item_seq, base_search_text
                     FROM item_ocr
                     WHERE model_name = ?1 AND model_version = ?2",
                )?
                .query_map(params![model_name, model_version], |r| {
                    Ok((r.get(0)?, lossy_text(r, 1)?))
                })?
                .collect::<Result<_, _>>()?,
            None => tx
                .prepare_cached("SELECT item_seq, base_search_text FROM item_ocr")?
                .query_map([], |r| Ok((r.get(0)?, lossy_text(r, 1)?)))?
                .collect::<Result<_, _>>()?,
        };
        let mut restore = tx.prepare_cached(
            "UPDATE items SET search_text = ?1 WHERE seq = ?2 AND search_text <> ?1",
        )?;
        for (seq, base) in &targets {
            restore.execute(params![base, seq])?;
        }
        drop(restore);
        let deleted = match only_model {
            Some((model_name, model_version)) => tx
                .prepare_cached(
                    "DELETE FROM item_ocr WHERE model_name = ?1 AND model_version = ?2",
                )?
                .execute(params![model_name, model_version])?,
            None => tx.prepare_cached("DELETE FROM item_ocr")?.execute([])?,
        };
        tx.commit()?;
        Ok(deleted)
    }

    /// Reads image blob bytes from `inline_blobs` or `blobs/`, decompressing Zstd frames when the
    /// stored bytes start with [`ZSTD_MAGIC`] and capping output at [`MAX_IMAGE_BLOB_BYTES`].
    pub fn read_image_blob_bytes(&self, hash: &ContentHash) -> Result<Option<Vec<u8>>, StoreError> {
        if let Some(bytes) = self.get_inline_blob(*hash)? {
            return Ok(Some(bytes));
        }
        if !self.blobs().has_blob(*hash) {
            return Ok(None);
        }
        let path = self.blobs().blob_path(*hash);
        let file = File::open(&path)?;
        let mut reader = BufReader::new(file);
        let is_zstd = reader.fill_buf()?.starts_with(&ZSTD_MAGIC);
        let cap = MAX_IMAGE_BLOB_BYTES.saturating_add(1);
        let mut out = Vec::new();
        if is_zstd {
            let decoder = zstd::stream::Decoder::with_buffer(reader)
                .map_err(|e| StoreError::Compression(e.to_string()))?;
            decoder
                .take(cap as u64)
                .read_to_end(&mut out)
                .map_err(|e| StoreError::Compression(e.to_string()))?;
            if out.len() > MAX_IMAGE_BLOB_BYTES {
                return Err(StoreError::Compression(format!(
                    "image blob exceeded {MAX_IMAGE_BLOB_BYTES} byte limit"
                )));
            }
            Ok(Some(out))
        } else {
            reader.take(cap as u64).read_to_end(&mut out)?;
            if out.len() > MAX_IMAGE_BLOB_BYTES {
                return Err(StoreError::Compression(format!(
                    "image blob exceeded {MAX_IMAGE_BLOB_BYTES} byte limit"
                )));
            }
            if hash_bytes(&out) != *hash {
                return Err(StoreError::Compression(
                    "stored blob failed integrity check".to_owned(),
                ));
            }
            Ok(Some(out))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tests::{browser, capture, erase, files_containing, open, png, rep, text};
    use shelf_core::{Clock, FakeClock, ParsedQuery};

    const CANARY: &str = "OCRCANARY_X9Q7Z2";

    fn store_image(
        store: &mut ShelfStore,
        seed: u32,
        clock: &FakeClock,
    ) -> shelf_protocol::ClipItem {
        clock.advance(1_000);
        capture(
            store,
            &[vec![rep("public.png", png(seed))]],
            Some(&browser()),
            clock,
        )
    }

    #[test]
    fn ocr_round_trip_updates_fts_preserves_base_and_handles_clear() {
        let dir = tempfile::tempdir().unwrap();
        let clock = FakeClock::new(1_766_586_000_000);
        let mut store = open(dir.path(), "mac");

        let img = store_image(&mut store, 1, &clock);
        let orig_search: String = store
            .conn
            .query_row(
                "SELECT search_text FROM items WHERE id = ?1",
                params![img.id.to_string()],
                |r| r.get(0),
            )
            .unwrap();
        let content_hash: String = store
            .conn
            .query_row(
                "SELECT content_hash FROM items WHERE id = ?1",
                params![img.id.to_string()],
                |r| r.get(0),
            )
            .unwrap();

        let pending = store
            .list_unindexed_images("apple-vision-accurate", "v1", None, 10)
            .unwrap();
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].item_id, img.id);

        let raw_bytes = store
            .read_image_blob_bytes(&pending[0].blob_hash)
            .unwrap()
            .unwrap();
        assert!(raw_bytes.starts_with(b"\x89PNG\r\n\x1a\n"));

        let saved = store
            .set_item_ocr(
                img.id,
                &content_hash,
                "apple-vision-accurate",
                "v1",
                &format!("Invoice total {CANARY} due Friday"),
                1_766_586_010_000,
            )
            .unwrap();
        assert!(saved);

        let rec = store.get_item_ocr(img.id).unwrap().unwrap();
        assert_eq!(rec.base_search_text, orig_search);
        assert_eq!(rec.word_count, 5);
        assert_eq!(rec.model_name, "apple-vision-accurate");

        let hits = store.search(&ParsedQuery::parse(CANARY), 10, 0).unwrap();
        assert_eq!(hits.items.len(), 1);
        assert_eq!(hits.items[0].id, img.id);

        // No longer pending for same model, pending for a newer version.
        assert!(
            store
                .list_unindexed_images("apple-vision-accurate", "v1", None, 10)
                .unwrap()
                .is_empty()
        );
        let stats = store.ocr_stats("apple-vision-accurate", "v1").unwrap();
        assert_eq!(stats.total_images, 1);
        assert_eq!(stats.indexed_current_model, 1);
        assert_eq!(stats.pending_local, 0);
        assert_eq!(stats.total_words, 5);

        let stats_v2 = store.ocr_stats("apple-vision-accurate", "v2").unwrap();
        assert_eq!(stats_v2.indexed_current_model, 0);
        assert_eq!(stats_v2.indexed_other_model, 1);
        assert_eq!(stats_v2.pending_local, 1);

        // Clearing restores base search text and removes OCR text from FTS.
        let cleared = store
            .clear_ocr_cache(Some(("apple-vision-accurate", "v1")))
            .unwrap();
        assert_eq!(cleared, 1);
        assert!(store.get_item_ocr(img.id).unwrap().is_none());
        let after_clear: String = store
            .conn
            .query_row(
                "SELECT search_text FROM items WHERE id = ?1",
                params![img.id.to_string()],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(after_clear, orig_search);
        let hits = store.search(&ParsedQuery::parse(CANARY), 10, 0).unwrap();
        assert!(hits.items.is_empty());
    }

    #[test]
    fn empty_ocr_and_stale_hash_behave_cleanly() {
        let dir = tempfile::tempdir().unwrap();
        let clock = FakeClock::new(1_766_586_000_000);
        let mut store = open(dir.path(), "mac");

        let img = store_image(&mut store, 2, &clock);
        let content_hash: String = store
            .conn
            .query_row(
                "SELECT content_hash FROM items WHERE id = ?1",
                params![img.id.to_string()],
                |r| r.get(0),
            )
            .unwrap();

        // Wrong content hash is refused cleanly.
        assert!(
            !store
                .set_item_ocr(img.id, "deadbeef", "m", "v1", "should not write", 1)
                .unwrap()
        );

        // Empty OCR marks the image processed so it won't loop forever.
        assert!(
            store
                .set_item_ocr(img.id, &content_hash, "m", "v1", "   ", 2)
                .unwrap()
        );
        assert!(
            store
                .list_unindexed_images("m", "v1", None, 10)
                .unwrap()
                .is_empty()
        );
        assert_eq!(store.get_item_ocr(img.id).unwrap().unwrap().word_count, 0);

        // Truncates cleanly on UTF-8 boundary when over MAX_OCR_TEXT_BYTES.
        let huge = "é".repeat(MAX_OCR_TEXT_BYTES);
        assert!(
            store
                .set_item_ocr(img.id, &content_hash, "m", "v2", &huge, 3)
                .unwrap()
        );
        let rec = store.get_item_ocr(img.id).unwrap().unwrap();
        assert!(rec.ocr_text.len() <= MAX_OCR_TEXT_BYTES);
    }

    #[test]
    fn erase_scrubs_ocr_canary_from_every_file() {
        let dir = tempfile::tempdir().unwrap();
        let clock = FakeClock::new(1_766_586_000_000);
        let mut store = open(dir.path(), "mac");

        for i in 0..30 {
            clock.advance(1_000);
            capture(
                &mut store,
                &[vec![text(&format!(
                    "ordinary neighbor note {i} alpha beta"
                ))]],
                Some(&browser()),
                &clock,
            );
        }
        let img = store_image(&mut store, 7, &clock);
        let content_hash: String = store
            .conn
            .query_row(
                "SELECT content_hash FROM items WHERE id = ?1",
                params![img.id.to_string()],
                |r| r.get(0),
            )
            .unwrap();
        for i in 30..60 {
            clock.advance(1_000);
            capture(
                &mut store,
                &[vec![text(&format!(
                    "ordinary neighbor note {i} gamma delta"
                ))]],
                Some(&browser()),
                &clock,
            );
        }

        assert!(
            store
                .set_item_ocr(
                    img.id,
                    &content_hash,
                    "apple-vision-accurate",
                    "v1",
                    &format!("screenshot holding {CANARY} confidential"),
                    clock.now_unix_ms(),
                )
                .unwrap()
        );
        let hits = store.search(&ParsedQuery::parse(CANARY), 10, 0).unwrap();
        assert_eq!(hits.items.len(), 1);
        assert_eq!(hits.items[0].id, img.id);

        erase(&mut store, img.id, &clock);

        let left = files_containing(dir.path(), &[CANARY.as_bytes().to_vec()]);
        assert!(
            left.is_empty(),
            "OCR canary still present in files after erase: {left:?}"
        );
    }

    #[test]
    fn list_unindexed_images_advances_cursor_strictly_and_ranks_heif() {
        let dir = tempfile::tempdir().unwrap();
        let clock = FakeClock::new(1_766_586_000_000);
        let mut store = open(dir.path(), "mac");

        let img1 = store_image(&mut store, 11, &clock);
        let img2 = store_image(&mut store, 12, &clock);
        let img3 = store_image(&mut store, 13, &clock);

        let first = store.list_unindexed_images("m", "v1", None, 2).unwrap();
        assert_eq!(first.len(), 2);
        assert_eq!(first[0].item_id, img3.id);
        assert_eq!(first[1].item_id, img2.id);
        assert!(first[0].recency > first[1].recency);

        let second = store
            .list_unindexed_images("m", "v1", Some(first[1].recency), 2)
            .unwrap();
        assert_eq!(second.len(), 1);
        assert_eq!(second[0].item_id, img1.id);

        let third = store
            .list_unindexed_images("m", "v1", Some(second[0].recency), 2)
            .unwrap();
        assert!(third.is_empty());

        let heif_rep = RepresentationMeta {
            uti: "public.heif".to_owned(),
            mime: "application/octet-stream".to_owned(),
            blob_hash: hash_bytes(b"\x00\x00\x00\x18ftypheif"),
            byte_size: 12,
            item_index: 0,
        };
        assert_eq!(image_rep_rank(&heif_rep), Some(6));
    }

    #[test]
    fn empty_base_search_text_avoids_leading_newline() {
        let dir = tempfile::tempdir().unwrap();
        let clock = FakeClock::new(1_766_586_000_000);
        let mut store = open(dir.path(), "mac");

        let img = store_image(&mut store, 21, &clock);
        let content_hash: String = store
            .conn
            .query_row(
                "SELECT content_hash FROM items WHERE id = ?1",
                params![img.id.to_string()],
                |r| r.get(0),
            )
            .unwrap();
        store
            .conn
            .execute(
                "UPDATE items SET search_text = '' WHERE id = ?1",
                params![img.id.to_string()],
            )
            .unwrap();

        assert!(
            store
                .set_item_ocr(
                    img.id,
                    &content_hash,
                    "m",
                    "v1",
                    "hello ocr",
                    clock.now_unix_ms()
                )
                .unwrap()
        );
        let after: String = store
            .conn
            .query_row(
                "SELECT search_text FROM items WHERE id = ?1",
                params![img.id.to_string()],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(after, "hello ocr");
    }

    #[test]
    fn sync_hydration_and_announcement_never_leak_local_ocr_text() {
        const SECRET: &str = "LOCAL_OCR_SECRET_TOKEN";
        let dir = tempfile::tempdir().unwrap();
        let clock = FakeClock::new(1_766_586_000_000);
        let mut store = open(dir.path(), "mac");

        let img = store_image(&mut store, 31, &clock);
        let id_str = img.id.to_string();
        let (orig_search, content_hash): (String, String) = store
            .conn
            .query_row(
                "SELECT search_text, content_hash FROM items WHERE id = ?1",
                params![id_str],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert!(!orig_search.contains(SECRET));

        // Simulate an untold local clip (e.g. imported before sync).
        store
            .conn
            .execute("DELETE FROM sync_ops WHERE item_id = ?1", params![id_str])
            .unwrap();

        assert!(
            store
                .set_item_ocr(
                    img.id,
                    &content_hash,
                    "apple-vision-accurate",
                    "v1",
                    &format!("sensitive screenshot {SECRET}"),
                    clock.now_unix_ms(),
                )
                .unwrap()
        );

        // Local FTS search finds the OCR token.
        assert_eq!(
            store
                .search(&ParsedQuery::parse(SECRET), 10, 0)
                .unwrap()
                .items
                .len(),
            1
        );

        // 1. Backfill hydration must emit base_search_text, never OCR text.
        store.backfill_sync_ops(&clock, None, false).unwrap();
        let ops = store.sync_ops_for_peer_since(0, None, 10).unwrap();
        assert_eq!(ops.len(), 1);
        match &ops[0].1.kind {
            shelf_protocol::SyncOpKind::InsertItem { item } => {
                assert_eq!(item.search_text, orig_search);
                assert!(!item.search_text.contains(SECRET));
            }
            other => panic!("expected InsertItem from backfill, got {other:?}"),
        }

        // 2. Late announcement (starring an untold local item) must emit base_search_text.
        store
            .conn
            .execute("DELETE FROM sync_ops WHERE item_id = ?1", params![id_str])
            .unwrap();
        store.set_saved(img.id, true, &clock).unwrap();
        let ops = store.sync_ops_for_peer_since(0, None, 10).unwrap();
        assert_eq!(ops.len(), 1);
        match &ops[0].1.kind {
            shelf_protocol::SyncOpKind::InsertItem { item } => {
                assert_eq!(item.search_text, orig_search);
                assert!(!item.search_text.contains(SECRET));
            }
            other => panic!("expected InsertItem from announcement, got {other:?}"),
        }

        // 3. Relay hydration must emit base_search_text, never OCR text.
        store
            .conn
            .execute("DELETE FROM sync_ops WHERE item_id = ?1", params![id_str])
            .unwrap();
        store
            .conn
            .execute(
                "INSERT INTO sync_ops (
                     op_id, hlc_wall_ms, hlc_counter, hlc_device, item_id, op_kind, payload_json, created_at_ms
                 ) VALUES (?1, ?2, 0, 'peer-a', ?3, 'relay_item', '', ?2)",
                params![
                    ItemId::from_unix_ms(clock.now_unix_ms(), [9u8; 10]).to_string(),
                    to_i64(clock.now_unix_ms()),
                    id_str
                ],
            )
            .unwrap();
        let ops = store.sync_ops_for_peer_since(0, None, 10).unwrap();
        assert_eq!(ops.len(), 1);
        match &ops[0].1.kind {
            shelf_protocol::SyncOpKind::InsertItem { item } => {
                assert_eq!(item.search_text, orig_search);
                assert!(!item.search_text.contains(SECRET));
            }
            other => panic!("expected InsertItem from relay_item, got {other:?}"),
        }
    }
}
