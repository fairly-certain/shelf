//! Putting a clip's files on disk.
//!
//! A file is only ever written inside the write transaction that adds or finds the clip it belongs
//! to. Erasing removes files under the same lock, so it either sees the file or runs before the
//! clip is looked up and nothing is written.

use std::io;
use std::path::{Path, PathBuf};

use rusqlite::{Connection, Transaction};

use crate::StoreError;
use crate::blobs::{BlobStore, StagedFile};
use crate::durable::write_all_atomic;
use crate::erase::is_referenced;
use shelf_protocol::ContentHash;

/// Files on their way to disk in one transaction. Dropped before [`commit`], it takes back what it
/// wrote. Declare it after the transaction, so that this happens while the lock is still held.
#[derive(Debug, Default)]
pub(crate) struct Landing<'a> {
    files: &'a [StagedFile],
    wanted: Vec<&'a StagedFile>,
    written: Vec<PathBuf>,
}

impl<'a> Landing<'a> {
    /// Picks the files that are not already safely stored. Call it before the transaction adds rows
    /// that refer to them: only a file that a committed row relies on is known to have reached the
    /// drive. One that has been damaged since is replaced, so copying a thing again repairs it.
    pub(crate) fn plan(conn: &Connection, files: &'a [StagedFile]) -> Result<Self, StoreError> {
        let mut wanted: Vec<&StagedFile> = Vec::new();
        for file in files {
            let settled = is_referenced(conn, file.hash, file.role)?
                && std::fs::read(&file.path).is_ok_and(|stored| stored == file.bytes);
            if !settled && wanted.iter().all(|other| other.path != file.path) {
                wanted.push(file);
            }
        }
        Ok(Self {
            files,
            wanted,
            written: Vec::new(),
        })
    }

    /// Whether this file came with this transaction, already stored or not.
    pub(crate) fn brings(&self, hash: ContentHash, role: i64) -> bool {
        self.files
            .iter()
            .any(|file| file.hash == hash && file.role == role)
    }

    /// Writes the planned files that a clip or an app now refers to, with one flush for all of them.
    /// They reach the drive before the rows are committed, so a crash can leave a file without a
    /// row but never a row without its file.
    pub(crate) fn write(&mut self, conn: &Connection, blobs: &BlobStore) -> Result<(), StoreError> {
        let mut files: Vec<(&Path, &[u8])> = Vec::new();
        for file in &self.wanted {
            if is_referenced(conn, file.hash, file.role)? {
                files.push((&file.path, &file.bytes));
            }
        }
        if files.is_empty() {
            return Ok(());
        }
        let new = files.iter().filter(|(path, _)| !path.exists());
        self.written.extend(new.map(|(path, _)| path.to_path_buf()));
        write_all_atomic(&files, Some(blobs.unfinished_dir()), blobs.reach_drive)?;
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

impl Drop for Landing<'_> {
    fn drop(&mut self) {
        for path in &self.written {
            drop(std::fs::remove_file(path));
        }
    }
}

/// Commits the rows and keeps the files. If the commit fails, the files go before the lock does.
pub(crate) fn commit(tx: Transaction<'_>, mut landing: Landing<'_>) -> Result<(), StoreError> {
    tx.execute_batch("COMMIT")?;
    landing.written.clear();
    Ok(())
}
