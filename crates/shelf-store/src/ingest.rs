//! Reusable live clipboard and agent-put ingestion pipeline shared by `shelf-cli`, headless
//! `shelf watch`, and `shelf-desktop`.

use std::io::Cursor;

use image::ImageFormat as ImgCrateFormat;
use image::imageops::FilterType;
use shelf_core::{
    CaptureDecision, ClassificationInput, Clock, PrivacyPolicy, classify, hash_bytes,
};
use shelf_protocol::{
    ClipItem, ContentHash, ContentKind, DeviceId, ItemDetails, ItemId, RepresentationMeta,
    SourceAppMeta,
};

use crate::{BlobStore, DedupeMode, ShelfStore, StoreError};

/// Compact square dimension for cached source-app icons (`64×64` WebP).
const APP_ICON_EDGE_PX: u32 = 64;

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
}

/// Outcome returned by [`ingest_clipboard_items`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IngestOutcome {
    /// Stored as a new item or bumped an existing identical item.
    Stored {
        item: Box<ClipItem>,
        deduplicated: bool,
    },
    /// Ignored because the payload was empty.
    Empty,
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
    let utis: Vec<&str> = pasteboard_items
        .iter()
        .flat_map(|item| item.iter().map(|r| r.uti.as_str()))
        .collect();
    if utis.is_empty() {
        return Ok(IngestOutcome::Empty);
    }

    // Always honour concealed/transient pasteboard UTIs even when bundle checks are bypassed.
    let decision = if options.bypass_privacy_policy {
        PrivacyPolicy::empty().evaluate(None, &utis)
    } else {
        privacy.evaluate(source_app.map(|a| a.bundle_id.as_str()), &utis)
    };
    if decision == CaptureDecision::Skip {
        return Ok(IngestOutcome::SkippedByPrivacy);
    }
    let is_local_only = options.force_local_only || decision == CaptureDecision::RecordLocalOnly;

    let mut plain_text: Option<String> = None;
    let mut explicit_url: Option<String> = None;
    let mut file_paths: Vec<String> = Vec::new();
    let mut image_bytes: Option<Vec<u8>> = None;
    let mut image_hint: Option<String> = None;
    let mut image_prio: u8 = 0;
    let mut representations: Vec<RepresentationMeta> = Vec::new();
    let mut hash_inputs: Vec<u8> = Vec::new();

    for pb_item in pasteboard_items {
        for rep in pb_item {
            if rep.bytes.is_empty() || should_skip_live_uti(&rep.uti) {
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
                let decoded = decode_text(&rep.uti, &rep.bytes);
                if !decoded.is_empty() {
                    plain_text = Some(decoded);
                }
            }
            if explicit_url.is_none()
                && matches!(rep.uti.as_str(), "public.url" | "org.chromium.source-url")
            {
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
                image_bytes = Some(rep.bytes.clone());
                image_hint = Some(rep.uti.clone());
                image_prio = prio;
            }

            let blob_hash = store.blobs().put_blob(&rep.bytes)?;
            hash_inputs.extend_from_slice(&blob_hash.0);
            representations.push(RepresentationMeta {
                uti: rep.uti.clone(),
                mime: uti_to_mime(&rep.uti).to_owned(),
                blob_hash,
                byte_size: u64::try_from(rep.bytes.len()).unwrap_or(u64::MAX),
                item_index: 0,
            });
        }
    }

    if representations.is_empty() {
        return Ok(IngestOutcome::Empty);
    }

    let mut cls = classify(&ClassificationInput {
        plain_text: plain_text.as_deref(),
        explicit_url: explicit_url.as_deref(),
        url_title: None,
        file_paths: &file_paths,
        image_bytes: image_bytes.as_deref(),
        image_hint: image_hint.as_deref(),
    });

    // What each file looked like when it was copied, so a later fetch can tell an edited one.
    if let ItemDetails::File(meta) = &mut cls.details {
        for entry in &mut meta.entries {
            if let Ok(found) = std::fs::metadata(&entry.path) {
                entry.is_dir = found.is_dir();
                entry.byte_size = found.is_file().then_some(found.len());
                entry.modified_at_ms = found
                    .modified()
                    .ok()
                    .and_then(|at| at.duration_since(std::time::UNIX_EPOCH).ok())
                    .and_then(|since| u64::try_from(since.as_millis()).ok());
            }
        }
    }

    if cls.kind == ContentKind::Image
        && let Some(raw_img) = image_bytes.as_deref()
        && let Ok((thumb_hash, orig_w, orig_h)) = store.blobs().generate_image_thumb(raw_img)
        && let ItemDetails::Image(meta) = &mut cls.details
    {
        meta.thumb_hash = Some(thumb_hash);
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
    }

    let app_meta = source_app.map(|app| {
        let icon_hash = app
            .icon_png
            .as_deref()
            .filter(|b| !b.is_empty())
            .and_then(|png| encode_app_icon(png, store.blobs()).ok());
        SourceAppMeta {
            bundle_id: app.bundle_id.clone(),
            name: app.name.clone(),
            accent_argb: app.accent_argb,
            icon_hash,
        }
    });

    let now_ms = clock.now_unix_ms();
    let content_hash = hash_bytes(&hash_inputs);
    let mut rand = [0u8; 10];
    let id_seed = hash_bytes(&[&content_hash.0[..], &now_ms.to_be_bytes()[..]].concat());
    rand.copy_from_slice(&id_seed.0[..10]);
    let id = ItemId::from_unix_ms(now_ms, rand);

    let candidate = ClipItem {
        id,
        created_at_ms: now_ms,
        updated_at_ms: now_ms,
        origin_device: device_id.clone(),
        kind: cls.kind,
        details: cls.details,
        title: options.title_override.clone().or(cls.title),
        preview_text: cls.preview_text,
        search_text: cls.search_text,
        content_hash,
        source_app: app_meta,
        representations,
        is_saved: options.mark_saved,
        is_local_only,
        deleted_at_ms: None,
    };

    let (stored_id, deduplicated) =
        store.insert_item(&candidate, DedupeMode::BumpExisting, clock)?;
    if options.mark_saved && deduplicated {
        let _ = store.set_saved(stored_id, true, clock)?;
    }
    let stored = store.get_item(stored_id)?.unwrap_or(candidate);

    Ok(IngestOutcome::Stored {
        item: Box::new(stored),
        deduplicated,
    })
}

fn should_skip_live_uti(uti: &str) -> bool {
    matches!(
        uti,
        "dev.fairlycertain.shelf.internal"
            | "com.wiheads.paste"
            | "com.raycast.RestoredType"
            | "org.chromium.internal.source-rfh-token"
            | "org.chromium.web-custom-data"
            | "org.nspasteboard.source"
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

fn uti_to_mime(uti: &str) -> &'static str {
    match uti {
        "public.utf8-plain-text" | "public.plain-text" | "public.text" | "public.source-code" => {
            "text/plain"
        }
        "public.utf16-plain-text" | "public.utf16-external-plain-text" => {
            "text/plain;charset=utf-16"
        }
        "public.json" => "application/json",
        "public.xml" => "application/xml",
        "public.html" => "text/html",
        "public.rtf" => "text/rtf",
        "public.png" => "image/png",
        "public.jpeg" => "image/jpeg",
        "public.tiff" => "image/tiff",
        "public.heic" | "public.heif" => "image/heic",
        "org.webmproject.webp" | "public.webp" => "image/webp",
        "com.compuserve.gif" => "image/gif",
        "public.svg-image" => "image/svg+xml",
        "public.file-url" => "text/uri-list",
        "public.url" | "org.chromium.source-url" => "text/x-uri",
        _ => "application/octet-stream",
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

fn encode_app_icon(raw_icon: &[u8], blobs: &BlobStore) -> Result<ContentHash, StoreError> {
    let decoded =
        image::load_from_memory(raw_icon).map_err(|e| StoreError::Image(e.to_string()))?;
    let resized = if decoded.width() > APP_ICON_EDGE_PX || decoded.height() > APP_ICON_EDGE_PX {
        decoded.resize(APP_ICON_EDGE_PX, APP_ICON_EDGE_PX, FilterType::Triangle)
    } else {
        decoded
    };
    let mut buf = Cursor::new(Vec::new());
    resized
        .write_to(&mut buf, ImgCrateFormat::WebP)
        .map_err(|e| StoreError::Image(e.to_string()))?;
    blobs.put_thumb_bytes(&buf.into_inner())
}
