//! Tests for the opt-in atomic `latest.*` mirror (E5a).

use std::fs;
use std::io::Cursor;
use std::os::unix::fs::{MetadataExt, symlink};
use std::path::Path;

use shelf_core::{Clock, FakeClock};
use shelf_protocol::{
    DeviceId, HANDFUL_UTI, HandfulManifest, HandfulMember, HandfulPlainSummary, ItemId, SyncOp,
    SyncOpKind, render_handful_plain_text,
};

use super::{capture, capture_local_only, erase, open, rep, send, text, write};
use crate::blobs::INLINE_BLOB_MAX_BYTES;
use crate::{SETTING_MIRROR_LATEST_DIR, ShelfStore, validate_mirror_dir};

/// Generates a deterministic noisy PNG guaranteed to exceed [`INLINE_BLOB_MAX_BYTES`] so it is
/// stored raw (uncompressed) in `blobs/`.
fn large_png(seed: u32) -> Vec<u8> {
    let img = image::ImageBuffer::from_fn(120, 120, |x, y| {
        let h = seed
            .wrapping_mul(2_654_435_761)
            .wrapping_add(x.wrapping_mul(7_919))
            .wrapping_add(y.wrapping_mul(104_729));
        let mixed = (h ^ (h >> 13)).wrapping_mul(1_274_126_177);
        image::Rgba([mixed as u8, (mixed >> 8) as u8, (mixed >> 16) as u8, 255])
    });
    let mut out = Cursor::new(Vec::new());
    img.write_to(&mut out, image::ImageFormat::Png).unwrap();
    let bytes = out.into_inner();
    assert!(
        bytes.len() > INLINE_BLOB_MAX_BYTES,
        "expected PNG > {INLINE_BLOB_MAX_BYTES} bytes, got {}",
        bytes.len()
    );
    bytes
}

/// Generates a deterministic ZIP-prefixed payload exceeding [`INLINE_BLOB_MAX_BYTES`] so it is
/// stored raw (uncompressed) in `blobs/`.
fn large_zip(seed: u32) -> Vec<u8> {
    let mut out = Vec::with_capacity(INLINE_BLOB_MAX_BYTES * 2);
    out.extend_from_slice(b"PK\x03\x04");
    let mut state = seed.wrapping_add(0x9E37_79B9);
    while out.len() < INLINE_BLOB_MAX_BYTES * 2 {
        state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        out.extend_from_slice(&state.to_le_bytes());
    }
    assert!(out.len() > INLINE_BLOB_MAX_BYTES);
    out
}

fn has_stray_tmp_files(dir: &Path) -> bool {
    fs::read_dir(dir).unwrap().any(|entry| {
        let name = entry.unwrap().file_name().to_string_lossy().into_owned();
        name.starts_with(".latest.") && name.ends_with(".tmp")
    })
}

#[test]
fn disabled_by_default_performs_no_mirror_writes() {
    let data = tempfile::tempdir().unwrap();
    let clock = FakeClock::new(1_766_600_000_000);
    let mut store = open(data.path(), "mac");

    assert!(store.mirror_latest_dir().is_none());
    assert!(
        store
            .get_setting::<String>(SETTING_MIRROR_LATEST_DIR)
            .unwrap()
            .is_none()
    );

    let item = capture(&mut store, &[vec![text("hello disabled")]], None, &clock);
    assert!(!store.mirror_state_path().exists());

    erase(&mut store, item.id, &clock);
    assert!(!store.mirror_state_path().exists());
}

#[test]
fn enables_mirrors_independent_inodes_with_0600_and_protects_blobs_from_mutation() {
    let data = tempfile::tempdir().unwrap();
    let mirror_parent = tempfile::tempdir().unwrap();
    let mirror_dir = mirror_parent.path().join("Shelf");
    let clock = FakeClock::new(1_766_600_000_000);
    let mut store = open(data.path(), "mac");

    // Capture before enabling: enabling should immediately mirror the latest active item.
    let first = capture(&mut store, &[vec![text("before enable")]], None, &clock);
    let configured = store
        .set_mirror_latest_dir(Some(&mirror_dir))
        .unwrap()
        .unwrap();
    assert_eq!(configured, mirror_dir);
    assert_eq!(store.mirror_latest_dir(), Some(mirror_dir.as_path()));
    assert_eq!(
        fs::symlink_metadata(&mirror_dir).unwrap().mode() & 0o777,
        0o700
    );

    let txt_path = mirror_dir.join("latest.txt");
    assert_eq!(fs::read_to_string(&txt_path).unwrap(), "before enable");
    assert_eq!(
        fs::symlink_metadata(&txt_path).unwrap().mode() & 0o777,
        0o600
    );
    assert!(!has_stray_tmp_files(&mirror_dir));

    // Updating text overwrites latest.txt atomically.
    clock.advance(1_000);
    let second = capture(&mut store, &[vec![text("after update")]], None, &clock);
    assert_eq!(fs::read_to_string(&txt_path).unwrap(), "after update");
    assert_eq!(
        fs::symlink_metadata(&txt_path).unwrap().mode() & 0o777,
        0o600
    );
    assert!(!has_stray_tmp_files(&mirror_dir));

    // Large PNG (> INLINE_BLOB_MAX_BYTES) must be an independent 0o600 inode, never hard-linked.
    clock.advance(1_000);
    let png_bytes = large_png(42);
    let image = capture(
        &mut store,
        &[vec![rep("public.png", &png_bytes)]],
        None,
        &clock,
    );
    let png_path = mirror_dir.join("latest.png");
    let png_rep = image
        .representations
        .iter()
        .find(|r| r.uti == "public.png")
        .unwrap();
    let png_blob_path = store.blobs().blob_path(png_rep.blob_hash);
    assert_eq!(fs::read(&png_path).unwrap(), png_bytes);
    assert_eq!(
        fs::symlink_metadata(&png_path).unwrap().mode() & 0o777,
        0o600
    );
    assert!(png_blob_path.exists());
    assert_ne!(
        fs::symlink_metadata(&png_path).unwrap().ino(),
        fs::symlink_metadata(&png_blob_path).unwrap().ino(),
        "expected latest.png to use an independent inode from blobs/"
    );

    // Large ZIP (> INLINE_BLOB_MAX_BYTES) must also be an independent 0o600 inode.
    clock.advance(1_000);
    let zip_bytes = large_zip(99);
    let archive = capture(
        &mut store,
        &[vec![rep("public.zip-archive", &zip_bytes)]],
        None,
        &clock,
    );
    let zip_path = mirror_dir.join("latest.zip");
    let zip_rep = archive
        .representations
        .iter()
        .find(|r| r.uti == "public.zip-archive")
        .unwrap();
    let zip_blob_path = store.blobs().blob_path(zip_rep.blob_hash);
    assert_eq!(fs::read(&zip_path).unwrap(), zip_bytes);
    assert_eq!(
        fs::symlink_metadata(&zip_path).unwrap().mode() & 0o777,
        0o600
    );
    assert!(zip_blob_path.exists());
    assert_ne!(
        fs::symlink_metadata(&zip_path).unwrap().ino(),
        fs::symlink_metadata(&zip_blob_path).unwrap().ino(),
        "expected latest.zip to use an independent inode from blobs/"
    );

    // Mutate, overwrite, and truncate the mirrored files: immutable blobs must stay intact.
    write(&png_path, b"corrupted by external tool");
    write(&zip_path, b"");
    assert_eq!(
        store.content(image.id, png_rep.blob_hash).unwrap().unwrap(),
        png_bytes
    );
    assert_eq!(
        store
            .content(archive.id, zip_rep.blob_hash)
            .unwrap()
            .unwrap(),
        zip_bytes
    );
    assert!(!has_stray_tmp_files(&mirror_dir));

    // Earlier text mirror remains alongside latest.png and latest.zip.
    assert_eq!(fs::read_to_string(&txt_path).unwrap(), "after update");

    // Reopening store loads the cached setting automatically.
    drop(store);
    let reopened = open(data.path(), "mac");
    assert_eq!(reopened.mirror_latest_dir(), Some(mirror_dir.as_path()));
    drop(reopened);

    // Local-only clips never overwrite latest.txt.
    let mut store = open(data.path(), "mac");
    clock.advance(1_000);
    let _local = capture_local_only(&mut store, "secret-local-only", &clock);
    assert_eq!(fs::read_to_string(&txt_path).unwrap(), "after update");

    // Erasing the older unmirrored item leaves latest.txt intact.
    erase(&mut store, first.id, &clock);
    assert!(txt_path.exists());

    // Erasing the mirrored text item unlinks latest.txt immediately while leaving media files.
    erase(&mut store, second.id, &clock);
    assert!(!txt_path.exists());
    assert!(png_path.exists());
    assert!(zip_path.exists());

    // Erasing the remaining mirrored items unlinks them and clears the state file.
    erase(&mut store, image.id, &clock);
    assert!(!png_path.exists());
    erase(&mut store, archive.id, &clock);
    assert!(!zip_path.exists());
    assert!(!store.mirror_state_path().exists());
    assert!(!has_stray_tmp_files(&mirror_dir));
}

#[test]
fn recapturing_same_large_png_and_zip_leaves_no_stray_tmp_files() {
    let data = tempfile::tempdir().unwrap();
    let mirror = tempfile::tempdir().unwrap();
    let clock = FakeClock::new(1_766_600_000_000);
    let mut store = open(data.path(), "mac");
    store.set_mirror_latest_dir(Some(mirror.path())).unwrap();

    let png_bytes = large_png(7);
    let zip_bytes = large_zip(13);

    let img_one = capture(
        &mut store,
        &[vec![rep("public.png", &png_bytes)]],
        None,
        &clock,
    );
    clock.advance(1_000);
    let img_two = capture(
        &mut store,
        &[vec![rep("public.png", &png_bytes)]],
        None,
        &clock,
    );
    assert!(!has_stray_tmp_files(mirror.path()));

    clock.advance(1_000);
    let zip_one = capture(
        &mut store,
        &[vec![rep("public.zip-archive", &zip_bytes)]],
        None,
        &clock,
    );
    clock.advance(1_000);
    let zip_two = capture(
        &mut store,
        &[vec![rep("public.zip-archive", &zip_bytes)]],
        None,
        &clock,
    );
    assert!(!has_stray_tmp_files(mirror.path()));

    assert_eq!(img_one.id, img_two.id);
    assert_eq!(zip_one.id, zip_two.id);
    erase(&mut store, img_one.id, &clock);
    erase(&mut store, zip_one.id, &clock);
    assert!(!has_stray_tmp_files(mirror.path()));
    assert!(!mirror.path().join("latest.png").exists());
    assert!(!mirror.path().join("latest.zip").exists());
}

#[test]
fn cross_handle_disable_propagates_before_writing() {
    let data = tempfile::tempdir().unwrap();
    let mirror = tempfile::tempdir().unwrap();
    let clock = FakeClock::new(1_766_600_000_000);

    let mut handle_a = open(data.path(), "mac");
    handle_a.set_mirror_latest_dir(Some(mirror.path())).unwrap();
    let mut handle_b = open(data.path(), "mac");
    assert_eq!(handle_b.mirror_latest_dir(), Some(mirror.path()));

    capture(&mut handle_a, &[vec![text("initial")]], None, &clock);
    let txt_path = mirror.path().join("latest.txt");
    assert_eq!(fs::read_to_string(&txt_path).unwrap(), "initial");

    // Handle B disables mirroring; handle A still holds the stale cached Some(dir).
    handle_b.set_mirror_latest_dir(None).unwrap();
    assert!(!txt_path.exists());

    // Handle A ingests a new clip and must observe the disable without recreating latest.txt.
    clock.advance(1_000);
    capture(&mut handle_a, &[vec![text("after off")]], None, &clock);
    assert!(handle_a.mirror_latest_dir().is_none());
    assert!(!txt_path.exists());
}

#[test]
fn restore_older_clip_does_not_clobber_newer_and_mark_used_updates_mirror() {
    let data = tempfile::tempdir().unwrap();
    let mirror = tempfile::tempdir().unwrap();
    let clock = FakeClock::new(1_766_600_000_000);
    let mut store = open(data.path(), "mac");
    store.set_mirror_latest_dir(Some(mirror.path())).unwrap();

    let older = capture(&mut store, &[vec![text("older clip")]], None, &clock);
    clock.advance(5_000);
    let newer = capture(&mut store, &[vec![text("newer clip")]], None, &clock);
    let txt_path = mirror.path().join("latest.txt");
    assert_eq!(fs::read_to_string(&txt_path).unwrap(), "newer clip");

    // Hiding and restoring the older clip must not clobber the newer mirrored clip.
    assert!(store.hide_item(older.id, &clock).unwrap());
    assert_eq!(fs::read_to_string(&txt_path).unwrap(), "newer clip");
    assert!(store.restore_item(older.id).unwrap());
    assert_eq!(fs::read_to_string(&txt_path).unwrap(), "newer clip");

    // Bumping the older clip via mark_used promotes it to newest and updates latest.txt.
    clock.advance(5_000);
    assert!(store.mark_used(older.id, &clock).unwrap());
    assert_eq!(fs::read_to_string(&txt_path).unwrap(), "older clip");

    // Sanity check the newer item is still intact in the store.
    assert!(store.get_item(newer.id).unwrap().is_some());
}

#[test]
fn handful_mirrors_plain_text_manifest_as_latest_txt() {
    let data = tempfile::tempdir().unwrap();
    let mirror = tempfile::tempdir().unwrap();
    let clock = FakeClock::new(1_766_600_000_000);
    let mut store = open(data.path(), "mac");
    store.set_mirror_latest_dir(Some(mirror.path())).unwrap();

    let member = capture(&mut store, &[vec![text("first note")]], None, &clock);
    clock.advance(1_000);

    let manifest = HandfulManifest::new(
        Some("Release bundle".to_owned()),
        vec![HandfulMember {
            item_id: member.id,
            role: Some("notes".to_owned()),
        }],
    )
    .unwrap();
    let manifest_bytes = manifest.to_json_bytes().unwrap();
    let short_id = member.id.to_uuid_string();
    let plain = render_handful_plain_text(
        manifest.title.as_deref(),
        &[HandfulPlainSummary {
            short_id: &short_id[..8],
            role: Some("notes"),
            kind: "text",
            preview: "first note",
        }],
    );
    assert!(!plain.contains("first note"));

    capture(
        &mut store,
        &[vec![rep(HANDFUL_UTI, manifest_bytes), text(&plain)]],
        None,
        &clock,
    );

    let mirrored = fs::read_to_string(mirror.path().join("latest.txt")).unwrap();
    assert_eq!(mirrored, plain);
    assert!(!mirrored.contains("first note"));
    assert!(!mirror.path().join("latest.json").exists());
}

#[test]
fn hide_restore_retention_and_remote_sync_update_mirror() {
    let dir_a = tempfile::tempdir().unwrap();
    let dir_b = tempfile::tempdir().unwrap();
    let mirror_b = tempfile::tempdir().unwrap();
    let clock = FakeClock::new(1_766_600_000_000);
    let mut a = open(dir_a.path(), "mac");
    let mut b = open(dir_b.path(), "linux");
    b.set_mirror_latest_dir(Some(mirror_b.path())).unwrap();

    let item = capture(&mut a, &[vec![text("synced hello")]], None, &clock);
    let mut cursor = 0;
    send(&a, &mut b, &mut cursor, &clock);
    let txt_path = mirror_b.path().join("latest.txt");
    assert_eq!(fs::read_to_string(&txt_path).unwrap(), "synced hello");

    // Soft-delete hides latest.txt; restore puts it back.
    assert!(b.hide_item(item.id, &clock).unwrap());
    assert!(!txt_path.exists());
    assert!(b.restore_item(item.id).unwrap());
    assert_eq!(fs::read_to_string(&txt_path).unwrap(), "synced hello");

    // Remote tombstone immediately removes latest.txt.
    erase(&mut a, item.id, &clock);
    send(&a, &mut b, &mut cursor, &clock);
    assert!(!txt_path.exists());

    // Local retention purge removes latest.txt too.
    clock.advance(1_000);
    let old = capture(&mut b, &[vec![text("expiring clip")]], None, &clock);
    assert_eq!(fs::read_to_string(&txt_path).unwrap(), "expiring clip");
    let cutoff = clock.now_unix_ms() + 1;
    let report = b.erase_expired_locally(cutoff, 10, &clock).unwrap();
    assert_eq!(report.erased, 1);
    assert!(b.get_item(old.id).unwrap().is_none());
    assert!(!txt_path.exists());

    // Remote batch with a bogus op targeting a different item doesn't recreate anything.
    let fake_id = ItemId::from_unix_ms(clock.now_unix_ms(), [7; 10]);
    let op = SyncOp {
        op_id: ItemId::from_unix_ms(clock.now_unix_ms() + 1, [8; 10]),
        hlc: shelf_protocol::Hlc::new(clock.now_unix_ms() + 1, 0, DeviceId::new("other")),
        item_id: fake_id,
        kind: SyncOpKind::TombstoneItem {
            deleted_at_ms: clock.now_unix_ms(),
        },
    };
    b.apply_remote_sync_op(&op, &clock).unwrap();
    assert!(!txt_path.exists());
}

#[test]
fn rejects_invalid_paths_and_refuses_symlinks() {
    let data = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    let mirror = tempfile::tempdir().unwrap();
    let real_target_dir = outside.path().join("real-dir");
    fs::create_dir_all(&real_target_dir).unwrap();
    let symlink_dir = outside.path().join("link-dir");
    symlink(&real_target_dir, &symlink_dir).unwrap();

    let regular_file = outside.path().join("not-a-dir");
    write(&regular_file, b"file");

    let clock = FakeClock::new(1_766_600_000_000);
    let mut store = open(data.path(), "mac");

    // Configure a valid mirror first to ensure rejected updates leave it intact.
    store.set_mirror_latest_dir(Some(mirror.path())).unwrap();
    let existing = capture(&mut store, &[vec![text("safe text")]], None, &clock);
    assert!(mirror.path().join("latest.txt").exists());

    // Invalid paths must all be rejected (including paths traversing a symlink ancestor).
    assert!(validate_mirror_dir(Path::new("/")).is_err());
    assert!(validate_mirror_dir(Path::new("relative/shelf")).is_err());
    assert!(validate_mirror_dir(&outside.path().join("a/../b")).is_err());
    assert!(validate_mirror_dir(&symlink_dir).is_err());
    assert!(validate_mirror_dir(&symlink_dir.join("nested")).is_err());
    assert!(validate_mirror_dir(&regular_file).is_err());
    if let Some(home) = std::env::var_os("HOME").filter(|h| !h.is_empty()) {
        assert!(validate_mirror_dir(Path::new(&home)).is_err());
    }

    assert!(store.set_mirror_latest_dir(Some(&symlink_dir)).is_err());
    assert_eq!(store.mirror_latest_dir(), Some(mirror.path()));
    assert_eq!(
        fs::read_to_string(mirror.path().join("latest.txt")).unwrap(),
        "safe text"
    );

    // Replace latest.txt with a symlink pointing outside: Shelf must refuse to overwrite it.
    let victim = outside.path().join("victim.txt");
    write(&victim, b"do not touch");
    let link_target = mirror.path().join("latest.txt");
    fs::remove_file(&link_target).unwrap();
    symlink(&victim, &link_target).unwrap();

    clock.advance(1_000);
    let newer = capture(
        &mut store,
        &[vec![text("attacker overwrite")]],
        None,
        &clock,
    );
    assert!(store.mirror_item(&newer).is_err());
    assert!(
        fs::symlink_metadata(&link_target)
            .unwrap()
            .file_type()
            .is_symlink()
    );
    assert_eq!(fs::read_to_string(&victim).unwrap(), "do not touch");

    // Erasing must also refuse to unlink the symlink itself.
    erase(&mut store, existing.id, &clock);
    assert!(
        fs::symlink_metadata(&link_target)
            .unwrap()
            .file_type()
            .is_symlink()
    );
    assert_eq!(fs::read_to_string(&victim).unwrap(), "do not touch");
}

#[test]
fn switching_and_disabling_cleans_up_tracked_files_and_setting() {
    let data = tempfile::tempdir().unwrap();
    let dir_one = tempfile::tempdir().unwrap();
    let dir_two = tempfile::tempdir().unwrap();
    let clock = FakeClock::new(1_766_600_000_000);
    let mut store = open(data.path(), "mac");

    store.set_mirror_latest_dir(Some(dir_one.path())).unwrap();
    capture(&mut store, &[vec![text("hello mirror")]], None, &clock);
    assert!(dir_one.path().join("latest.txt").exists());
    // Leave an unrelated file untouched to prove only tracked latest.* files are removed.
    let unrelated = dir_one.path().join("keep.txt");
    write(&unrelated, b"user file");

    // Switching directory cleans tracked files from dir_one and populates dir_two.
    store.set_mirror_latest_dir(Some(dir_two.path())).unwrap();
    assert!(!dir_one.path().join("latest.txt").exists());
    assert!(unrelated.exists());
    assert_eq!(
        fs::read_to_string(dir_two.path().join("latest.txt")).unwrap(),
        "hello mirror"
    );

    // Disabling removes tracked files, state file, and SQLite setting.
    assert_eq!(store.set_mirror_latest_dir(None).unwrap(), None);
    assert!(store.mirror_latest_dir().is_none());
    assert!(!dir_two.path().join("latest.txt").exists());
    assert!(!store.mirror_state_path().exists());
    assert!(
        store
            .get_setting::<String>(SETTING_MIRROR_LATEST_DIR)
            .unwrap()
            .is_none()
    );

    // reload_mirror_latest_dir picks up external setting changes cleanly.
    store
        .set_setting(SETTING_MIRROR_LATEST_DIR, &dir_one.path().to_str().unwrap())
        .unwrap();
    assert_eq!(
        store.reload_mirror_latest_dir().unwrap(),
        Some(dir_one.path().to_path_buf())
    );
    assert_eq!(store.mirror_latest_dir(), Some(dir_one.path()));

    // Setting an invalid string causes reload to return None cleanly.
    store
        .set_setting(SETTING_MIRROR_LATEST_DIR, &"relative/bad")
        .unwrap();
    assert_eq!(store.reload_mirror_latest_dir().unwrap(), None);
    assert!(store.mirror_latest_dir().is_none());

    // Keep ShelfStore type referenced directly in case helper signatures change.
    let _: &ShelfStore = &store;
}
