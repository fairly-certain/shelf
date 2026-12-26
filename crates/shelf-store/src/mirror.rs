//! Opt-in atomic virtual mirror (`~/Shelf/latest.*`, E5a).
//!
//! Disabled by default (`mirror_latest_dir == None` cached on [`ShelfStore`]). When disabled,
//! capture, remote sync apply, and erase pay only a single `Option::is_some()` branch with zero
//! SQLite queries, zero heap allocations, zero filesystem syscalls, and zero disk flushes.
//!
//! When enabled, the latest active non-local-only item per file extension is exposed as
//! `<mirror_dir>/latest.<ext>` as an **independent `0o600` inode** (never hard-linked to
//! immutable `blobs/` inodes), published via atomic sibling temp-file rename (no `fsync` since
//! `latest.*` is regenerable). On Linux, uncompressed on-disk blobs attempt `ioctl_ficlone` first
//! (copy-on-write independent inode on Btrfs/XFS) and fall back cleanly to `io::copy`.
//!
//! All mirror writes, unlinks, and `<data_dir>/mirror_latest_state.json` read-modify-write cycles
//! are serialised across processes via `flock` on `<data_dir>/mirror.lock`.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsStr;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::os::fd::OwnedFd;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Component, Path, PathBuf};
use std::str::FromStr;
use std::sync::atomic::{AtomicI64, AtomicU64, Ordering};

use rusqlite::{Connection, OptionalExtension, params};
use rustix::fs::{AtFlags, CWD, FileType, FlockOperation, Mode, OFlags};
use rustix::io::Errno;
use serde::{Deserialize, Serialize};
use shelf_core::AgentPolicy;
use shelf_protocol::formats::{
    HANDFUL_UTI, PASTEBOARD_SOURCE_UTI, WEB_CUSTOM_DATA_UTI, extension_for_uti, is_internal_format,
};
use shelf_protocol::{ClipItem, ContentKind, ItemId, RepresentationMeta};

use crate::StoreError;
use crate::address::SOURCE_URL_UTI;
use crate::blobs::ZSTD_MAGIC;
use crate::db::{ShelfStore, read_item};
use crate::ingest::decode_text;

/// SQLite `settings` key storing the opt-in `latest.*` mirror directory path.
pub const SETTING_MIRROR_LATEST_DIR: &str = "mirror_latest_dir";

/// Tracking file stored inside Shelf's private `data_dir` (never inside the mirror directory).
const MIRROR_STATE_FILENAME: &str = "mirror_latest_state.json";

/// Cross-process advisory lock file stored inside Shelf's private `data_dir`.
const MIRROR_LOCK_FILENAME: &str = "mirror.lock";

/// Maximum newer active items inspected when confirming no strictly newer item already owns `ext`.
const MAX_RECENCY_SCAN_ROWS: i64 = 128;

/// Monotonic sequence for sibling hidden temp filenames.
static MIRROR_TMP_SEQ: AtomicU64 = AtomicU64::new(0);

/// Tracked metadata for one mirrored extension. Accepts legacy bare `ItemId` strings on read.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
enum StoredMirrorEntry {
    Full {
        item_id: String,
        #[serde(default)]
        updated_at_ms: u64,
    },
    Legacy(String),
}

impl StoredMirrorEntry {
    fn item_id(&self) -> &str {
        match self {
            Self::Full { item_id, .. } | Self::Legacy(item_id) => item_id.as_str(),
        }
    }

    const fn updated_at_ms(&self) -> u64 {
        match self {
            Self::Full { updated_at_ms, .. } => *updated_at_ms,
            Self::Legacy(_) => 0,
        }
    }
}

/// Mapping of mirrored file extensions (`"txt"`, `"png"`, etc.) to tracked items plus any
/// extensions whose unlink failed and must be retried.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct MirrorState {
    #[serde(default)]
    files: BTreeMap<String, StoredMirrorEntry>,
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pending_removals: BTreeSet<String>,
}

/// Optional collector for remote sync batches so disabled stores perform zero allocations.
#[derive(Debug, Default)]
pub(crate) struct RemoteMirrorBatch {
    pub(crate) erased: Vec<ItemId>,
    pub(crate) touched: Vec<ItemId>,
}

#[derive(Debug)]
struct MirrorLockGuard {
    file: File,
}

impl Drop for MirrorLockGuard {
    fn drop(&mut self) {
        let _unlock = rustix::fs::flock(&self.file, FlockOperation::Unlock);
    }
}

#[expect(
    clippy::disallowed_methods,
    reason = "home(files): advisory flock file in data_dir serialising mirror state and writes"
)]
fn acquire_mirror_lock(lock_path: &Path) -> Result<MirrorLockGuard, StoreError> {
    let file = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(lock_path)?;
    loop {
        match rustix::fs::flock(&file, FlockOperation::LockExclusive) {
            Ok(()) => return Ok(MirrorLockGuard { file }),
            Err(Errno::INTR) => continue,
            Err(err) => return Err(io::Error::from(err).into()),
        }
    }
}

/// Validates an opt-in mirror directory path and creates missing components with `0o700`
/// permissions on Unix without traversing any symlink along the path.
///
/// Rejects relative paths, `/`, `$HOME` itself, paths containing `..`, symlinks at any prefix or
/// target component (allowing macOS's OS root `/var`, `/tmp`, and `/etc` links into `/private/`),
/// and existing non-directory files.
pub fn validate_mirror_dir(raw_dir: &Path) -> Result<PathBuf, StoreError> {
    let _fd = open_verified_mirror_dir(raw_dir, true)?;
    check_not_home_canonical(raw_dir)?;
    Ok(raw_dir.to_path_buf())
}

/// Opens an already-configured mirror directory step-by-step with `O_DIRECTORY | O_NOFOLLOW`
/// without creating it if missing.
fn verify_existing_mirror_dir_fd(dir: &Path) -> Result<OwnedFd, StoreError> {
    let fd = open_verified_mirror_dir(dir, false)?;
    check_not_home_canonical(dir)?;
    Ok(fd)
}

fn open_verified_mirror_dir(dir: &Path, create_missing: bool) -> Result<OwnedFd, StoreError> {
    check_mirror_path_rules(dir)?;
    let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC | OFlags::NOFOLLOW;
    let mut fd = rustix::fs::openat(CWD, "/", flags, Mode::empty())
        .map_err(|err| StoreError::Io(io::Error::from(err)))?;
    let components: Vec<Component<'_>> = dir.components().collect();
    let mut i = 0;
    while i < components.len() {
        match components[i] {
            Component::RootDir | Component::CurDir => {
                i += 1;
            }
            Component::ParentDir => {
                return Err(invalid_input("mirror directory must not contain '..'"));
            }
            Component::Prefix(_) => {
                return Err(invalid_input("unsupported mirror directory path prefix"));
            }
            Component::Normal(seg) => {
                #[cfg(target_os = "macos")]
                if i == 1
                    && let Some(target) = macos_root_system_symlink_name(seg)
                {
                    match rustix::fs::openat(&fd, seg, flags, Mode::empty()) {
                        Ok(next) => {
                            fd = next;
                            i += 1;
                            continue;
                        }
                        Err(Errno::LOOP | Errno::NOTDIR) => {
                            let link = fs::read_link(Path::new("/").join(seg))?;
                            if link == Path::new("private").join(target)
                                || link == Path::new("/private").join(target)
                            {
                                let priv_fd =
                                    rustix::fs::openat(&fd, "private", flags, Mode::empty())
                                        .map_err(|e| {
                                            map_dir_open_err(e, &fd, OsStr::new("private"))
                                        })?;
                                fd = rustix::fs::openat(&priv_fd, target, flags, Mode::empty())
                                    .map_err(|e| {
                                        map_dir_open_err(e, &priv_fd, OsStr::new(target))
                                    })?;
                                i += 1;
                                continue;
                            }
                            return Err(invalid_input(
                                "mirror directory path must not traverse a symlink",
                            ));
                        }
                        Err(err) => return Err(map_dir_open_err(err, &fd, seg)),
                    }
                }
                match rustix::fs::openat(&fd, seg, flags, Mode::empty()) {
                    Ok(next) => fd = next,
                    Err(Errno::NOENT) if create_missing => {
                        match rustix::fs::mkdirat(&fd, seg, Mode::RWXU) {
                            Ok(()) | Err(Errno::EXIST) => {}
                            Err(err) => return Err(StoreError::Io(io::Error::from(err))),
                        }
                        fd = rustix::fs::openat(&fd, seg, flags, Mode::empty())
                            .map_err(|err| map_dir_open_err(err, &fd, seg))?;
                    }
                    Err(err) => return Err(map_dir_open_err(err, &fd, seg)),
                }
                i += 1;
            }
        }
    }
    Ok(fd)
}

#[cfg(target_os = "macos")]
fn macos_root_system_symlink_name(seg: &OsStr) -> Option<&'static str> {
    match seg.to_str()? {
        "var" => Some("var"),
        "tmp" => Some("tmp"),
        "etc" => Some("etc"),
        _ => None,
    }
}

fn map_dir_open_err(err: Errno, parent_fd: &OwnedFd, seg: &OsStr) -> StoreError {
    if matches!(err, Errno::LOOP | Errno::NOTDIR)
        && let Ok(st) = rustix::fs::statat(parent_fd, seg, AtFlags::SYMLINK_NOFOLLOW)
    {
        let ft = FileType::from_raw_mode(st.st_mode);
        if ft == FileType::Symlink {
            return invalid_input("mirror directory path must not traverse a symlink");
        }
        if ft != FileType::Directory {
            return invalid_input("mirror directory path is not a directory");
        }
    }
    match err {
        Errno::LOOP => invalid_input("mirror directory path must not traverse a symlink"),
        Errno::NOTDIR => invalid_input("mirror directory path is not a directory"),
        other => StoreError::Io(io::Error::from(other)),
    }
}

fn check_mirror_path_rules(dir: &Path) -> Result<(), StoreError> {
    if !dir.is_absolute() {
        return Err(invalid_input("mirror directory must be an absolute path"));
    }
    if dir.as_os_str().is_empty() || dir.parent().is_none() {
        return Err(invalid_input(
            "mirror directory must not be the filesystem root",
        ));
    }
    if has_parent_dir(dir) {
        return Err(invalid_input("mirror directory must not contain '..'"));
    }
    if is_home_dir_lexical(dir) {
        return Err(invalid_input(
            "mirror directory must not be the home directory itself",
        ));
    }
    Ok(())
}

fn has_parent_dir(path: &Path) -> bool {
    path.components().any(|c| c == Component::ParentDir)
}

fn same_normalized_path(a: &Path, b: &Path) -> bool {
    let ca: Vec<Component<'_>> = a.components().collect();
    let cb: Vec<Component<'_>> = b.components().collect();
    ca == cb
}

fn is_home_dir_lexical(dir: &Path) -> bool {
    std::env::var_os("HOME")
        .filter(|h| !h.is_empty())
        .is_some_and(|home| same_normalized_path(dir, Path::new(&home)))
}

fn check_not_home_canonical(dir: &Path) -> Result<(), StoreError> {
    let Some(home) = std::env::var_os("HOME").filter(|h| !h.is_empty()) else {
        return Ok(());
    };
    if let (Ok(canon_dir), Ok(canon_home)) = (fs::canonicalize(dir), fs::canonicalize(home))
        && canon_dir == canon_home
    {
        return Err(invalid_input(
            "mirror directory must not be the home directory itself",
        ));
    }
    Ok(())
}

/// Reads SQLite's `PRAGMA data_version` on `conn`.
pub(crate) fn query_data_version(conn: &Connection) -> Result<i64, StoreError> {
    conn.prepare_cached("PRAGMA data_version")?
        .query_row([], |r| r.get(0))
        .map_err(StoreError::from)
}

/// Reads and lightly validates [`SETTING_MIRROR_LATEST_DIR`] from SQLite without touching the
/// target directory on disk (called once during `ShelfStore::open` and on explicit reload).
pub(crate) fn load_mirror_dir_from_db(conn: &Connection) -> Result<Option<PathBuf>, StoreError> {
    let raw: Option<String> = conn
        .query_row(
            "SELECT value_json FROM settings WHERE key = ?1",
            params![SETTING_MIRROR_LATEST_DIR],
            |r| r.get(0),
        )
        .optional()?;
    let Some(json) = raw else {
        return Ok(None);
    };
    let parsed = match serde_json::from_str::<Option<String>>(&json) {
        Ok(value) => value,
        Err(_) => return Ok(None),
    };
    let Some(value) = parsed else {
        return Ok(None);
    };
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    let path = PathBuf::from(trimmed);
    if check_mirror_path_rules(&path).is_err() {
        return Ok(None);
    }
    Ok(Some(path))
}

/// Refreshes cached mirror settings on `conn` when `PRAGMA data_version` differs from
/// `mirror_data_version`. Returns `Ok(false)` with zero extra queries when unchanged.
pub(crate) fn sync_cached_settings_on_conn(
    conn: &Connection,
    mirror_latest_dir: &mut Option<PathBuf>,
    mirror_data_version: &AtomicI64,
) -> Result<bool, StoreError> {
    let current_dv = query_data_version(conn)?;
    if current_dv == mirror_data_version.load(Ordering::Relaxed) {
        return Ok(false);
    }
    let dir = load_mirror_dir_from_db(conn)?;
    mirror_data_version.store(current_dv, Ordering::Relaxed);
    *mirror_latest_dir = dir;
    Ok(true)
}

impl ShelfStore {
    /// Returns the currently cached opt-in `latest.*` mirror directory, or `None` when disabled.
    #[must_use]
    pub fn mirror_latest_dir(&self) -> Option<&Path> {
        self.mirror_latest_dir.as_deref()
    }

    /// Re-reads [`SETTING_MIRROR_LATEST_DIR`] from SQLite and updates the cached path and
    /// `PRAGMA data_version` on `self`.
    pub fn reload_mirror_latest_dir(&mut self) -> Result<Option<PathBuf>, StoreError> {
        let current_dv = query_data_version(&self.conn)?;
        let dir = load_mirror_dir_from_db(&self.conn)?;
        self.mirror_data_version
            .store(current_dv, Ordering::Relaxed);
        self.mirror_latest_dir.clone_from(&dir);
        Ok(dir)
    }

    /// Refreshes cached settings (currently the opt-in `latest.*` mirror directory) when another
    /// SQLite connection has committed since the last check. Returns `Ok(false)` immediately with
    /// zero extra queries when `PRAGMA data_version` is unchanged.
    pub fn sync_cached_settings(&mut self) -> Result<bool, StoreError> {
        sync_cached_settings_on_conn(
            &self.conn,
            &mut self.mirror_latest_dir,
            &self.mirror_data_version,
        )
    }

    /// Refreshes the cached `latest.*` mirror directory if another SQLite connection has
    /// committed since the last check. Returns `Ok(true)` when a reload occurred.
    pub fn refresh_mirror_if_changed(&mut self) -> Result<bool, StoreError> {
        self.sync_cached_settings()
    }

    /// Enables, changes, or disables the opt-in `latest.*` mirror directory.
    ///
    /// When `Some(raw_dir)` is passed, validates/creates the directory (`0o700`), commits the
    /// setting, clears tracked `latest.*` files from any previous differing directory, and
    /// immediately mirrors the most recent active non-concealed item (if any).
    ///
    /// When `None` is passed, removes the setting from SQLite first (so concurrent processes stop
    /// writing immediately upon seeing the commit), then under `mirror.lock` removes all tracked
    /// `latest.*` files and retries any previously failed removals.
    pub fn set_mirror_latest_dir(
        &mut self,
        dir: Option<&Path>,
    ) -> Result<Option<PathBuf>, StoreError> {
        match dir {
            Some(raw_dir) => {
                let validated = validate_mirror_dir(raw_dir)?;
                let dir_str = validated
                    .to_str()
                    .ok_or_else(|| invalid_input("mirror directory path must be valid UTF-8"))?;
                let old_dir = self.mirror_latest_dir.clone();
                self.set_setting(SETTING_MIRROR_LATEST_DIR, &dir_str)?;
                self.mirror_latest_dir = Some(validated.clone());
                self.mirror_data_version
                    .store(query_data_version(&self.conn)?, Ordering::Relaxed);
                if let Some(old_dir) = old_dir.as_deref()
                    && !same_normalized_path(old_dir, &validated)
                {
                    let _guard = acquire_mirror_lock(&self.mirror_lock_path())?;
                    let state_path = self.mirror_state_path();
                    drop(remove_tracked_files(old_dir, &state_path));
                    remove_if_exists(&state_path);
                }
                if let Some(latest) = self.latest_item(None, Some(&AgentPolicy::default()))? {
                    self.mirror_item_best_effort(&latest);
                }
                Ok(Some(validated))
            }
            None => {
                let old_dir = self.mirror_latest_dir.clone();
                self.conn.execute(
                    "DELETE FROM settings WHERE key = ?1",
                    params![SETTING_MIRROR_LATEST_DIR],
                )?;
                self.mirror_latest_dir = None;
                self.mirror_data_version
                    .store(query_data_version(&self.conn)?, Ordering::Relaxed);
                let _guard = acquire_mirror_lock(&self.mirror_lock_path())?;
                let state_path = self.mirror_state_path();
                if let Some(old_dir) = old_dir.as_deref() {
                    let failed = remove_tracked_files(old_dir, &state_path);
                    if failed.is_empty() {
                        remove_if_exists(&state_path);
                    } else {
                        let remaining = MirrorState {
                            files: BTreeMap::new(),
                            pending_removals: failed,
                        };
                        drop(save_state(&state_path, &remaining));
                    }
                } else {
                    remove_if_exists(&state_path);
                }
                Ok(None)
            }
        }
    }

    pub(crate) fn mirror_state_path(&self) -> PathBuf {
        self.db_path
            .parent()
            .unwrap_or_else(|| Path::new("."))
            .join(MIRROR_STATE_FILENAME)
    }

    fn mirror_lock_path(&self) -> PathBuf {
        self.db_path
            .parent()
            .unwrap_or_else(|| Path::new("."))
            .join(MIRROR_LOCK_FILENAME)
    }

    /// Best-effort mirror update invoked after ingest / remote apply / restore / mark_used. Never
    /// fails the caller if the mirror directory was removed, is unwritable, or contains a symlink
    /// target.
    pub(crate) fn mirror_item_best_effort(&mut self, item: &ClipItem) {
        if item.deleted_at_ms.is_some() || item.is_local_only {
            return;
        }
        drop(self.sync_cached_settings());
        if self.mirror_latest_dir.is_none() {
            return;
        }
        drop(self.mirror_item(item));
    }

    /// Mirrors `item`'s primary user-facing representation into `<mirror_dir>/latest.<ext>` as
    /// an independent `0o600` inode under `mirror.lock`, refusing to clobber a newer active item.
    pub(crate) fn mirror_item(&self, item: &ClipItem) -> Result<Option<PathBuf>, StoreError> {
        if self.mirror_latest_dir.is_none() || item.deleted_at_ms.is_some() || item.is_local_only {
            return Ok(None);
        }
        let _guard = acquire_mirror_lock(&self.mirror_lock_path())?;

        // Re-check SQLite under mirror.lock so another process running `mirror --off` wins cleanly.
        let Some(dir) = load_mirror_dir_from_db(&self.conn)? else {
            return Ok(None);
        };
        // Re-query the item so an erase/hide that raced after our commit is never mirrored.
        let Some(current) = self.get_item(item.id)? else {
            return Ok(None);
        };
        if current.deleted_at_ms.is_some() || current.is_local_only {
            return Ok(None);
        }

        let dir_fd = verify_existing_mirror_dir_fd(&dir)?;
        let Some((rep, ext)) = select_mirror_representation(&current) else {
            return Ok(None);
        };

        let state_path = self.mirror_state_path();
        let mut state = load_state(&state_path);
        let state_dirty = retry_pending_removals(&dir_fd, &mut state);

        let current_id_str = current.id.to_string();
        if let Some(tracked) = state.files.get(ext)
            && tracked.item_id() != current_id_str
            && current.updated_at_ms < tracked.updated_at_ms()
            && self.is_live_non_local_item(tracked.item_id())
        {
            if state_dirty {
                drop(save_state(&state_path, &state));
            }
            return Ok(None);
        }
        if self.has_newer_live_item_for_ext(&current, ext)? {
            if state_dirty {
                drop(save_state(&state_path, &state));
            }
            return Ok(None);
        }

        let target_name = mirror_target_name(ext)?;
        let written =
            self.write_mirror_representation_at(current.id, rep, &dir_fd, &target_name)?;
        if !written {
            if state_dirty {
                drop(save_state(&state_path, &state));
            }
            return Ok(None);
        }

        state.pending_removals.remove(ext);
        state.files.insert(
            ext.to_owned(),
            StoredMirrorEntry::Full {
                item_id: current_id_str,
                updated_at_ms: current.updated_at_ms,
            },
        );
        save_state(&state_path, &state)?;
        Ok(Some(dir.join(target_name)))
    }

    /// Unlinks every tracked `latest.<ext>` currently mapped to any ID in `erased_ids`, and
    /// retries any previously failed removals. Entries whose unlink fails (other than `NotFound`)
    /// are retained in `pending_removals` for the next cleanup attempt.
    pub(crate) fn mirror_unlink_items(&mut self, erased_ids: &[ItemId]) {
        drop(self.sync_cached_settings());
        if self.mirror_latest_dir.is_none() {
            return;
        }
        let Ok(_guard) = acquire_mirror_lock(&self.mirror_lock_path()) else {
            return;
        };
        let state_path = self.mirror_state_path();
        let mut state = load_state(&state_path);
        if state.files.is_empty() && state.pending_removals.is_empty() {
            return;
        }
        let doomed: BTreeSet<String> = erased_ids.iter().map(ToString::to_string).collect();
        let matching_exts: Vec<String> = state
            .files
            .iter()
            .filter(|(_, entry)| doomed.contains(entry.item_id()))
            .map(|(ext, _)| ext.clone())
            .collect();
        if matching_exts.is_empty() && state.pending_removals.is_empty() {
            return;
        }

        let dir_opt = load_mirror_dir_from_db(&self.conn)
            .ok()
            .flatten()
            .or_else(|| self.mirror_latest_dir.clone());
        let Some(dir) = dir_opt else {
            return;
        };

        let dir_fd = match verify_existing_mirror_dir_fd(&dir) {
            Ok(fd) => Some(fd),
            Err(StoreError::Io(err)) if err.kind() == io::ErrorKind::NotFound => None,
            Err(StoreError::Io(err)) if err.kind() == io::ErrorKind::InvalidInput => {
                // Mirror dir itself was replaced with a symlink or non-directory; refuse to unlink
                // through it, and drop tracked mappings so we do not touch the attacker target.
                for ext in matching_exts {
                    state.files.remove(&ext);
                }
                state.pending_removals.clear();
                persist_or_remove_state(&state_path, &state);
                return;
            }
            Err(_) => {
                // Transient/permission error opening the mirror directory: retain for retry.
                for ext in matching_exts {
                    state.files.remove(&ext);
                    state.pending_removals.insert(ext);
                }
                persist_or_remove_state(&state_path, &state);
                return;
            }
        };

        if let Some(ref fd) = dir_fd {
            retry_pending_removals(fd, &mut state);
            for ext in matching_exts {
                match unlink_ext_at(fd, &ext) {
                    UnlinkOutcome::Removed | UnlinkOutcome::RefusedNotRegularFile => {
                        state.files.remove(&ext);
                        state.pending_removals.remove(&ext);
                    }
                    UnlinkOutcome::Failed => {
                        state.files.remove(&ext);
                        state.pending_removals.insert(ext);
                    }
                }
            }
        } else {
            // Directory no longer exists: tracked files are already gone.
            for ext in matching_exts {
                state.files.remove(&ext);
            }
            state.pending_removals.clear();
        }
        persist_or_remove_state(&state_path, &state);
    }

    /// Applies mirror removals and updates after a committed remote sync batch.
    pub(crate) fn mirror_after_remote_batch(&mut self, batch: &RemoteMirrorBatch) {
        drop(self.sync_cached_settings());
        if self.mirror_latest_dir.is_none() {
            return;
        }
        if !batch.erased.is_empty() {
            self.mirror_unlink_items(&batch.erased);
        }
        if batch.touched.is_empty() {
            return;
        }
        let erased_set: BTreeSet<ItemId> = batch.erased.iter().copied().collect();
        let mut seen = BTreeSet::new();
        let mut items = Vec::new();
        for id in &batch.touched {
            if erased_set.contains(id) || !seen.insert(*id) {
                continue;
            }
            if let Ok(Some(item)) = self.get_item(*id)
                && item.deleted_at_ms.is_none()
                && !item.is_local_only
            {
                items.push(item);
            }
        }
        items.sort_by_key(|item| std::cmp::Reverse(item.updated_at_ms));
        let mut updated_exts = BTreeSet::new();
        for item in &items {
            if let Some((_, ext)) = select_mirror_representation(item)
                && updated_exts.insert(ext)
            {
                self.mirror_item_best_effort(item);
            }
        }
    }

    fn is_live_non_local_item(&self, item_id_str: &str) -> bool {
        ItemId::from_str(item_id_str)
            .ok()
            .and_then(|id| self.get_item(id).ok().flatten())
            .is_some_and(|item| item.deleted_at_ms.is_none() && !item.is_local_only)
    }

    fn has_newer_live_item_for_ext(
        &self,
        current: &ClipItem,
        ext: &str,
    ) -> Result<bool, StoreError> {
        let current_recency: Option<i64> = self
            .conn
            .prepare_cached("SELECT recency FROM items WHERE id = ?1")?
            .query_row(params![current.id.to_string()], |r| r.get(0))
            .optional()?;
        let Some(current_recency) = current_recency else {
            return Ok(false);
        };
        let mut stmt = self.conn.prepare_cached(
            "SELECT id FROM items
             WHERE recency > ?1
               AND deleted_at_ms IS NULL
               AND is_local_only = 0
             ORDER BY recency DESC
             LIMIT ?2",
        )?;
        let candidate_ids: Vec<String> = stmt
            .query_map(params![current_recency, MAX_RECENCY_SCAN_ROWS], |r| {
                r.get(0)
            })?
            .collect::<Result<_, _>>()?;
        for id in candidate_ids {
            if let Some(other) = read_item(&self.conn, &id)?
                && other.updated_at_ms > current.updated_at_ms
                && select_mirror_representation(&other)
                    .is_some_and(|(_, other_ext)| other_ext == ext)
            {
                return Ok(true);
            }
        }
        Ok(false)
    }

    fn write_mirror_representation_at(
        &self,
        item_id: ItemId,
        rep: &RepresentationMeta,
        dir_fd: &OwnedFd,
        target_name: &str,
    ) -> Result<bool, StoreError> {
        let needs_utf16_decode = is_utf16_uti(&rep.uti);
        let tmp_name = temp_sibling_name(target_name);
        verify_target_not_symlink_at(dir_fd, target_name)?;

        if !needs_utf16_decode {
            let blob_path = self.blobs().blob_path(rep.blob_hash);
            if let Some(mut src_file) = open_uncompressed_blob_nofollow(&blob_path) {
                let tmp_file = create_tmp_file_at(dir_fd, &tmp_name)?;
                let copy_res = copy_file_independent_inode(&mut src_file, &tmp_file);
                return finish_tmp_replace(dir_fd, &tmp_name, target_name, tmp_file, copy_res);
            }
        }

        let Some(raw) = self.content(item_id, rep.blob_hash)? else {
            return Ok(false);
        };
        let bytes = if needs_utf16_decode {
            decode_text(&rep.uti, &raw).into_bytes()
        } else {
            raw
        };
        let mut tmp_file = create_tmp_file_at(dir_fd, &tmp_name)?;
        let write_res = tmp_file.write_all(&bytes);
        finish_tmp_replace(dir_fd, &tmp_name, target_name, tmp_file, write_res)
    }
}

fn is_utf16_uti(uti: &str) -> bool {
    matches!(
        uti,
        "public.utf16-plain-text" | "public.utf16-external-plain-text"
    )
}

fn is_skipped_uti(uti: &str) -> bool {
    is_internal_format(uti)
        || uti == SOURCE_URL_UTI
        || uti == HANDFUL_UTI
        || uti == PASTEBOARD_SOURCE_UTI
        || uti == WEB_CUSTOM_DATA_UTI
        || matches!(
            uti,
            "com.wiheads.paste"
                | "com.raycast.RestoredType"
                | "org.chromium.internal.source-rfh-token"
        )
}

fn is_safe_extension(ext: &str) -> bool {
    !ext.is_empty() && ext.len() <= 16 && ext.bytes().all(|b| b.is_ascii_alphanumeric())
}

fn safe_extension_for_uti(uti: &str) -> Option<&'static str> {
    if is_skipped_uti(uti) {
        return None;
    }
    let ext = extension_for_uti(uti);
    is_safe_extension(ext).then_some(ext)
}

fn mirror_target_name(ext: &str) -> Result<String, StoreError> {
    if !is_safe_extension(ext) {
        return Err(invalid_input("mirror file extension is not alphanumeric"));
    }
    Ok(format!("latest.{ext}"))
}

fn select_mirror_representation(item: &ClipItem) -> Option<(&RepresentationMeta, &'static str)> {
    const PLAIN_TEXT_UTIS: &[&str] = &[
        "public.utf8-plain-text",
        "public.plain-text",
        "public.text",
        "public.utf16-plain-text",
        "public.utf16-external-plain-text",
        "public.source-code",
    ];
    const STRUCTURED_TEXT_UTIS: &[&str] = &[
        "net.daringfireball.markdown",
        "public.json",
        "public.xml",
        "public.css",
        "public.comma-separated-values-text",
        "public.tab-separated-values-text",
        "public.html",
        "public.rtf",
        "public.url",
    ];
    const IMAGE_UTIS: &[&str] = &[
        "public.png",
        "public.jpeg",
        "public.webp",
        "org.webmproject.webp",
        "com.compuserve.gif",
        "public.svg-image",
        "public.heic",
        "public.heif",
        "public.tiff",
        "com.microsoft.bmp",
        "public.avif",
    ];

    let pick_from = |preferred: &[&str]| {
        for uti in preferred {
            if let Some(rep) = item.representations.iter().find(|r| r.uti == *uti)
                && let Some(ext) = safe_extension_for_uti(&rep.uti)
            {
                return Some((rep, ext));
            }
        }
        None
    };

    // Handful clips always mirror their plain-text manifest as latest.txt.
    if item.representations.iter().any(|r| r.uti == HANDFUL_UTI) {
        return pick_from(PLAIN_TEXT_UTIS).map(|(rep, _)| (rep, "txt"));
    }

    match item.kind {
        ContentKind::Image => {
            if let Some(found) = pick_from(IMAGE_UTIS) {
                return Some(found);
            }
            if let Some(rep) = item
                .representations
                .iter()
                .find(|r| r.mime.starts_with("image/") && safe_extension_for_uti(&r.uti).is_some())
                && let Some(ext) = safe_extension_for_uti(&rep.uti)
            {
                return Some((rep, ext));
            }
        }
        ContentKind::Text | ContentKind::Code | ContentKind::Link | ContentKind::Colour => {
            if let Some(found) = pick_from(PLAIN_TEXT_UTIS) {
                return Some(found);
            }
            if let Some(found) = pick_from(STRUCTURED_TEXT_UTIS) {
                return Some(found);
            }
        }
        ContentKind::File => {
            if let Some(found) = pick_from(&["public.file-url"]) {
                return Some(found);
            }
            if let Some(found) = pick_from(PLAIN_TEXT_UTIS) {
                return Some(found);
            }
            if let Some(found) = pick_from(&["com.adobe.pdf"]) {
                return Some(found);
            }
        }
    }

    item.representations
        .iter()
        .find_map(|rep| safe_extension_for_uti(&rep.uti).map(|ext| (rep, ext)))
}

fn open_uncompressed_blob_nofollow(path: &Path) -> Option<File> {
    let fd = rustix::fs::openat(
        CWD,
        path,
        OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW,
        Mode::empty(),
    )
    .ok()?;
    let mut file = File::from(fd);
    let meta = file.metadata().ok()?;
    if !meta.is_file() || meta.len() == 0 {
        return None;
    }
    let mut magic = [0u8; 4];
    let n = file.read(&mut magic).ok()?;
    if n >= ZSTD_MAGIC.len() && magic == ZSTD_MAGIC {
        return None;
    }
    file.seek(SeekFrom::Start(0)).ok()?;
    Some(file)
}

fn verify_target_not_symlink_at(dir_fd: &OwnedFd, target_name: &str) -> Result<(), StoreError> {
    match rustix::fs::statat(dir_fd, target_name, AtFlags::SYMLINK_NOFOLLOW) {
        Ok(st) => {
            let ft = FileType::from_raw_mode(st.st_mode);
            if ft == FileType::Symlink {
                return Err(invalid_input("refusing to overwrite symlink mirror target"));
            }
            if ft == FileType::Directory {
                return Err(invalid_input(
                    "refusing to overwrite directory mirror target",
                ));
            }
            Ok(())
        }
        Err(Errno::NOENT) => Ok(()),
        Err(err) => Err(StoreError::Io(io::Error::from(err))),
    }
}

fn temp_sibling_name(target_name: &str) -> String {
    let seq = MIRROR_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    format!(".{target_name}.{pid}.{seq}.tmp")
}

fn create_tmp_file_at(dir_fd: &OwnedFd, tmp_name: &str) -> Result<File, StoreError> {
    let fd = rustix::fs::openat(
        dir_fd,
        tmp_name,
        OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::CLOEXEC | OFlags::NOFOLLOW,
        Mode::RUSR | Mode::WUSR,
    )
    .map_err(|err| StoreError::Io(io::Error::from(err)))?;
    Ok(File::from(fd))
}

/// Produces an independent inode copy of `src` into `dst`. On Linux, attempts copy-on-write
/// `FICLONE` first and falls back cleanly to streaming `io::copy`.
fn copy_file_independent_inode(src: &mut File, dst: &File) -> io::Result<()> {
    #[cfg(target_os = "linux")]
    {
        if rustix::fs::ioctl_ficlone(dst, &*src).is_ok() {
            return Ok(());
        }
    }
    let mut writer = dst;
    io::copy(src, &mut writer)?;
    Ok(())
}

fn finish_tmp_replace(
    dir_fd: &OwnedFd,
    tmp_name: &str,
    target_name: &str,
    tmp_file: File,
    write_res: io::Result<()>,
) -> Result<bool, StoreError> {
    drop(tmp_file);
    let result = (|| -> Result<(), StoreError> {
        write_res?;
        verify_target_not_symlink_at(dir_fd, target_name)?;
        rustix::fs::renameat(dir_fd, tmp_name, dir_fd, target_name)
            .map_err(|err| StoreError::Io(io::Error::from(err)))?;
        Ok(())
    })();
    if result.is_err() {
        let _cleanup = rustix::fs::unlinkat(dir_fd, tmp_name, AtFlags::empty());
    }
    result.map(|()| true)
}

#[expect(
    clippy::disallowed_methods,
    reason = "home(files): atomic regenerable mirror state write inside data_dir"
)]
fn write_bytes_atomic_no_sync(target: &Path, bytes: &[u8]) -> Result<(), StoreError> {
    let seq = MIRROR_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    let name = target
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("state");
    let tmp = target.with_file_name(format!(".{name}.{pid}.{seq}.tmp"));
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&tmp)?;
    let result = (|| -> Result<(), StoreError> {
        file.write_all(bytes)?;
        drop(file);
        fs::rename(&tmp, target)?;
        Ok(())
    })();
    if result.is_err() {
        remove_if_exists(&tmp);
    }
    result
}

fn load_state(state_path: &Path) -> MirrorState {
    let Ok(bytes) = fs::read(state_path) else {
        return MirrorState::default();
    };
    serde_json::from_slice(&bytes).unwrap_or_default()
}

fn save_state(state_path: &Path, state: &MirrorState) -> Result<(), StoreError> {
    let json = serde_json::to_vec(state)?;
    write_bytes_atomic_no_sync(state_path, &json)
}

fn persist_or_remove_state(state_path: &Path, state: &MirrorState) {
    if state.files.is_empty() && state.pending_removals.is_empty() {
        remove_if_exists(state_path);
    } else {
        drop(save_state(state_path, state));
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum UnlinkOutcome {
    Removed,
    RefusedNotRegularFile,
    Failed,
}

fn unlink_ext_at(dir_fd: &OwnedFd, ext: &str) -> UnlinkOutcome {
    let Ok(target_name) = mirror_target_name(ext) else {
        return UnlinkOutcome::RefusedNotRegularFile;
    };
    match rustix::fs::statat(dir_fd, &target_name, AtFlags::SYMLINK_NOFOLLOW) {
        Ok(st) => {
            if FileType::from_raw_mode(st.st_mode) != FileType::RegularFile {
                return UnlinkOutcome::RefusedNotRegularFile;
            }
        }
        Err(Errno::NOENT) => return UnlinkOutcome::Removed,
        Err(_) => return UnlinkOutcome::Failed,
    }
    match rustix::fs::unlinkat(dir_fd, &target_name, AtFlags::empty()) {
        Ok(()) | Err(Errno::NOENT) => UnlinkOutcome::Removed,
        Err(_) => UnlinkOutcome::Failed,
    }
}

fn retry_pending_removals(dir_fd: &OwnedFd, state: &mut MirrorState) -> bool {
    if state.pending_removals.is_empty() {
        return false;
    }
    let pending: Vec<String> = state.pending_removals.iter().cloned().collect();
    let mut changed = false;
    for ext in pending {
        match unlink_ext_at(dir_fd, &ext) {
            UnlinkOutcome::Removed | UnlinkOutcome::RefusedNotRegularFile => {
                state.pending_removals.remove(&ext);
                changed = true;
            }
            UnlinkOutcome::Failed => {}
        }
    }
    changed
}

fn remove_tracked_files(dir: &Path, state_path: &Path) -> BTreeSet<String> {
    let state = load_state(state_path);
    let mut to_remove: BTreeSet<String> = state.files.keys().cloned().collect();
    to_remove.extend(state.pending_removals);
    if to_remove.is_empty() {
        return BTreeSet::new();
    }
    let dir_fd = match verify_existing_mirror_dir_fd(dir) {
        Ok(fd) => fd,
        Err(StoreError::Io(err)) if err.kind() == io::ErrorKind::NotFound => {
            return BTreeSet::new();
        }
        Err(StoreError::Io(err)) if err.kind() == io::ErrorKind::InvalidInput => {
            // Directory was replaced with a symlink or non-directory; never touch it.
            return BTreeSet::new();
        }
        Err(_) => return to_remove,
    };
    let mut failed = BTreeSet::new();
    for ext in to_remove {
        if unlink_ext_at(&dir_fd, &ext) == UnlinkOutcome::Failed {
            failed.insert(ext);
        }
    }
    failed
}

fn remove_if_exists(path: &Path) {
    match fs::remove_file(path) {
        Ok(()) => {}
        Err(err) if err.kind() == io::ErrorKind::NotFound => {}
        Err(_) => {}
    }
}

fn invalid_input(msg: &'static str) -> StoreError {
    StoreError::Io(io::Error::new(io::ErrorKind::InvalidInput, msg))
}
