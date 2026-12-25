//! End-to-end read-only Paste.app importer into `shelf-store`.

use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::time::{SystemTime, UNIX_EPOCH};

use rusqlite::{Connection, OpenFlags};
use serde::{Deserialize, Serialize};
use shelf_core::{ClassificationInput, Clock, classify, hash_bytes};
use shelf_protocol::{
    ClipItem, DeviceId, FileMeta, ItemDetails, ItemId, RepresentationMeta, SourceAppMeta,
};
use shelf_store::{BlobStore, DedupeMode, SOURCE_URL_UTI, ShelfStore, StagedFile, StoreConfig};

use crate::MigrateError;
use crate::decode::{
    DecodedPasteboardItem, DecodedPreview, decode_pasteboard_items, decode_preview,
    unwrap_core_data_blob,
};
use crate::uti::{
    decode_file_url, decode_filenames_plist, decode_text_bytes, image_uti_priority,
    should_skip_uti, uti_to_mime,
};

/// Seconds between Unix epoch (`1970-01-01`) and Apple Core Data epoch (`2001-01-01`).
const APPLE_EPOCH_OFFSET_SECS: f64 = 978_307_200.0;
/// Batch size for SQLite commits during migration.
const BATCH_SIZE: usize = 1_000;
/// Content held in memory before a batch is written, whatever its length.
const BATCH_BYTES: usize = 64 * 1024 * 1024;

/// Configuration for running a Paste.app migration or dry-run audit.
#[derive(Debug, Clone)]
pub struct MigrateConfig {
    /// Directory containing Paste's `db.sqlite`, `.db_SUPPORT/_EXTERNAL_DATA`, and optional plist.
    pub source_dir: PathBuf,
    /// Destination Shelf store directory (`history.sqlite`, `blobs/`, `thumbs/`).
    pub dest_dir: PathBuf,
    /// Stable device ID stamped onto migrated items.
    pub device_id: DeviceId,
    /// When `true`, decodes and classifies every row without writing anything to `dest_dir`.
    pub dry_run: bool,
}

/// Machine-checked summary emitted after migrating or dry-running a Paste backup.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MigrationReport {
    pub dry_run: bool,
    pub source_items: u64,
    pub imported_items: u64,
    pub deduplicated_items: u64,
    pub decode_errors: u64,
    pub apps_imported: u64,
    pub representations_stored: u64,
    pub thumbnails_generated: u64,
    pub thumbnail_failures: u64,
    pub preferences_imported: bool,
    pub by_kind: BTreeMap<String, u64>,
    pub by_encoding: BTreeMap<String, u64>,
    pub source_bytes: u64,
    pub dest_bytes: u64,
    pub dest_sqlite_bytes: u64,
    pub elapsed_ms: u64,
}

/// Summary emitted after repairing imported file items in place from a Paste backup.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileRepairReport {
    pub scanned_items: u64,
    pub file_items_in_backup: u64,
    pub matched_in_store: u64,
    pub multi_file_repaired: u64,
    pub metadata_repaired: u64,
    pub unchanged: u64,
    pub missing_in_store: u64,
    pub dry_run: bool,
}

/// Runs a read-only migration (or dry-run audit) from a Paste backup directory into `ShelfStore`.
#[expect(
    clippy::disallowed_methods,
    reason = "home(sqlite): read-only access to source Paste SQLite backup"
)]
pub fn migrate_paste_backup(
    config: &MigrateConfig,
    clock: &dyn Clock,
) -> Result<MigrationReport, MigrateError> {
    let start_ms = clock.now_unix_ms();
    let src_db = config.source_dir.join("db.sqlite");
    if !src_db.exists() {
        return Err(MigrateError::MissingSource(src_db));
    }
    let ext_dir = config.source_dir.join(".db_SUPPORT").join("_EXTERNAL_DATA");

    let src_conn = Connection::open_with_flags(
        &src_db,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;

    let mut report = MigrationReport {
        dry_run: config.dry_run,
        source_bytes: dir_size_bytes(&config.source_dir),
        ..Default::default()
    };

    let mut dest_store = if config.dry_run {
        None
    } else {
        Some(ShelfStore::open(
            &StoreConfig::new(config.dest_dir.clone()),
            config.device_id.clone(),
        )?)
    };

    // 1. Load & import all source apps (`ZAPPLICATIONENTITY`) with compact WebP icons.
    let apps_by_pk = load_source_apps(&src_conn, dest_store.as_ref(), clock.now_unix_ms())?;
    report.apps_imported = u64::try_from(apps_by_pk.len()).unwrap_or(0);

    // 2. Import Paste preferences plist into Shelf settings if present.
    if let Some(store) = dest_store.as_ref() {
        let plist_path = config.source_dir.join("com.wiheads.paste-setapp.plist");
        if plist_path.exists() {
            report.preferences_imported = import_paste_preferences(&plist_path, store)?;
        }
    }

    // 3. Stream all `ZITEMENTITY` rows joined with `ZITEMDATAENTITY`.
    let mut stmt = src_conn.prepare(
        "SELECT i.Z_PK, i.ZIDENTIFIER, i.ZRAWTYPE, i.ZCREATEDAT, i.ZTIMESTAMP, i.ZUPDATEDAT,
                i.ZSOURCEAPPLICATION, i.ZTITLE, i.ZRAWPREVIEW, d.ZRAWPASTEBOARDITEMS
         FROM ZITEMENTITY i
         LEFT JOIN ZITEMDATAENTITY d ON i.ZDATA = d.Z_PK
         ORDER BY i.ZTIMESTAMP ASC, i.Z_PK ASC",
    )?;

    let mut batch: Vec<ClipItem> = Vec::with_capacity(BATCH_SIZE);
    let mut files: Vec<StagedFile> = Vec::new();
    let mut pending_thumbs: Vec<(usize, Vec<u8>)> = Vec::new();
    let mut rows = stmt.query([])?;

    while let Some(row) = rows.next()? {
        report.source_items += 1;

        let z_pk: i64 = row.get(0)?;
        let z_ident: String = row.get(1)?;
        let z_raw_type: i64 = row.get(2)?;
        let z_created: Option<f64> = row.get(3)?;
        let z_timestamp: Option<f64> = row.get(4)?;
        let z_updated: Option<f64> = row.get(5)?;
        let z_app_pk: Option<i64> = row.get(6)?;
        let z_title: Option<String> = row.get(7)?;
        let z_preview: Option<Vec<u8>> = row.get(8)?;
        let z_data: Option<Vec<u8>> = row.get(9)?;

        let Some(raw_data) = z_data else {
            report.decode_errors += 1;
            continue;
        };

        let unwrapped = match unwrap_core_data_blob(&raw_data, &ext_dir) {
            Ok(b) => b,
            Err(_) => {
                report.decode_errors += 1;
                continue;
            }
        };
        let (pb_items, encoding) = match decode_pasteboard_items(&unwrapped) {
            Ok(decoded) => decoded,
            Err(_) => {
                report.decode_errors += 1;
                continue;
            }
        };
        *report
            .by_encoding
            .entry(encoding.as_str().to_owned())
            .or_insert(0) += 1;

        let preview = match z_preview.as_deref() {
            Some(raw_prev) => match unwrap_core_data_blob(raw_prev, &ext_dir) {
                Ok(unwrapped_prev) => decode_preview(&unwrapped_prev).ok().flatten(),
                Err(_) => None,
            },
            None => None,
        };

        let created_at_ms = core_data_ts_to_unix_ms(z_created.or(z_timestamp).unwrap_or(0.0));
        let latest_ts = z_timestamp.or(z_created).unwrap_or(0.0);
        let updated_raw = z_updated.map_or(latest_ts, |u| u.max(latest_ts));
        let updated_at_ms = core_data_ts_to_unix_ms(updated_raw).max(created_at_ms);

        let item_id = deterministic_item_id(&z_ident, created_at_ms, z_pk);
        let source_app = z_app_pk.and_then(|pk| apps_by_pk.get(&pk)).cloned();

        let (item, thumb_image_bytes) = build_clip_item(
            item_id,
            created_at_ms,
            updated_at_ms,
            &config.device_id,
            z_raw_type,
            z_title,
            source_app,
            &pb_items,
            preview.as_ref(),
            dest_store.as_ref().map(|store| (store.blobs(), &mut files)),
        )?;

        *report
            .by_kind
            .entry(item.kind.as_str().to_owned())
            .or_insert(0) += 1;
        report.representations_stored += item.representations.len() as u64;

        let idx = batch.len();
        batch.push(item);
        if let Some(img_bytes) = thumb_image_bytes
            && !config.dry_run
        {
            pending_thumbs.push((idx, img_bytes));
        }

        let held: usize = files.iter().map(StagedFile::stored_len).sum();
        if batch.len() >= BATCH_SIZE || held >= BATCH_BYTES {
            flush_batch(
                &mut batch,
                &mut files,
                &mut pending_thumbs,
                dest_store.as_mut(),
                clock,
                &mut report,
            )?;
        }
    }

    if !batch.is_empty() {
        flush_batch(
            &mut batch,
            &mut files,
            &mut pending_thumbs,
            dest_store.as_mut(),
            clock,
            &mut report,
        )?;
    }

    if let Some(store) = dest_store.as_ref() {
        store.trim_memory()?;
        report.dest_sqlite_bytes = fs::metadata(store.db_path()).map_or(0, |m| m.len());
        report.dest_bytes = dir_size_bytes(&config.dest_dir);
    }
    report.elapsed_ms = clock.now_unix_ms().saturating_sub(start_ms);

    Ok(report)
}

/// Generates thumbnails and populates dimensions/formats for any migrated raster image items whose
/// `thumb_hash` is still `None`, picking the highest-priority decodable representation stored in
/// `BlobStore` (`public.png` > `public.jpeg` > `webp` > `gif` > `tiff`).
///
/// Returns `(repaired_count, remaining_non_raster_or_failed)`.
pub fn repair_missing_image_thumbs(
    dest_dir: &Path,
    device_id: DeviceId,
) -> Result<(u64, u64), MigrateError> {
    let mut store = ShelfStore::open(&StoreConfig::new(dest_dir.to_path_buf()), device_id)?;
    let missing = store.list_images_missing_thumbs()?;
    let mut repaired = 0u64;
    let mut skipped = 0u64;

    for item in missing {
        let best_rep = item
            .representations
            .iter()
            .filter(|r| image_uti_priority(&r.uti) > 0)
            .max_by_key(|r| image_uti_priority(&r.uti));
        let Some(rep) = best_rep else {
            skipped += 1;
            continue;
        };
        let Some(raw) = store.content(item.id, rep.blob_hash)? else {
            skipped += 1;
            continue;
        };
        let Ok((thumb, orig_w, orig_h)) = store.blobs().stage_image_thumb(&raw) else {
            skipped += 1;
            continue;
        };
        let (fmt, _, _) = shelf_core::classify::sniff_image_header(&raw, Some(&rep.uti));
        if let ItemDetails::Image(mut meta) = item.details {
            meta.format = fmt;
            meta.width = orig_w;
            meta.height = orig_h;
            meta.byte_size = rep.byte_size;
            meta.thumb_hash = Some(thumb.hash());
            let label = format!("{} · {}×{}", meta.format.label(), meta.width, meta.height);
            let details = ItemDetails::Image(meta);
            if store.update_item_metadata(item.id, &details, Some(&label), &label, &[thumb])? {
                repaired += 1;
            }
        }
    }
    store.trim_memory()?;
    Ok((repaired, skipped))
}

/// Repairs already-imported file items in place using a read-only Paste backup: restores full
/// multi-file lists (`public.file-url`, `NSFilenamesPboardType`, and superset
/// `ZRAWPREVIEW.filePaths`) and populates missing `byte_size`, `modified_at_ms`, and `is_dir`
/// metadata without rewriting blobs or changing any `ItemId`.
#[expect(
    clippy::disallowed_methods,
    reason = "home(sqlite): read-only access to source Paste SQLite backup"
)]
pub fn repair_imported_files(
    source_dir: &Path,
    dest_dir: &Path,
    device_id: DeviceId,
    dry_run: bool,
) -> Result<FileRepairReport, MigrateError> {
    let src_db = source_dir.join("db.sqlite");
    if !src_db.exists() {
        return Err(MigrateError::MissingSource(src_db));
    }
    let ext_dir = source_dir.join(".db_SUPPORT").join("_EXTERNAL_DATA");
    let src_conn = Connection::open_with_flags(
        &src_db,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;

    let mut store = ShelfStore::open(&StoreConfig::new(dest_dir.to_path_buf()), device_id)?;
    let mut report = FileRepairReport {
        dry_run,
        ..Default::default()
    };

    let mut stmt = src_conn.prepare(
        "SELECT Z_PK, ZIDENTIFIER, ZCREATEDAT, ZTIMESTAMP, ZTITLE
         FROM ZITEMENTITY
         ORDER BY ZTIMESTAMP ASC, Z_PK ASC",
    )?;
    let mut blob_stmt = src_conn.prepare(
        "SELECT i.ZRAWPREVIEW, d.ZRAWPASTEBOARDITEMS
         FROM ZITEMENTITY i
         LEFT JOIN ZITEMDATAENTITY d ON i.ZDATA = d.Z_PK
         WHERE i.Z_PK = ?1",
    )?;
    let mut rows = stmt.query([])?;

    while let Some(row) = rows.next()? {
        report.scanned_items += 1;

        let z_pk: i64 = row.get(0)?;
        let z_ident: String = row.get(1)?;
        let z_created: Option<f64> = row.get(2)?;
        let z_timestamp: Option<f64> = row.get(3)?;
        let z_title: Option<String> = row.get(4)?;

        let created_at_ms = core_data_ts_to_unix_ms(z_created.or(z_timestamp).unwrap_or(0.0));
        let item_id = deterministic_item_id(&z_ident, created_at_ms, z_pk);

        let Some(existing) = store.get_item(item_id)? else {
            report.missing_in_store += 1;
            continue;
        };
        let ItemDetails::File(existing_meta) = existing.details else {
            continue;
        };

        report.file_items_in_backup += 1;
        report.matched_in_store += 1;

        let (z_preview, z_data): (Option<Vec<u8>>, Option<Vec<u8>>) =
            blob_stmt.query_row([z_pk], |r| Ok((r.get(0)?, r.get(1)?)))?;

        let pb_items = z_data
            .as_deref()
            .and_then(|raw| unwrap_core_data_blob(raw, &ext_dir).ok())
            .and_then(|unwrapped| decode_pasteboard_items(&unwrapped).ok())
            .map(|(items, _)| items)
            .unwrap_or_default();

        let preview = z_preview
            .as_deref()
            .and_then(|raw| unwrap_core_data_blob(raw, &ext_dir).ok())
            .and_then(|unwrapped| decode_preview(&unwrapped).ok().flatten());

        let mut candidate_paths = extract_file_paths(&pb_items, preview.as_ref());
        if candidate_paths.len() < existing_meta.entries.len() {
            let mut merged = existing_meta
                .entries
                .iter()
                .map(|e| e.path.clone())
                .collect::<Vec<_>>();
            for path in candidate_paths {
                push_unique_path(&mut merged, path);
            }
            candidate_paths = merged;
        }
        if candidate_paths.is_empty() {
            report.unchanged += 1;
            continue;
        }

        let cls = classify(&ClassificationInput {
            plain_text: None,
            explicit_url: None,
            url_title: None,
            file_paths: &candidate_paths,
            image_bytes: None,
            image_hint: None,
        });
        let ItemDetails::File(mut new_meta) = cls.details else {
            report.unchanged += 1;
            continue;
        };
        new_meta.thumb_hash = existing_meta.thumb_hash;
        populate_file_metadata(&mut new_meta, preview.as_ref());

        // Never drop previously populated size/mtime metadata when a file is now missing on disk.
        for entry in &mut new_meta.entries {
            if let Some(old) = existing_meta.entries.iter().find(|e| e.path == entry.path) {
                if entry.byte_size.is_none() {
                    entry.byte_size = old.byte_size;
                }
                if entry.modified_at_ms.is_none() {
                    entry.modified_at_ms = old.modified_at_ms;
                }
                if !entry.is_dir && old.is_dir && fs::metadata(&entry.path).is_err() {
                    entry.is_dir = true;
                }
            }
        }

        let has_more_entries = new_meta.entries.len() > existing_meta.entries.len();
        let filled_metadata = new_meta.entries.iter().any(|new_e| {
            existing_meta
                .entries
                .iter()
                .find(|old_e| old_e.path == new_e.path)
                .is_some_and(|old_e| {
                    (old_e.byte_size.is_none() && new_e.byte_size.is_some())
                        || (old_e.modified_at_ms.is_none() && new_e.modified_at_ms.is_some())
                        || (!old_e.is_dir && new_e.is_dir)
                })
        });

        if !has_more_entries && !filled_metadata {
            report.unchanged += 1;
            continue;
        }

        if has_more_entries {
            report.multi_file_repaired += 1;
        } else {
            report.metadata_repaired += 1;
        }

        if !dry_run {
            let new_details = ItemDetails::File(new_meta);
            let updated_title = if has_more_entries {
                z_title.filter(|t| !t.trim().is_empty()).or(cls.title)
            } else {
                existing.title
            };
            let updated_preview = if has_more_entries {
                cls.preview_text.as_str()
            } else {
                existing.preview_text.as_str()
            };
            store.update_item_metadata(
                item_id,
                &new_details,
                updated_title.as_deref(),
                updated_preview,
                &[],
            )?;
        }
    }

    store.trim_memory()?;
    Ok(report)
}

fn flush_batch(
    batch: &mut Vec<ClipItem>,
    files: &mut Vec<StagedFile>,
    pending_thumbs: &mut Vec<(usize, Vec<u8>)>,
    dest_store: Option<&mut ShelfStore>,
    clock: &dyn Clock,
    report: &mut MigrationReport,
) -> Result<(), MigrateError> {
    if let Some(store) = dest_store {
        if !pending_thumbs.is_empty() {
            let blobs = store.blobs();
            let results = generate_thumbs_parallel(blobs, pending_thumbs);
            for (idx, res) in results {
                match res {
                    Ok((thumb, orig_w, orig_h)) => {
                        report.thumbnails_generated += 1;
                        if let ItemDetails::Image(meta) = &mut batch[idx].details {
                            meta.thumb_hash = Some(thumb.hash());
                            files.push(thumb);
                            if meta.width == 0 {
                                meta.width = orig_w;
                            }
                            if meta.height == 0 {
                                meta.height = orig_h;
                            }
                            if meta.width > 0 && meta.height > 0 {
                                let label = format!(
                                    "{} · {}×{}",
                                    meta.format.label(),
                                    meta.width,
                                    meta.height
                                );
                                batch[idx].title = Some(label.clone());
                                batch[idx].preview_text = label;
                            }
                        }
                    }
                    Err(_) => {
                        report.thumbnail_failures += 1;
                    }
                }
            }
        }
        let (inserted, deduped) =
            store.insert_batch(batch, files, DedupeMode::PreserveHistory, clock, false)?;
        report.imported_items += inserted;
        report.deduplicated_items += deduped;
    } else {
        report.imported_items += u64::try_from(batch.len()).unwrap_or(0);
    }

    batch.clear();
    files.clear();
    pending_thumbs.clear();
    Ok(())
}

type ThumbOutcome = (
    usize,
    Result<(StagedFile, u32, u32), shelf_store::StoreError>,
);

fn generate_thumbs_parallel(blobs: &BlobStore, jobs: &[(usize, Vec<u8>)]) -> Vec<ThumbOutcome> {
    let workers = std::thread::available_parallelism()
        .map(std::num::NonZeroUsize::get)
        .unwrap_or(4)
        .min(jobs.len().max(1));

    if workers <= 1 || jobs.len() < 4 {
        return jobs
            .iter()
            .map(|(idx, bytes)| (*idx, blobs.stage_image_thumb(bytes)))
            .collect();
    }

    let chunk_size = jobs.len().div_ceil(workers);
    let mut results = Vec::with_capacity(jobs.len());
    std::thread::scope(|scope| {
        let mut handles = Vec::new();
        for chunk in jobs.chunks(chunk_size) {
            handles.push(scope.spawn(move || {
                chunk
                    .iter()
                    .map(|(idx, bytes)| (*idx, blobs.stage_image_thumb(bytes)))
                    .collect::<Vec<_>>()
            }));
        }
        for handle in handles {
            if let Ok(part) = handle.join() {
                results.extend(part);
            }
        }
    });
    results
}

#[allow(clippy::too_many_arguments)]
fn build_clip_item(
    item_id: ItemId,
    created_at_ms: u64,
    updated_at_ms: u64,
    device_id: &DeviceId,
    z_raw_type: i64,
    z_title: Option<String>,
    source_app: Option<SourceAppMeta>,
    pb_items: &[DecodedPasteboardItem],
    preview: Option<&DecodedPreview>,
    mut content: Option<(&BlobStore, &mut Vec<StagedFile>)>,
) -> Result<(ClipItem, Option<Vec<u8>>), MigrateError> {
    let mut plain_text: Option<String> = None;
    let mut explicit_url: Option<String> = None;
    let mut source_url: Option<String> = None;
    let mut image_bytes: Option<Vec<u8>> = None;
    let mut image_hint: Option<String> = None;
    let mut image_priority: u8 = 0;
    let mut representations: Vec<RepresentationMeta> = Vec::new();
    let mut hash_inputs: Vec<u8> = Vec::new();

    for (item_index, pb) in (0u32..).zip(pb_items) {
        for uti in &pb.types {
            let Some(bytes) = pb.data_by_type.get(uti) else {
                continue;
            };
            if should_skip_uti(uti, bytes.len()) {
                continue;
            }

            if plain_text.is_none()
                && matches!(
                    uti.as_str(),
                    "public.utf8-plain-text"
                        | "public.plain-text"
                        | "public.text"
                        | "public.utf16-plain-text"
                        | "public.utf16-external-plain-text"
                        | "com.apple.traditional-mac-plain-text"
                        | "com.trolltech.anymime.text--plain"
                )
            {
                plain_text = decode_text_bytes(uti, bytes);
            }

            if explicit_url.is_none()
                && uti == "public.url"
                && let Some(u) = decode_text_bytes(uti, bytes)
            {
                let trimmed = u.trim();
                if !trimmed.is_empty() {
                    explicit_url = Some(trimmed.to_owned());
                }
            }

            // Where it came from is not part of what it is.
            if uti == SOURCE_URL_UTI {
                if source_url.is_none() {
                    source_url = decode_text_bytes(uti, bytes).map(|u| u.trim().to_owned());
                }
                continue;
            }

            let prio = image_uti_priority(uti);
            if prio > image_priority {
                image_bytes = Some(bytes.clone());
                image_hint = Some(uti.clone());
                image_priority = prio;
            }

            let blob_hash = if let Some((blobs, files)) = &mut content {
                let staged = blobs.stage_blob(bytes)?;
                let hash = staged.hash();
                files.push(staged);
                hash
            } else {
                hash_bytes(bytes)
            };
            hash_inputs.extend_from_slice(&blob_hash.0);
            representations.push(RepresentationMeta {
                uti: uti.clone(),
                mime: uti_to_mime(uti).to_owned(),
                blob_hash,
                byte_size: u64::try_from(bytes.len()).unwrap_or(u64::MAX),
                item_index,
            });
        }
    }

    let file_paths = extract_file_paths(pb_items, preview);

    // Apply structured fallbacks from Paste's preview metadata when pasteboard representations
    // omit plain text, URLs, files, colour hex, or image bytes.
    let mut url_title: Option<String> = None;
    if let Some(prev) = preview {
        if explicit_url.is_none() {
            explicit_url.clone_from(&prev.url);
        }
        url_title.clone_from(&prev.url_name);
        if plain_text.is_none() {
            if let Some(code) = prev.colour_code
                && z_raw_type == 2
            {
                plain_text = Some(format!("#{:06X}", code & 0x00FF_FFFF));
            } else {
                plain_text.clone_from(&prev.text_fallback);
            }
        }
        if image_bytes.is_none() && z_raw_type == 1 {
            image_bytes.clone_from(&prev.image_fallback);
            image_hint = Some("public.png".to_owned());
        }
    }

    // For Paste image items (`ZRAWTYPE=1`), prefer image classification even if an app also placed
    // a short filename or HTML wrapper onto `public.utf8-plain-text`.
    // For Paste colour items (`ZRAWTYPE=2`), Paste recognises bare `RRGGBB` strings (e.g. from
    // Figma without a leading `#`); normalise with `#` for classification while keeping the
    // original raw bytes in `representations` for lossless paste-back.
    let colour_normalised: Option<String> = if z_raw_type == 2 {
        plain_text
            .as_deref()
            .map(str::trim)
            .filter(|t| t.len() == 6 && t.bytes().all(|b| b.is_ascii_hexdigit()))
            .map(|t| format!("#{t}"))
            .or_else(|| {
                preview
                    .and_then(|p| p.colour_code)
                    .map(|code| format!("#{:06X}", code & 0x00FF_FFFF))
            })
    } else {
        None
    };

    let classify_text_input = if z_raw_type == 1 && image_bytes.is_some() {
        None
    } else if let Some(ref c) = colour_normalised {
        Some(c.as_str())
    } else {
        plain_text.as_deref()
    };

    let mut cls = classify(&ClassificationInput {
        plain_text: classify_text_input,
        explicit_url: explicit_url.as_deref(),
        url_title: url_title.as_deref(),
        file_paths: &file_paths,
        image_bytes: image_bytes.as_deref(),
        image_hint: image_hint.as_deref(),
    });

    if let ItemDetails::File(meta) = &mut cls.details {
        populate_file_metadata(meta, preview);
    }

    let content_hash = if !hash_inputs.is_empty() {
        hash_bytes(&hash_inputs)
    } else {
        hash_bytes(cls.search_text.as_bytes())
    };

    let thumb_payload = if cls.kind == shelf_protocol::ContentKind::Image {
        image_bytes
    } else {
        None
    };

    let item = ClipItem {
        id: item_id,
        created_at_ms,
        updated_at_ms,
        origin_device: device_id.clone(),
        kind: cls.kind,
        details: cls.details,
        title: z_title.or(cls.title),
        preview_text: cls.preview_text,
        search_text: cls.search_text,
        content_hash,
        source_app,
        source_url,
        representations,
        is_saved: false,
        is_local_only: false,
        deleted_at_ms: None,
    };

    Ok((item, thumb_payload))
}

fn extract_file_paths(
    pb_items: &[DecodedPasteboardItem],
    preview: Option<&DecodedPreview>,
) -> Vec<String> {
    let mut file_paths = Vec::new();
    for pb in pb_items {
        for uti in &pb.types {
            let Some(bytes) = pb.data_by_type.get(uti) else {
                continue;
            };
            if should_skip_uti(uti, bytes.len()) {
                continue;
            }
            if uti == "public.file-url"
                && let Some(raw_url) = decode_text_bytes(uti, bytes)
            {
                push_unique_path(&mut file_paths, decode_file_url(&raw_url));
            } else if uti == "NSFilenamesPboardType" {
                for path in decode_filenames_plist(bytes) {
                    push_unique_path(&mut file_paths, path);
                }
            }
        }
    }
    if let Some(prev) = preview {
        merge_preview_file_paths(&mut file_paths, &prev.file_paths);
    }
    file_paths
}

fn push_unique_path(paths: &mut Vec<String>, path: String) {
    let trimmed = path.trim_end_matches('\0');
    if trimmed.is_empty() || paths.iter().any(|existing| existing == trimmed) {
        return;
    }
    if trimmed.len() == path.len() {
        paths.push(path);
    } else {
        paths.push(trimmed.to_owned());
    }
}

fn normalize_preview_path(raw: &str) -> String {
    let trimmed = raw.trim_end_matches('\0');
    if trimmed.starts_with("file://") {
        decode_file_url(trimmed)
    } else {
        trimmed.to_owned()
    }
}

fn merge_preview_file_paths(file_paths: &mut Vec<String>, preview_paths: &[String]) {
    if preview_paths.is_empty() {
        return;
    }
    let mut prev_unique = Vec::with_capacity(preview_paths.len());
    for raw in preview_paths {
        push_unique_path(&mut prev_unique, normalize_preview_path(raw));
    }
    if file_paths.is_empty() {
        *file_paths = prev_unique;
        return;
    }
    let prev_is_superset =
        prev_unique.len() > file_paths.len() && file_paths.iter().all(|p| prev_unique.contains(p));
    if prev_is_superset {
        *file_paths = prev_unique;
    } else {
        for p in prev_unique {
            push_unique_path(file_paths, p);
        }
    }
}

fn populate_file_metadata(meta: &mut FileMeta, preview: Option<&DecodedPreview>) {
    for entry in &mut meta.entries {
        if let Ok(sym_meta) = fs::symlink_metadata(&entry.path) {
            let resolved = if sym_meta.file_type().is_symlink() {
                fs::metadata(&entry.path).ok()
            } else {
                Some(sym_meta)
            };
            if let Some(m) = resolved {
                entry.is_dir = m.is_dir();
                if m.is_file() {
                    entry.byte_size = Some(m.len());
                    entry.modified_at_ms = m.modified().ok().and_then(system_time_to_unix_ms);
                }
            }
        }
    }
    if meta.entries.len() == 1
        && meta.entries[0].byte_size.is_none()
        && let Some(total) = preview.and_then(|p| p.files_total_size)
        && total > 0
    {
        meta.entries[0].byte_size = Some(total);
    }
}

fn system_time_to_unix_ms(time: SystemTime) -> Option<u64> {
    let dur = time.duration_since(UNIX_EPOCH).ok()?;
    u64::try_from(dur.as_millis()).ok()
}

fn load_source_apps(
    src_conn: &Connection,
    dest_store: Option<&ShelfStore>,
    now_ms: u64,
) -> Result<HashMap<i64, SourceAppMeta>, MigrateError> {
    let mut stmt = src_conn.prepare(
        "SELECT Z_PK, ZBUNDLEIDENTIFIER, ZNAME, ZRAWCOLOR, ZRAWICON FROM ZAPPLICATIONENTITY",
    )?;
    let mut rows = stmt.query([])?;
    let mut out = HashMap::new();
    while let Some(row) = rows.next()? {
        let pk: i64 = row.get(0)?;
        let bundle_id: String = row.get(1)?;
        let name: String = row.get(2)?;
        let raw_color: Option<i64> = row.get(3)?;
        let raw_icon: Option<Vec<u8>> = row.get(4)?;

        let icon = match (raw_icon.as_deref(), dest_store) {
            (Some(png), Some(store)) if !png.is_empty() => store.blobs().stage_app_icon(png).ok(),
            _ => None,
        };

        let meta = SourceAppMeta {
            bundle_id,
            name,
            accent_argb: raw_color.and_then(|c| u32::try_from(c).ok()),
            icon_hash: icon.as_ref().map(StagedFile::hash),
        };
        if let Some(store) = dest_store {
            store.upsert_app(&meta, icon.as_slice(), now_ms)?;
        }
        out.insert(pk, meta);
    }
    Ok(out)
}

fn import_paste_preferences(plist_path: &Path, store: &ShelfStore) -> Result<bool, MigrateError> {
    let val = plist::Value::from_file(plist_path)
        .map_err(|e| MigrateError::Decode(format!("prefs plist parse failed: {e}")))?;
    let Some(dict) = val.as_dictionary() else {
        return Ok(false);
    };

    if let Some(raw_ignored) = dict
        .get("ignoredBundleIdentifiers")
        .and_then(plist::Value::as_data)
        && let Ok(bundles) = serde_json::from_slice::<Vec<String>>(raw_ignored)
    {
        store.set_setting("ignored_bundles", &bundles)?;
    }
    if let Some(sound) = dict
        .get("isSoundEffectsEnabled")
        .and_then(plist::Value::as_boolean)
    {
        store.set_setting("sound_effects_enabled", &sound)?;
    }
    if let Some(status_item) = dict
        .get("isStatusItemEnabled")
        .and_then(plist::Value::as_boolean)
    {
        store.set_setting("show_menu_bar_icon", &status_item)?;
    }
    store.set_setting("toggle_shortcut", &"cmd+shift+b")?;
    Ok(true)
}

#[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
fn core_data_ts_to_unix_ms(apple_secs: f64) -> u64 {
    let unix_secs = apple_secs + APPLE_EPOCH_OFFSET_SECS;
    if unix_secs <= 0.0 || !unix_secs.is_finite() {
        0
    } else {
        (unix_secs * 1000.0).round() as u64
    }
}

fn deterministic_item_id(z_identifier: &str, created_at_ms: u64, z_pk: i64) -> ItemId {
    if let Ok(parsed) = ItemId::from_str(z_identifier.trim()) {
        return parsed;
    }
    let digest = hash_bytes(format!("{z_identifier}:{z_pk}").as_bytes());
    let mut rand = [0u8; 10];
    rand.copy_from_slice(&digest.0[..10]);
    ItemId::from_unix_ms(created_at_ms, rand)
}

fn dir_size_bytes(dir: &Path) -> u64 {
    let mut total = 0u64;
    let mut stack = vec![dir.to_path_buf()];
    while let Some(curr) = stack.pop() {
        let Ok(entries) = fs::read_dir(&curr) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let Ok(meta) = entry.metadata() else {
                continue;
            };
            if meta.is_dir() {
                stack.push(path);
            } else {
                total = total.saturating_add(meta.len());
            }
        }
    }
    total
}

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::Compression;
    use flate2::write::DeflateEncoder;
    use image::{ImageBuffer, ImageFormat as ImgCrateFormat, Rgba};
    use shelf_core::{FakeClock, ParsedQuery};
    use shelf_protocol::ContentKind;
    use std::io::{Cursor, Write};

    #[expect(
        clippy::disallowed_methods,
        reason = "test fixture constructs a synthetic Paste SQLite DB"
    )]
    fn build_synthetic_paste_backup(dir: &Path) {
        let ext_dir = dir.join(".db_SUPPORT").join("_EXTERNAL_DATA");
        fs::create_dir_all(&ext_dir).unwrap();
        let conn = Connection::open(dir.join("db.sqlite")).unwrap();
        conn.execute_batch(
            "CREATE TABLE ZAPPLICATIONENTITY (
                 Z_PK INTEGER PRIMARY KEY, ZBUNDLEIDENTIFIER VARCHAR, ZNAME VARCHAR,
                 ZRAWCOLOR INTEGER, ZRAWICON BLOB
             );
             CREATE TABLE ZITEMDATAENTITY (
                 Z_PK INTEGER PRIMARY KEY, ZITEM INTEGER, ZRAWPASTEBOARDITEMS BLOB
             );
             CREATE TABLE ZITEMENTITY (
                 Z_PK INTEGER PRIMARY KEY, ZRAWTYPE INTEGER, ZDATA INTEGER,
                 ZSOURCEAPPLICATION INTEGER, ZCREATEDAT TIMESTAMP, ZTIMESTAMP TIMESTAMP,
                 ZUPDATEDAT TIMESTAMP, ZIDENTIFIER VARCHAR, ZTITLE VARCHAR, ZRAWPREVIEW BLOB
             );",
        )
        .unwrap();

        // App icon PNG
        let icon_img = ImageBuffer::from_fn(96, 96, |_, _| Rgba([40u8, 120, 220, 255]));
        let mut icon_png = Cursor::new(Vec::new());
        icon_img
            .write_to(&mut icon_png, ImgCrateFormat::Png)
            .unwrap();
        conn.execute(
            "INSERT INTO ZAPPLICATIONENTITY VALUES (1, 'company.thebrowser.Browser', 'Arc', 4281545523, ?1)",
            [icon_png.into_inner()],
        )
        .unwrap();

        // 1. raw_deflate+json link item with urlName preview
        let link_json = br#"[{"types":["public.utf8-plain-text"],"dataByType":{"public.utf8-plain-text":"aHR0cHM6Ly9mYWlybHljZXJ0YWluLmRldg=="}}]"#;
        let mut enc = DeflateEncoder::new(Vec::new(), Compression::default());
        enc.write_all(link_json).unwrap();
        let mut link_blob = vec![0x01];
        link_blob.extend_from_slice(&enc.finish().unwrap());
        let mut link_prev = vec![0x01];
        link_prev.extend_from_slice(
            br#"{"type":"link","url":"https://fairlycertain.dev","urlName":"Fairly Certain"}"#,
        );

        conn.execute(
            "INSERT INTO ZITEMDATAENTITY VALUES (10, 1, ?1)",
            [link_blob],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO ZITEMENTITY VALUES (1, 4, 10, 1, 788000000.0, 788000010.0, NULL, '550e8400-e29b-41d4-a716-446655440001', NULL, ?1)",
            [link_prev],
        )
        .unwrap();

        // 2. External LZFSE+bplist image item
        let photo = ImageBuffer::from_fn(640, 480, |x, y| {
            Rgba([(x % 256) as u8, (y % 256) as u8, 200, 255])
        });
        let mut photo_png = Cursor::new(Vec::new());
        photo.write_to(&mut photo_png, ImgCrateFormat::Png).unwrap();
        let mut map = plist::Dictionary::new();
        map.insert(
            "public.png".into(),
            plist::Value::Data(photo_png.into_inner()),
        );
        let mut item_dict = plist::Dictionary::new();
        item_dict.insert(
            "types".into(),
            plist::Value::Array(vec![plist::Value::String("public.png".into())]),
        );
        item_dict.insert("dataByType".into(), plist::Value::Dictionary(map));
        let mut bplist_buf = Vec::new();
        plist::Value::Array(vec![plist::Value::Dictionary(item_dict)])
            .to_writer_binary(&mut bplist_buf)
            .unwrap();
        let mut lzfse_buf = Vec::new();
        lzfse_rust::encode_bytes(&bplist_buf, &mut lzfse_buf).unwrap();

        let ext_uuid = "11111111-2222-3333-4444-555555555555";
        fs::write(ext_dir.join(ext_uuid), &lzfse_buf).unwrap();
        let mut ext_ref = vec![0x02];
        ext_ref.extend_from_slice(ext_uuid.as_bytes());
        ext_ref.push(0);

        conn.execute("INSERT INTO ZITEMDATAENTITY VALUES (11, 2, ?1)", [ext_ref])
            .unwrap();
        conn.execute(
            "INSERT INTO ZITEMENTITY VALUES (2, 1, 11, 1, 788000100.0, 788000110.0, NULL, '550e8400-e29b-41d4-a716-446655440002', NULL, NULL)",
            [],
        )
        .unwrap();
    }

    #[test]
    fn migrates_synthetic_paste_backup_idempotently() {
        let src = tempfile::tempdir().unwrap();
        let dst = tempfile::tempdir().unwrap();
        build_synthetic_paste_backup(src.path());

        let clock = FakeClock::new(1_766_586_000_000);
        let cfg = MigrateConfig {
            source_dir: src.path().to_path_buf(),
            dest_dir: dst.path().to_path_buf(),
            device_id: DeviceId::new("mac-test"),
            dry_run: false,
        };
        let report = migrate_paste_backup(&cfg, &clock).unwrap();
        assert_eq!(report.source_items, 2);
        assert_eq!(report.imported_items, 2);
        assert_eq!(report.decode_errors, 0);
        assert_eq!(report.apps_imported, 1);
        assert_eq!(report.thumbnails_generated, 1);
        assert_eq!(report.thumbnail_failures, 0);

        // Second run must be 100% idempotent (0 new inserts, 2 deduplicated).
        let report2 = migrate_paste_backup(&cfg, &clock).unwrap();
        assert_eq!(report2.imported_items, 0);
        assert_eq!(report2.deduplicated_items, 2);

        let mut store = ShelfStore::open(
            &StoreConfig::new(dst.path().to_path_buf()),
            DeviceId::new("mac-test"),
        )
        .unwrap();
        let links = store
            .search(&ParsedQuery::parse("type:link Fairly Certain"), 10, 0)
            .unwrap();
        assert_eq!(links.items.len(), 1);
        assert_eq!(links.items[0].kind, ContentKind::Link);
        assert_eq!(links.items[0].title.as_deref(), Some("Fairly Certain"));

        let imgs = store
            .search(&ParsedQuery::parse("type:image"), 10, 0)
            .unwrap();
        assert_eq!(imgs.items.len(), 1);
        let ItemDetails::Image(meta) = &imgs.items[0].details else {
            panic!("expected image details");
        };
        assert_eq!((meta.width, meta.height), (640, 480));
        let thumb = store.blobs().get_thumb(meta.thumb_hash.unwrap());
        assert!(thumb.unwrap().is_some());

        // An imported clip that was erased does not come back with the next import, and neither do
        // its files.
        let id = imgs.items[0].id;
        assert_eq!(store.erase_item(id, &clock).unwrap().erased, 1);
        let left = |name: &str| dir_size_bytes(&dst.path().join(name));
        let kept = (left("blobs"), left("thumbs"));
        let report3 = migrate_paste_backup(&cfg, &clock).unwrap();
        assert_eq!(report3.imported_items, 0);
        assert_eq!(store.get_item(id).unwrap(), None);
        assert_eq!((left("blobs"), left("thumbs")), kept);
    }

    #[test]
    fn builds_multi_file_item_from_ns_filenames_pboard_type_xml_and_bplist() {
        let dir = tempfile::tempdir().unwrap();
        let f1 = dir.path().join("first.txt");
        let f2 = dir.path().join("second.txt");
        let f3 = dir.path().join("third.txt");
        shelf_store::durable::write_atomic(&f1, b"hello").unwrap();
        shelf_store::durable::write_atomic(&f2, b"world!").unwrap();
        shelf_store::durable::write_atomic(&f3, b"1234567").unwrap();

        let plist_val = plist::Value::Array(vec![
            plist::Value::String(f1.to_string_lossy().into_owned()),
            plist::Value::String(f2.to_string_lossy().into_owned()),
            plist::Value::String(f1.to_string_lossy().into_owned()),
            plist::Value::String(f3.to_string_lossy().into_owned()),
        ]);

        let mut bplist_bytes = Vec::new();
        plist_val.to_writer_binary(&mut bplist_bytes).unwrap();
        let mut xml_bytes = Vec::new();
        plist_val.to_writer_xml(&mut xml_bytes).unwrap();

        for payload in [bplist_bytes, xml_bytes] {
            let mut data_by_type = BTreeMap::new();
            data_by_type.insert("NSFilenamesPboardType".into(), payload);
            let pb = DecodedPasteboardItem {
                types: vec!["NSFilenamesPboardType".into()],
                data_by_type,
            };
            let (item, _) = build_clip_item(
                deterministic_item_id("ns-filenames-test", 1_766_586_000_000, 1),
                1_766_586_000_000,
                1_766_586_000_000,
                &DeviceId::new("mac-test"),
                3,
                None,
                None,
                &[pb],
                None,
                None,
            )
            .unwrap();

            assert_eq!(item.kind, ContentKind::File);
            assert_eq!(item.title.as_deref(), Some("3 files"));
            let ItemDetails::File(meta) = item.details else {
                panic!("expected file details");
            };
            assert_eq!(meta.entries.len(), 3);
            assert_eq!(meta.entries[0].path, f1.to_string_lossy().as_ref());
            assert_eq!(meta.entries[0].byte_size, Some(5));
            assert!(meta.entries[0].modified_at_ms.is_some());
            assert_eq!(meta.entries[1].byte_size, Some(6));
            assert_eq!(meta.entries[2].byte_size, Some(7));
        }
    }

    #[test]
    fn merges_superset_preview_file_paths_preserving_order() {
        let mut data_by_type = BTreeMap::new();
        data_by_type.insert("public.file-url".into(), b"file:///tmp/b.txt".to_vec());
        let pb = DecodedPasteboardItem {
            types: vec!["public.file-url".into()],
            data_by_type,
        };
        let preview = DecodedPreview {
            file_paths: vec![
                "/tmp/a.txt".into(),
                "/tmp/b.txt".into(),
                "/tmp/c.txt".into(),
            ],
            ..Default::default()
        };

        let (item, _) = build_clip_item(
            deterministic_item_id("superset-test", 1_766_586_000_000, 2),
            1_766_586_000_000,
            1_766_586_000_000,
            &DeviceId::new("mac-test"),
            3,
            None,
            None,
            &[pb],
            Some(&preview),
            None,
        )
        .unwrap();

        let ItemDetails::File(meta) = item.details else {
            panic!("expected file details");
        };
        let got_paths: Vec<&str> = meta.entries.iter().map(|e| e.path.as_str()).collect();
        assert_eq!(got_paths, vec!["/tmp/a.txt", "/tmp/b.txt", "/tmp/c.txt"]);

        // Disjoint preview paths append missing entries after decoded pb_items paths.
        let mut merged = vec!["/tmp/x.txt".to_owned(), "/tmp/y.txt".to_owned()];
        merge_preview_file_paths(&mut merged, &["/tmp/y.txt".into(), "/tmp/z.txt".into()]);
        assert_eq!(merged, vec!["/tmp/x.txt", "/tmp/y.txt", "/tmp/z.txt"]);
    }

    #[test]
    fn populates_file_metadata_from_disk_symlinks_and_preview_total_size() {
        let dir = tempfile::tempdir().unwrap();
        let file_path = dir.path().join("note.md");
        let sub_dir = dir.path().join("folder");
        fs::create_dir_all(&sub_dir).unwrap();
        shelf_store::durable::write_atomic(&file_path, b"exact bytes").unwrap();

        #[cfg(unix)]
        let valid_link = {
            let p = dir.path().join("link-ok.md");
            std::os::unix::fs::symlink(&file_path, &p).unwrap();
            p
        };
        #[cfg(unix)]
        let broken_link = {
            let p = dir.path().join("link-broken.md");
            std::os::unix::fs::symlink(dir.path().join("nope.md"), &p).unwrap();
            p
        };

        let missing_path = dir.path().join("deleted.bin");

        // Single missing file falls back to preview.files_total_size when positive.
        let single_preview = DecodedPreview {
            file_paths: vec![missing_path.to_string_lossy().into_owned()],
            files_total_size: Some(4096),
            ..Default::default()
        };
        let (single_item, _) = build_clip_item(
            deterministic_item_id("single-fallback", 1_766_586_000_000, 3),
            1_766_586_000_000,
            1_766_586_000_000,
            &DeviceId::new("mac-test"),
            3,
            None,
            None,
            &[],
            Some(&single_preview),
            None,
        )
        .unwrap();
        let ItemDetails::File(single_meta) = single_item.details else {
            panic!("expected file details");
        };
        assert_eq!(single_meta.entries[0].byte_size, Some(4096));
        assert_eq!(single_meta.entries[0].modified_at_ms, None);

        // Zero files_total_size does not overwrite None.
        let zero_preview = DecodedPreview {
            file_paths: vec![missing_path.to_string_lossy().into_owned()],
            files_total_size: Some(0),
            ..Default::default()
        };
        let (zero_item, _) = build_clip_item(
            deterministic_item_id("zero-fallback", 1_766_586_000_000, 4),
            1_766_586_000_000,
            1_766_586_000_000,
            &DeviceId::new("mac-test"),
            3,
            None,
            None,
            &[],
            Some(&zero_preview),
            None,
        )
        .unwrap();
        let ItemDetails::File(zero_meta) = zero_item.details else {
            panic!("expected file details");
        };
        assert_eq!(zero_meta.entries[0].byte_size, None);

        // Existing file, directory, valid symlink, and broken symlink.
        let mut paths = vec![
            file_path.to_string_lossy().into_owned(),
            sub_dir.to_string_lossy().into_owned(),
        ];
        #[cfg(unix)]
        {
            paths.push(valid_link.to_string_lossy().into_owned());
            paths.push(broken_link.to_string_lossy().into_owned());
        }
        let multi_preview = DecodedPreview {
            file_paths: paths,
            files_total_size: Some(99_999),
            ..Default::default()
        };
        let (multi_item, _) = build_clip_item(
            deterministic_item_id("disk-meta", 1_766_586_000_000, 5),
            1_766_586_000_000,
            1_766_586_000_000,
            &DeviceId::new("mac-test"),
            3,
            None,
            None,
            &[],
            Some(&multi_preview),
            None,
        )
        .unwrap();
        let ItemDetails::File(multi_meta) = multi_item.details else {
            panic!("expected file details");
        };
        assert!(!multi_meta.entries[0].is_dir);
        assert_eq!(multi_meta.entries[0].byte_size, Some(11));
        assert!(multi_meta.entries[0].modified_at_ms.is_some());
        assert!(multi_meta.entries[1].is_dir);
        assert_eq!(multi_meta.entries[1].byte_size, None);
        #[cfg(unix)]
        {
            assert!(!multi_meta.entries[2].is_dir);
            assert_eq!(multi_meta.entries[2].byte_size, Some(11));
            assert!(multi_meta.entries[2].modified_at_ms.is_some());
            assert_eq!(multi_meta.entries[3].byte_size, None);
            assert_eq!(multi_meta.entries[3].modified_at_ms, None);
        }
    }

    #[expect(
        clippy::disallowed_methods,
        reason = "test fixture constructs a synthetic Paste SQLite DB"
    )]
    #[test]
    fn repair_imported_files_upgrades_truncated_multi_file_in_place_idempotently() {
        let src = tempfile::tempdir().unwrap();
        let dst = tempfile::tempdir().unwrap();
        let files_dir = tempfile::tempdir().unwrap();

        let f1 = files_dir.path().join("doc1.pdf");
        let f2 = files_dir.path().join("doc2.pdf");
        let f3 = files_dir.path().join("doc3.pdf");
        shelf_store::durable::write_atomic(&f1, b"alpha").unwrap();
        shelf_store::durable::write_atomic(&f2, b"bravo!!").unwrap();
        shelf_store::durable::write_atomic(&f3, b"charlie!!!").unwrap();

        let ext_dir = src.path().join(".db_SUPPORT").join("_EXTERNAL_DATA");
        fs::create_dir_all(&ext_dir).unwrap();
        let conn = Connection::open(src.path().join("db.sqlite")).unwrap();
        conn.execute_batch(
            "CREATE TABLE ZAPPLICATIONENTITY (
                 Z_PK INTEGER PRIMARY KEY, ZBUNDLEIDENTIFIER VARCHAR, ZNAME VARCHAR,
                 ZRAWCOLOR INTEGER, ZRAWICON BLOB
             );
             CREATE TABLE ZITEMDATAENTITY (
                 Z_PK INTEGER PRIMARY KEY, ZITEM INTEGER, ZRAWPASTEBOARDITEMS BLOB
             );
             CREATE TABLE ZITEMENTITY (
                 Z_PK INTEGER PRIMARY KEY, ZRAWTYPE INTEGER, ZDATA INTEGER,
                 ZSOURCEAPPLICATION INTEGER, ZCREATEDAT TIMESTAMP, ZTIMESTAMP TIMESTAMP,
                 ZUPDATEDAT TIMESTAMP, ZIDENTIFIER VARCHAR, ZTITLE VARCHAR, ZRAWPREVIEW BLOB
             );",
        )
        .unwrap();

        // Item 1: Pasteboard has only 1 public.file-url, preview has all 3 filePaths.
        let mut map = plist::Dictionary::new();
        map.insert(
            "public.file-url".into(),
            plist::Value::Data(format!("file://{}", f1.to_string_lossy()).into_bytes()),
        );
        let mut item_dict = plist::Dictionary::new();
        item_dict.insert(
            "types".into(),
            plist::Value::Array(vec![plist::Value::String("public.file-url".into())]),
        );
        item_dict.insert("dataByType".into(), plist::Value::Dictionary(map));
        let mut pb_bplist = Vec::new();
        plist::Value::Array(vec![plist::Value::Dictionary(item_dict)])
            .to_writer_binary(&mut pb_bplist)
            .unwrap();
        let mut pb_blob = vec![0x01];
        pb_blob.extend_from_slice(&pb_bplist);

        let prev_json = serde_json::json!({
            "type": "file",
            "filePaths": [
                f1.to_string_lossy(),
                f2.to_string_lossy(),
                f3.to_string_lossy(),
            ]
        });
        let mut prev_blob = vec![0x01];
        prev_blob.extend_from_slice(&serde_json::to_vec(&prev_json).unwrap());

        let z_ident = "550e8400-e29b-41d4-a716-446655440099";
        let z_created = 788_000_000.0_f64;
        let created_ms = core_data_ts_to_unix_ms(z_created);
        let expected_id = deterministic_item_id(z_ident, created_ms, 1);

        conn.execute("INSERT INTO ZITEMDATAENTITY VALUES (10, 1, ?1)", [pb_blob])
            .unwrap();
        conn.execute(
            "INSERT INTO ZITEMENTITY VALUES (1, 3, 10, NULL, ?1, ?1, NULL, ?2, NULL, ?3)",
            rusqlite::params![z_created, z_ident, prev_blob],
        )
        .unwrap();

        // Item 2: non-file link (must be ignored by repair).
        let link_json = br#"[{"types":["public.utf8-plain-text"],"dataByType":{"public.utf8-plain-text":"aHR0cHM6Ly9leGFtcGxlLmNvbQ=="}}]"#;
        let mut link_blob = vec![0x01];
        link_blob.extend_from_slice(link_json);
        conn.execute(
            "INSERT INTO ZITEMDATAENTITY VALUES (11, 2, ?1)",
            [link_blob],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO ZITEMENTITY VALUES (2, 4, 11, NULL, ?1, ?1, NULL, '550e8400-e29b-41d4-a716-446655440098', NULL, NULL)",
            [z_created + 10.0],
        )
        .unwrap();

        // Seed the Shelf store with a truncated 1-file version lacking byte_size/modified_at_ms.
        let clock = FakeClock::new(1_766_586_000_000);
        let device = DeviceId::new("mac-test");
        let mut store =
            ShelfStore::open(&StoreConfig::new(dst.path().to_path_buf()), device.clone()).unwrap();
        let truncated_paths = vec![f1.to_string_lossy().into_owned()];
        let cls = classify(&ClassificationInput {
            plain_text: None,
            explicit_url: None,
            url_title: None,
            file_paths: &truncated_paths,
            image_bytes: None,
            image_hint: None,
        });
        let truncated_item = ClipItem {
            id: expected_id,
            created_at_ms: created_ms,
            updated_at_ms: created_ms,
            origin_device: device.clone(),
            kind: cls.kind,
            details: cls.details,
            title: cls.title,
            preview_text: cls.preview_text,
            search_text: cls.search_text,
            content_hash: hash_bytes(f1.to_string_lossy().as_bytes()),
            source_app: None,
            source_url: None,
            representations: Vec::new(),
            is_saved: false,
            is_local_only: false,
            deleted_at_ms: None,
        };
        store
            .insert_batch(
                &[truncated_item],
                &[],
                DedupeMode::PreserveHistory,
                &clock,
                false,
            )
            .unwrap();
        drop(store);

        // 1. Dry run reports 1 multi-file repair and mutates nothing.
        let dry_report =
            repair_imported_files(src.path(), dst.path(), device.clone(), true).unwrap();
        assert!(dry_report.dry_run);
        assert_eq!(dry_report.scanned_items, 2);
        assert_eq!(dry_report.file_items_in_backup, 1);
        assert_eq!(dry_report.matched_in_store, 1);
        assert_eq!(dry_report.multi_file_repaired, 1);
        assert_eq!(dry_report.metadata_repaired, 0);
        assert_eq!(dry_report.unchanged, 0);
        assert_eq!(dry_report.missing_in_store, 1);

        {
            let check =
                ShelfStore::open(&StoreConfig::new(dst.path().to_path_buf()), device.clone())
                    .unwrap();
            let still_truncated = check.get_item(expected_id).unwrap().unwrap();
            let ItemDetails::File(meta) = still_truncated.details else {
                panic!("expected file details");
            };
            assert_eq!(meta.entries.len(), 1);
            assert_eq!(meta.entries[0].byte_size, None);
            assert_eq!(meta.entries[0].modified_at_ms, None);
        }

        // 2. Real run upgrades in place with identical ItemId and full metadata.
        let report = repair_imported_files(src.path(), dst.path(), device.clone(), false).unwrap();
        assert!(!report.dry_run);
        assert_eq!(report.multi_file_repaired, 1);
        assert_eq!(report.metadata_repaired, 0);
        assert_eq!(report.unchanged, 0);

        {
            let check =
                ShelfStore::open(&StoreConfig::new(dst.path().to_path_buf()), device.clone())
                    .unwrap();
            let all_files = check
                .search(&ParsedQuery::parse("type:file"), 10, 0)
                .unwrap();
            assert_eq!(all_files.items.len(), 1);
            let repaired = check.get_item(expected_id).unwrap().unwrap();
            assert_eq!(repaired.id, expected_id);
            assert_eq!(repaired.title.as_deref(), Some("3 files"));
            let ItemDetails::File(meta) = repaired.details else {
                panic!("expected file details");
            };
            assert_eq!(meta.entries.len(), 3);
            assert_eq!(meta.entries[0].path, f1.to_string_lossy().as_ref());
            assert_eq!(meta.entries[0].byte_size, Some(5));
            assert!(meta.entries[0].modified_at_ms.is_some());
            assert_eq!(meta.entries[1].path, f2.to_string_lossy().as_ref());
            assert_eq!(meta.entries[1].byte_size, Some(7));
            assert!(meta.entries[1].modified_at_ms.is_some());
            assert_eq!(meta.entries[2].path, f3.to_string_lossy().as_ref());
            assert_eq!(meta.entries[2].byte_size, Some(10));
            assert!(meta.entries[2].modified_at_ms.is_some());
        }

        // 3. Second run is 100% idempotent.
        let report2 = repair_imported_files(src.path(), dst.path(), device, false).unwrap();
        assert_eq!(report2.matched_in_store, 1);
        assert_eq!(report2.multi_file_repaired, 0);
        assert_eq!(report2.metadata_repaired, 0);
        assert_eq!(report2.unchanged, 1);
    }
}
