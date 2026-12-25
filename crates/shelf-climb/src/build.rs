//! Puts a made-up history into a real store.

use std::collections::HashSet;
use std::path::Path;

use shelf_core::{ClassificationInput, FakeClock, Page, classify, hash_bytes};
use shelf_protocol::formats::sort_canonical_reps;
use shelf_protocol::{
    ClipItem, ContentHash, ContentKind, DeviceId, ItemDetails, ItemId, RepresentationMeta,
    SourceAppMeta,
};
use shelf_store::{BlobStore, DedupeMode, SOURCE_URL_UTI, ShelfStore, StagedFile, StoreConfig};

use crate::Failure;
use crate::history::{Clip, NOW_MS};

/// Name of the device the history belongs to.
pub const DEVICE: &str = "climb";

/// Opens the store in `dir` the way the app does.
pub fn open(dir: &Path) -> Result<ShelfStore, Failure> {
    let config = StoreConfig::new(dir.to_path_buf());
    Ok(ShelfStore::open(&config, DeviceId::new(DEVICE))?)
}

/// Writes `clips` into a new store in `dir`, with their files, and returns them as stored.
///
/// The rows go through [`ShelfStore::insert_batch`], as an import does. Capturing each one would flush
/// the disk 25,000 times and take minutes, so the files are written here without a flush. The store then
/// finds them there and only notes whose they are.
/// `tests/history.rs` checks that both ways store the same thing.
pub fn build(dir: &Path, clips: &[Clip]) -> Result<Vec<ClipItem>, Failure> {
    let mut store = open(dir)?;
    let clock = FakeClock::new(NOW_MS);
    let mut all = Vec::with_capacity(clips.len());
    for part in clips.chunks(2_000) {
        let (items, files) = rows(part, Some(store.blobs()))?;
        store.insert_batch(&items, &files, DedupeMode::PreserveHistory, &clock, false)?;
        all.extend(items);
    }
    Ok(all)
}

/// The rows capture would have made of `clips`. Their files too, already written, if `blobs` is given.
pub fn rows(
    clips: &[Clip],
    blobs: Option<&BlobStore>,
) -> Result<(Vec<ClipItem>, Vec<StagedFile>), Failure> {
    let workers = std::thread::available_parallelism().map_or(4, |n| n.get().min(8));
    let share = clips.len().div_ceil(workers).max(1);
    std::thread::scope(|scope| {
        let running: Vec<_> = clips
            .chunks(share)
            .map(|part| {
                scope.spawn(move || {
                    let mut files = Vec::new();
                    let items = part
                        .iter()
                        .map(|clip| row(clip, blobs, &mut files))
                        .collect::<Result<Vec<_>, Failure>>()?;
                    Ok::<_, Failure>((items, files))
                })
            })
            .collect();
        let mut items = Vec::with_capacity(clips.len());
        let mut files = Vec::new();
        for worker in running {
            let stopped = |_| Failure::new("a worker stopped");
            let (some_items, some_files) = worker.join().map_err(stopped)??;
            items.extend(some_items);
            files.extend(some_files);
        }
        Ok((items, files))
    })
}

fn row(
    clip: &Clip,
    blobs: Option<&BlobStore>,
    files_made: &mut Vec<StagedFile>,
) -> Result<ClipItem, Failure> {
    let format = |uti: &str| clip.formats.iter().find(|f| f.uti == uti);
    let words =
        |uti: &str| format(uti).map(|f| String::from_utf8_lossy(&f.bytes).trim().to_owned());
    let picture = format("public.png").map(|f| f.bytes.as_slice());
    let files: Vec<String> = words("public.file-url")
        .and_then(|url| url.strip_prefix("file://").map(str::to_owned))
        .into_iter()
        .collect();
    let plain = format("public.utf8-plain-text").map(|f| String::from_utf8_lossy(&f.bytes));
    let mut found = classify(&ClassificationInput {
        plain_text: plain.as_deref(),
        explicit_url: words("public.url").as_deref(),
        url_title: None,
        file_paths: &files,
        image_bytes: picture,
        image_hint: picture.map(|_| "public.png"),
    });

    let mut representations = Vec::with_capacity(clip.formats.len());
    let mut hashes = Vec::with_capacity(clip.formats.len() * 32);
    // The address of the page is where the clip came from, and no format of it.
    for f in clip.formats.iter().filter(|f| f.uti != SOURCE_URL_UTI) {
        let blob_hash = hash_bytes(&f.bytes);
        if let Some(blobs) = blobs {
            let staged = blobs.stage_blob(&f.bytes)?;
            if !staged.is_inline() {
                write_quickly(&blobs.blob_path(blob_hash), staged.stored_bytes())?;
            }
            files_made.push(staged);
        }
        hashes.extend_from_slice(&blob_hash.0);
        representations.push(RepresentationMeta {
            uti: f.uti.clone(),
            mime: mime(&f.uti).to_owned(),
            blob_hash,
            byte_size: f.bytes.len() as u64,
            item_index: 0,
        });
    }
    if representations.len() > 1 {
        sort_canonical_reps(&mut representations, |r| r.uti.as_str());
    }
    let source_url = words(SOURCE_URL_UTI);
    if found.kind == ContentKind::Text
        && let Some(page) = source_url.as_deref().and_then(Page::parse)
    {
        let site = page.site();
        if !found.search_text.contains(site) {
            found.search_text.push(' ');
            found.search_text.push_str(site);
        }
    }
    if let (ItemDetails::Image(meta), Some(png)) = (&mut found.details, picture) {
        let webp = webp(png)?;
        let thumb: ContentHash = hash_bytes(&webp);
        if let Some(blobs) = blobs {
            write_quickly(&blobs.thumb_path(thumb), &webp)?;
            files_made.extend(blobs.stage_thumb(webp));
        }
        meta.thumb_hash = Some(thumb);
        let label = format!("{} · {}×{}", meta.format.label(), meta.width, meta.height);
        found.title = Some(label.clone());
        found.preview_text = label;
    }
    let content_hash = hash_bytes(&hashes);
    let mut rand = [0; 10];
    let id_seed = hash_bytes(&[&content_hash.0[..], &clip.copied_ms.to_be_bytes()].concat());
    rand.copy_from_slice(&id_seed.0[..10]);
    Ok(ClipItem {
        id: ItemId::from_unix_ms(clip.copied_ms, rand),
        created_at_ms: clip.copied_ms,
        updated_at_ms: clip.used_ms,
        origin_device: DeviceId::new(DEVICE),
        kind: found.kind,
        details: found.details,
        title: found.title,
        preview_text: found.preview_text,
        search_text: found.search_text,
        content_hash,
        source_app: clip.source().map(|app| SourceAppMeta {
            bundle_id: app.bundle_id,
            name: app.name,
            accent_argb: app.accent_argb,
            icon_hash: None,
        }),
        source_url,
        representations,
        is_saved: clip.starred,
        is_local_only: false,
        deleted_at_ms: None,
    })
}

#[expect(
    clippy::disallowed_methods,
    reason = "home(image-decode): synthetic benchmark corpus generator"
)]
fn webp(png: &[u8]) -> Result<Vec<u8>, Failure> {
    let mut out = std::io::Cursor::new(Vec::new());
    image::load_from_memory(png)?.write_to(&mut out, image::ImageFormat::WebP)?;
    Ok(out.into_inner())
}

fn mime(uti: &str) -> &'static str {
    match uti {
        "public.utf8-plain-text" => "text/plain",
        "public.html" => "text/html",
        "public.png" => "image/png",
        "public.file-url" => "text/uri-list",
        _ => "text/x-uri",
    }
}

/// Writes a file and lets the system get it to the disk when it likes.
#[expect(
    clippy::disallowed_methods,
    reason = "a made-up history can be made again, so it needs no flush"
)]
pub fn write_quickly(path: &Path, bytes: &[u8]) -> Result<(), Failure> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    Ok(std::fs::write(path, bytes)?)
}

/// Clips by kind, as `(kind, count)`.
pub fn kinds(items: &[ClipItem]) -> Vec<(ContentKind, usize)> {
    let all: HashSet<ContentKind> = items.iter().map(|item| item.kind).collect();
    let mut counts: Vec<_> = all
        .into_iter()
        .map(|kind| (kind, items.iter().filter(|i| i.kind == kind).count()))
        .collect();
    counts.sort_by_key(|(_, count)| std::cmp::Reverse(*count));
    counts
}
