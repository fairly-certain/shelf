//! Putting a clip's files on disk.
//!
//! A file is only ever written inside the write transaction that adds or finds the clip it belongs
//! to. Erasing removes files under the same lock, so it either sees the file or runs before the
//! clip is looked up and nothing is written.

use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use rusqlite::{Connection, OptionalExtension, Transaction, params};

use crate::StoreError;
use crate::blobs::{BlobStore, StagedFile, StagedView};
use crate::durable::write_all_atomic;
use crate::erase::is_referenced;
use crate::schema::{ROLE_BLOB, ROLE_THUMB};
use shelf_protocol::ContentHash;

static THUMB_TMP_SEQ: AtomicU64 = AtomicU64::new(0);
static LANDING_MARKER_SEQ: AtomicU64 = AtomicU64::new(0);

/// Files on their way to disk in one transaction. Dropped before [`commit`], it takes back what it
/// wrote. Declare it after the transaction, so that this happens while the lock is still held.
#[derive(Debug)]
pub(crate) struct Landing<'a, T: StagedView = StagedFile> {
    files: &'a [T],
    wanted: Vec<&'a T>,
    written: Vec<PathBuf>,
    /// Intent breadcrumb in `unfinished/` listing new on-disk `(role, hash)` entries until
    /// `COMMIT` finishes, so a `SIGKILL` after `rename` and before `COMMIT` never strands an
    /// unreferenced blob or thumbnail on disk.
    marker: Option<PathBuf>,
}

impl Default for Landing<'_, StagedFile> {
    fn default() -> Self {
        Self {
            files: &[],
            wanted: Vec::new(),
            written: Vec::new(),
            marker: None,
        }
    }
}

impl<'a, T: StagedView> Landing<'a, T> {
    /// Picks the files that are not already safely stored. Call it before the transaction adds rows
    /// that refer to them: only a file that a committed row relies on is known to have reached the
    /// drive. One that has been damaged since is replaced, so copying a thing again repairs it.
    pub(crate) fn plan(conn: &Connection, files: &'a [T]) -> Result<Self, StoreError> {
        if files.is_empty() {
            return Ok(Self {
                files,
                wanted: Vec::new(),
                written: Vec::new(),
                marker: None,
            });
        }
        let mut wanted: Vec<&T> = Vec::new();
        for file in files {
            let settled = if file.inline() {
                is_referenced(conn, file.hash(), file.role())?
                    && conn
                        .prepare_cached("SELECT bytes FROM inline_blobs WHERE hash = ?1")?
                        .query_row(params![file.hash().0], |r| {
                            Ok(r.get_ref(0)?
                                .as_bytes()
                                .is_ok_and(|stored| stored == file.bytes()))
                        })
                        .optional()?
                        .unwrap_or(false)
            } else {
                is_referenced(conn, file.hash(), file.role())?
                    && std::fs::read(file.path()).is_ok_and(|stored| stored == file.bytes())
            };
            if !settled
                && wanted
                    .iter()
                    .all(|other| other.hash() != file.hash() || other.role() != file.role())
            {
                wanted.push(file);
            }
        }
        Ok(Self {
            files,
            wanted,
            written: Vec::new(),
            marker: None,
        })
    }

    /// Whether this file came with this transaction, already stored or not.
    pub(crate) fn brings(&self, hash: ContentHash, role: i64) -> bool {
        self.files
            .iter()
            .any(|file| file.hash() == hash && file.role() == role)
    }

    /// Writes the planned files that a clip or an app now refers to. Inline blobs land directly in
    /// SQLite's `inline_blobs` table inside the active transaction (zero extra temp files and zero
    /// `F_FULLFSYNC` calls). On-disk files reach the drive before the rows are committed, with one
    /// flush for all of them.
    pub(crate) fn write(&mut self, conn: &Connection, blobs: &BlobStore) -> Result<(), StoreError> {
        let mut blob_files: Vec<(&Path, &[u8])> = Vec::new();
        let mut thumb_files: Vec<(&Path, &[u8])> = Vec::new();
        let mut marker_entries: Vec<(i64, ContentHash)> = Vec::new();
        for file in &self.wanted {
            if !is_referenced(conn, file.hash(), file.role())? {
                continue;
            }
            if file.inline() {
                conn.prepare_cached(
                    "INSERT OR REPLACE INTO inline_blobs (hash, bytes) VALUES (?1, ?2)",
                )?
                .execute(params![file.hash().0, file.bytes()])?;
            } else if file.role() == ROLE_BLOB {
                if !file.path().exists() {
                    marker_entries.push((ROLE_BLOB, file.hash()));
                }
                blob_files.push((file.path(), file.bytes()));
            } else {
                if !file.path().exists() {
                    marker_entries.push((ROLE_THUMB, file.hash()));
                }
                thumb_files.push((file.path(), file.bytes()));
            }
        }
        if !marker_entries.is_empty() {
            self.marker = Some(write_landing_marker(
                blobs.unfinished_dir(),
                &marker_entries,
            )?);
        }
        if !thumb_files.is_empty() {
            let new = thumb_files.iter().filter(|(path, _)| !path.exists());
            self.written.extend(new.map(|(path, _)| path.to_path_buf()));
            write_thumbs_atomic(&thumb_files, blobs.unfinished_dir())?;
        }
        if !blob_files.is_empty() {
            let new = blob_files.iter().filter(|(path, _)| !path.exists());
            self.written.extend(new.map(|(path, _)| path.to_path_buf()));
            write_all_atomic(&blob_files, Some(blobs.unfinished_dir()), blobs.reach_drive)?;
        }
        Ok(())
    }

    /// Moves a file that is already on the drive into its place.
    #[expect(
        clippy::disallowed_methods,
        reason = "home(files): the bytes are already synced, and the rename must happen inside the transaction that proves the clip still exists"
    )]
    pub(crate) fn move_in(&mut self, from: &Path, to: PathBuf) -> io::Result<()> {
        let is_new = !to.exists();
        std::fs::rename(from, &to)?;
        if is_new {
            self.written.push(to);
        }
        Ok(())
    }
}

impl<T: StagedView> Drop for Landing<'_, T> {
    fn drop(&mut self) {
        for path in &self.written {
            drop(std::fs::remove_file(path));
        }
        if let Some(marker) = &self.marker {
            drop(std::fs::remove_file(marker));
        }
    }
}

/// Records the hashes and roles a transaction is about to move into `blobs/` or `thumbs/`, so
/// recovery under the write lock can reap any file whose `COMMIT` never landed.
#[expect(
    clippy::disallowed_methods,
    reason = "home(files): short-lived crash-recovery breadcrumb in unfinished/ removed right after COMMIT"
)]
fn write_landing_marker(
    unfinished_dir: &Path,
    entries: &[(i64, ContentHash)],
) -> io::Result<PathBuf> {
    let seq = LANDING_MARKER_SEQ.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    let path = unfinished_dir.join(format!(".landing.{pid}.{seq}.ref"));
    let mut body = String::with_capacity(entries.len() * 72);
    for (role, hash) in entries {
        let kind = if *role == ROLE_BLOB { "blob" } else { "thumb" };
        body.push_str(kind);
        body.push(' ');
        body.push_str(&hash.to_hex());
        body.push('\n');
    }
    std::fs::write(&path, body.as_bytes())?;
    Ok(path)
}

/// Atomically writes regenerable WebP thumbnails via temp files in `temp_dir` + rename without
/// `fsync`, because thumbnails can always be rebuilt from their source blobs.
#[expect(
    clippy::disallowed_methods,
    reason = "home(files): thumbnails are a regenerable cache; atomic temp-file + rename keeps them whole without fsync"
)]
fn write_thumbs_atomic(files: &[(&Path, &[u8])], temp_dir: &Path) -> io::Result<()> {
    let mut temps: Vec<PathBuf> = Vec::with_capacity(files.len());
    let pid = std::process::id();
    let result = (|| -> io::Result<()> {
        for (target, bytes) in files {
            if let Some(parent) = target.parent().filter(|p| !p.as_os_str().is_empty())
                && !parent.exists()
            {
                std::fs::create_dir_all(parent)?;
            }
            let seq = THUMB_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
            let name = target
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("thumb");
            let tmp = temp_dir.join(format!(".thumb.{name}.{pid}.{seq}.tmp"));
            let mut file = std::fs::File::create(&tmp)?;
            temps.push(tmp);
            file.write_all(bytes)?;
        }
        for ((target, _), tmp) in files.iter().zip(&temps) {
            std::fs::rename(tmp, target)?;
        }
        Ok(())
    })();
    if result.is_err() {
        for tmp in &temps {
            drop(std::fs::remove_file(tmp));
        }
    }
    result
}

/// Commits the rows and keeps the files. If the commit fails, the files go before the lock does.
pub(crate) fn commit<T: StagedView>(
    tx: Transaction<'_>,
    mut landing: Landing<'_, T>,
) -> Result<(), StoreError> {
    tx.execute_batch("COMMIT")?;
    landing.written.clear();
    Ok(())
}
