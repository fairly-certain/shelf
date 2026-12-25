//! End-to-end read-only Paste.app importer into `shelf-store`.

use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::path::{Path, PathBuf};
use std::str::FromStr;

use rusqlite::{Connection, OpenFlags};
use serde::{Deserialize, Serialize};
use shelf_core::{ClassificationInput, Clock, classify, hash_bytes};
use shelf_protocol::{ClipItem, DeviceId, ItemDetails, ItemId, RepresentationMeta, SourceAppMeta};
use shelf_store::{BlobStore, DedupeMode, SOURCE_URL_UTI, ShelfStore, StagedFile, StoreConfig};

use crate::MigrateError;
use crate::decode::{
    DecodedPasteboardItem, DecodedPreview, decode_pasteboard_items, decode_preview,
    unwrap_core_data_blob,
};
use crate::uti::{
    decode_file_url, decode_text_bytes, image_uti_priority, should_skip_uti, uti_to_mime,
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
    let mut file_paths: Vec<String> = Vec::new();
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

            if uti == "public.file-url"
                && let Some(raw_url) = decode_text_bytes(uti, bytes)
            {
                let decoded = decode_file_url(&raw_url);
                if !decoded.is_empty() && !file_paths.contains(&decoded) {
                    file_paths.push(decoded);
                }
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

    // Apply structured fallbacks from Paste's preview metadata when pasteboard representations
    // omit plain text, URLs, files, colour hex, or image bytes.
    let mut url_title: Option<String> = None;
    if let Some(prev) = preview {
        if explicit_url.is_none() {
            explicit_url.clone_from(&prev.url);
        }
        url_title.clone_from(&prev.url_name);
        if file_paths.is_empty() && !prev.file_paths.is_empty() {
            file_paths.clone_from(&prev.file_paths);
        }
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

    let cls = classify(&ClassificationInput {
        plain_text: classify_text_input,
        explicit_url: explicit_url.as_deref(),
        url_title: url_title.as_deref(),
        file_paths: &file_paths,
        image_bytes: image_bytes.as_deref(),
        image_hint: image_hint.as_deref(),
    });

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
}
