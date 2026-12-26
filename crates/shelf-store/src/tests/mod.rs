//! Shared helpers: everything goes in through real capture.

mod capture;
mod clock;
mod concurrency;
mod erase;
mod mirror;
mod receive;
mod search;
mod sites;

use std::io::Cursor;
use std::path::{Path, PathBuf};

use crate::{
    EraseReport, IngestOptions, IngestOutcome, IngestSourceApp, RawRepresentation, ShelfStore,
    StoreConfig, StoreError, ingest_clipboard_items,
};
use shelf_core::{Clock, PrivacyPolicy};
use shelf_protocol::{ClipItem, DeviceId, ItemId, SyncOp, SyncOpKind};

pub(crate) fn open(dir: &Path, device: &str) -> ShelfStore {
    ShelfStore::open(&StoreConfig::new(dir.to_path_buf()), DeviceId::new(device)).unwrap()
}

pub(crate) fn rep(uti: &str, bytes: impl AsRef<[u8]>) -> RawRepresentation {
    RawRepresentation {
        uti: uti.to_owned(),
        bytes: bytes.as_ref().to_vec(),
    }
}

pub(crate) fn text(body: &str) -> RawRepresentation {
    rep("public.utf8-plain-text", body)
}

pub(crate) fn browser() -> IngestSourceApp {
    IngestSourceApp {
        bundle_id: "com.google.Chrome".into(),
        name: "Chrome".into(),
        accent_argb: None,
        icon_png: Some(png(99)),
    }
}

/// A small PNG whose pixels depend on `seed`.
pub(crate) fn png(seed: u32) -> Vec<u8> {
    let img = image::ImageBuffer::from_fn(40, 30, |x, y| {
        let v = seed.wrapping_mul(2_654_435_761) ^ (x * 7919 + y * 104_729);
        image::Rgba([v as u8, (v >> 8) as u8, (v >> 16) as u8, 255])
    });
    let mut out = Cursor::new(Vec::new());
    img.write_to(&mut out, image::ImageFormat::Png).unwrap();
    out.into_inner()
}

pub(crate) fn try_capture(
    store: &mut ShelfStore,
    items: &[Vec<RawRepresentation>],
    app: Option<&IngestSourceApp>,
    clock: &dyn Clock,
    options: &IngestOptions,
) -> Result<IngestOutcome, StoreError> {
    ingest_clipboard_items(
        store,
        items,
        app,
        &PrivacyPolicy::default(),
        &store.device_id.clone(),
        clock,
        options,
    )
}

pub(crate) fn capture(
    store: &mut ShelfStore,
    items: &[Vec<RawRepresentation>],
    app: Option<&IngestSourceApp>,
    clock: &dyn Clock,
) -> ClipItem {
    match try_capture(store, items, app, clock, &IngestOptions::default()).unwrap() {
        IngestOutcome::Stored { item, .. } => *item,
        other => panic!("not stored: {other:?}"),
    }
}

/// Copies text the way a password manager's text is kept: on this device only.
pub(crate) fn capture_local_only(
    store: &mut ShelfStore,
    body: &str,
    clock: &dyn Clock,
) -> ClipItem {
    let options = IngestOptions {
        force_local_only: true,
        ..Default::default()
    };
    match try_capture(store, &[vec![text(body)]], None, clock, &options).unwrap() {
        IngestOutcome::Stored { item, .. } => *item,
        other => panic!("not stored: {other:?}"),
    }
}

/// Erases a clip and expects nothing to be left over.
pub(crate) fn erase(store: &mut ShelfStore, id: ItemId, clock: &dyn Clock) {
    let done = EraseReport {
        erased: 1,
        unfinished: None,
    };
    assert_eq!(store.erase_item(id, clock).unwrap(), done);
}

/// Sends everything after `cursor`, with its blobs and thumbnails, as the sync engine does.
pub(crate) fn send(
    from: &ShelfStore,
    to: &mut ShelfStore,
    cursor: &mut i64,
    clock: &dyn Clock,
) -> Vec<SyncOp> {
    let ops = from
        .sync_ops_for_peer_since(*cursor, Some(to.device_id.as_str()), 10_000)
        .unwrap();
    *cursor = ops.last().map_or(*cursor, |(seq, _)| *seq);
    let mut content = Vec::new();
    for (_, op) in &ops {
        if let SyncOpKind::InsertItem { item } = &op.kind {
            for rep in &item.representations {
                let bytes = from.content(item.id, rep.blob_hash).unwrap().unwrap();
                content.push(to.blobs().stage_blob(&bytes).unwrap());
            }
            let icon = item.source_app.as_ref().and_then(|a| a.icon_hash);
            for thumb in item.details.thumb_hash().into_iter().chain(icon) {
                let bytes = from.blobs().get_thumb(thumb).unwrap().unwrap();
                content.extend(to.blobs().stage_thumb(bytes));
            }
        }
    }
    to.apply_remote_sync_ops_batch(&ops, &content, clock)
        .unwrap();
    ops.into_iter().map(|(_, op)| op).collect()
}

pub(crate) fn files_under(dir: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            out.extend(files_under(&path));
        } else {
            out.push(path);
        }
    }
    out
}

/// Every file under `dir` holding any of `needles`, as stored or once decompressed.
pub(crate) fn files_containing(dir: &Path, needles: &[Vec<u8>]) -> Vec<PathBuf> {
    files_under(dir)
        .into_iter()
        .filter(|path| {
            let raw = std::fs::read(path).unwrap();
            let plain = zstd::stream::decode_all(raw.as_slice()).unwrap_or_default();
            needles.iter().any(|needle| {
                [&raw, &plain]
                    .iter()
                    .any(|hay| hay.windows(needle.len()).any(|w| w == needle.as_slice()))
            })
        })
        .collect()
}

/// Writes a file the way something other than the store would.
pub(crate) fn write(path: impl AsRef<Path>, bytes: impl AsRef<[u8]>) {
    crate::durable::write_atomic(path.as_ref(), bytes.as_ref()).unwrap();
}

#[expect(
    clippy::disallowed_methods,
    reason = "home(files): tests move files behind the store's back"
)]
pub(crate) fn rename(from: impl AsRef<Path>, to: impl AsRef<Path>) {
    std::fs::rename(from, to).unwrap();
}

/// A copy that reports success must be on the drive, so only the one test opening may say otherwise.
#[test]
fn only_the_opening_for_tests_skips_the_drive() {
    let dir = tempfile::tempdir().unwrap();
    let config = StoreConfig::new(dir.path().to_path_buf());
    let reaches_drive = |store: &ShelfStore| {
        let synchronous: i64 = store
            .conn
            .pragma_query_value(None, "synchronous", |row| row.get(0))
            .unwrap();
        (store.blobs.reach_drive, synchronous)
    };
    let device = DeviceId::new("mac");
    let normal = 1;
    let quick = ShelfStore::open_for_test_without_drive(&config, device.clone()).unwrap();
    assert_eq!(reaches_drive(&quick), (false, 0));
    drop(quick);
    // The choice is not kept in the files: the same store opened normally waits again.
    let store = ShelfStore::open(&config, device).unwrap();
    assert_eq!(reaches_drive(&store), (true, normal));
}
