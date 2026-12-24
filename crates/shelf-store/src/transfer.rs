//! Large content moving between paired devices: what a clip is still missing here, what this device
//! may hand to a peer, and the resumable partial files a transfer is collected in.
//!
//! A peer asks by clip, never by path. For a copied file the path comes from this device's own
//! journal entry for the capture, because the `items` row can be rewritten by a remote edit.

use std::fs::{self, File};
use std::io::{self, BufReader, ErrorKind, Read, Seek, SeekFrom, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::path::{Component, Path, PathBuf};
use std::time::{Duration, SystemTime};

use rusqlite::{OptionalExtension, Transaction, TransactionBehavior, params};
use rustix::fs::OFlags;
use serde::{Deserialize, Serialize};
use shelf_protocol::{
    ClipItem, ContentHash, FileEntry, ItemDetails, ItemId, ItemPresence, SyncOp, SyncOpKind,
};

use crate::{ShareState, ShelfStore, StoreError};

const PARTIAL_DIR: &str = "partial";
const FILES_DIR: &str = "files";
/// Longest file name we create, below the 255-byte limit of APFS and ext4.
const MAX_FILE_NAME_BYTES: usize = 240;
/// Origin written by the Paste importer and by captures made before devices had their own keys.
const LEGACY_ORIGIN: &str = if cfg!(target_os = "macos") {
    "local:mac"
} else {
    "local:linux"
};
/// Shown when a copied folder is asked for.
pub const FOLDERS_UNSUPPORTED: &str = "Folders can't be fetched yet";

/// One separately transferred piece of a clip.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ContentPart {
    /// A pasteboard representation, by the hash of its bytes.
    Blob(ContentHash),
    /// A copied file, by its position in the clip.
    File(u32),
}

/// A piece of a clip that is not on this device.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MissingPart {
    pub part: ContentPart,
    /// Size announced with the clip, or `None` when it was not recorded.
    pub byte_size: Option<u64>,
}

/// Why this device will not hand over a piece of a clip.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Unavailable {
    /// It was here and no longer is.
    Gone,
    /// The original file was edited or replaced after it was copied.
    Changed,
    /// This device never had it. Another one may.
    Elsewhere,
    /// Not possible, with a reason fit to show a person.
    Refused(String),
}

/// Permission to read one piece of a clip, checked against the store. Opening it touches the disk,
/// so do that without holding the store.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Grant {
    Blob {
        path: PathBuf,
        byte_size: u64,
    },
    File {
        path: PathBuf,
        byte_size: Option<u64>,
        modified_at_ms: Option<u64>,
    },
}

impl ShelfStore {
    /// Lists what a fetch of `item` would still have to transfer.
    #[must_use]
    pub fn missing_parts(&self, item: &ClipItem) -> Vec<MissingPart> {
        let mut missing: Vec<MissingPart> = Vec::new();
        for rep in &item.representations {
            let part = ContentPart::Blob(rep.blob_hash);
            if !self.blobs().has_blob(rep.blob_hash) && missing.iter().all(|m| m.part != part) {
                missing.push(MissingPart {
                    part,
                    byte_size: Some(rep.byte_size),
                });
            }
        }
        if let ItemDetails::File(meta) = &item.details
            && !self.was_copied_here(item)
        {
            for (index, entry) in (0u32..).zip(&meta.entries) {
                if self.fetched_file(item.id, index).is_none() {
                    missing.push(MissingPart {
                        part: ContentPart::File(index),
                        byte_size: entry.byte_size,
                    });
                }
            }
        }
        missing
    }

    /// Whether `item`'s full content is on this device or still on the one that captured it.
    #[must_use]
    pub fn item_presence(&self, item: &ClipItem) -> ItemPresence {
        let missing = self.missing_parts(item);
        if missing.is_empty() {
            ItemPresence::Here
        } else {
            ItemPresence::Remote {
                missing_bytes: missing
                    .iter()
                    .fold(0, |sum, m| sum.saturating_add(m.byte_size.unwrap_or(0))),
            }
        }
    }

    /// Paths on this device for a file clip's entries, in order: the originals for files copied
    /// here, the fetched copies otherwise. Entries that have not been fetched are left out, so
    /// check [`Self::item_presence`] first.
    #[must_use]
    pub fn local_file_paths(&self, item: &ClipItem) -> Vec<PathBuf> {
        let ItemDetails::File(meta) = &item.details else {
            return Vec::new();
        };
        if self.was_copied_here(item) {
            return meta
                .entries
                .iter()
                .map(|e| PathBuf::from(&e.path))
                .collect();
        }
        (0u32..)
            .zip(&meta.entries)
            .filter_map(|(index, _)| self.fetched_file(item.id, index))
            .collect()
    }

    fn was_copied_here(&self, item: &ClipItem) -> bool {
        item.origin_device == self.hlc.device_id
            || item.origin_device.as_str() == LEGACY_ORIGIN
            || matches!(self.captured_here(item.id), Ok(Some(_)))
    }

    /// The clip exactly as this device captured it. Only local captures are ever journalled, so a
    /// peer cannot forge or rewrite this.
    fn captured_here(&self, id: ItemId) -> Result<Option<ClipItem>, StoreError> {
        let payload: Option<String> = self
            .conn
            .prepare_cached(
                "SELECT payload_json FROM sync_ops
                 WHERE item_id = ?1 AND op_kind = 'insert_item' ORDER BY seq DESC LIMIT 1",
            )?
            .query_row(params![id.to_string()], |r| r.get(0))
            .optional()?;
        Ok(payload
            .and_then(|json| serde_json::from_str::<SyncOp>(&json).ok())
            .and_then(|op| match op.kind {
                SyncOpKind::InsertItem { item } => Some(*item),
                _ => None,
            }))
    }

    fn fetched_file(&self, id: ItemId, index: u32) -> Option<PathBuf> {
        let (name, size): (String, i64) = self
            .conn
            .prepare_cached(
                "SELECT file_name, byte_size FROM fetched_files
                 WHERE item_id = ?1 AND entry_index = ?2",
            )
            .ok()?
            .query_row(params![id.to_string(), index], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })
            .ok()?;
        let path = self.fetched_dir(id).join(index.to_string()).join(name);
        fs::metadata(&path)
            .is_ok_and(|meta| meta.is_file() && i64::try_from(meta.len()) == Ok(size))
            .then_some(path)
    }

    /// Decides whether a peer may have one piece of a clip.
    pub fn grant(
        &self,
        id: ItemId,
        part: ContentPart,
    ) -> Result<Result<Grant, Unavailable>, StoreError> {
        let Some(item) = self.get_item(id)? else {
            let known: bool = self.conn.query_row(
                "SELECT EXISTS(SELECT 1 FROM item_sync_state WHERE item_id = ?1)",
                params![id.to_string()],
                |r| r.get(0),
            )?;
            return Ok(Err(if known {
                Unavailable::Gone
            } else {
                Unavailable::Elsewhere
            }));
        };
        if self.share_state(id)? != ShareState::Active {
            return Ok(Err(Unavailable::Gone));
        }
        let captured = self.captured_here(id)?;
        // A device that only received the clip cannot say the original is gone.
        let lost = || {
            if captured.is_some() {
                Unavailable::Gone
            } else {
                Unavailable::Elsewhere
            }
        };
        Ok(match part {
            ContentPart::Blob(hash) => item
                .representations
                .iter()
                .find(|rep| rep.blob_hash == hash && self.blobs().has_blob(hash))
                .map(|rep| Grant::Blob {
                    path: self.blobs().blob_path(hash),
                    byte_size: rep.byte_size,
                })
                .ok_or_else(lost),
            ContentPart::File(index) => {
                let Some(captured) = &captured else {
                    return Ok(Err(Unavailable::Elsewhere));
                };
                if captured
                    .source_app
                    .as_ref()
                    .is_some_and(|app| app.bundle_id.starts_with("agent."))
                {
                    return Ok(Err(Unavailable::Refused(
                        "This file was added by an agent, not copied by you, so it is not sent"
                            .to_owned(),
                    )));
                }
                file_entry(captured, index)
                    .filter(|entry| Path::new(&entry.path).is_absolute())
                    .map(|entry| Grant::File {
                        path: PathBuf::from(&entry.path),
                        byte_size: entry.byte_size,
                        modified_at_ms: entry.modified_at_ms,
                    })
                    .ok_or(Unavailable::Gone)
            }
        })
    }

    /// Where the bytes of one piece are collected until it is complete.
    #[must_use]
    pub fn partial_path(&self, id: ItemId, part: ContentPart) -> PathBuf {
        let tag = match part {
            ContentPart::Blob(hash) => hash.to_hex(),
            ContentPart::File(index) => index.to_string(),
        };
        self.root_dir()
            .join(PARTIAL_DIR)
            .join(format!("{id}.{tag}.part"))
    }

    /// Makes a complete, verified piece visible. Returns `false`, and discards it, when the clip
    /// was deleted here in the meantime.
    #[expect(
        clippy::disallowed_methods,
        reason = "home(files): the bytes are already synced, and the rename must happen inside the transaction that proves the clip still exists"
    )]
    pub fn publish(&self, id: ItemId, received: &Received) -> Result<bool, StoreError> {
        // Taking the write lock orders this against a delete in another process: either the delete
        // is seen here, or it runs afterwards and removes what is published now.
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        let item = self
            .get_item(id)?
            .filter(|item| item.deleted_at_ms.is_none());
        let target = match received.part {
            ContentPart::Blob(hash) => item.map(|_| (self.blobs().blob_path(hash), None)),
            ContentPart::File(index) => {
                item.as_ref()
                    .and_then(|item| file_entry(item, index))
                    .map(|entry| {
                        let name = safe_file_name(&entry.file_name);
                        let dir = self.fetched_dir(id).join(index.to_string());
                        (dir.join(&name), Some((index, name)))
                    })
            }
        };
        let Some((target, file)) = target else {
            drop(fs::remove_file(&received.path));
            return Ok(false);
        };
        if let Some(dir) = target.parent() {
            if file.is_some() {
                create_private_dir(dir)?;
            } else {
                fs::create_dir_all(dir)?;
            }
        }
        fs::rename(&received.path, &target)?;
        if let Some((index, name)) = file {
            tx.execute(
                "INSERT OR REPLACE INTO fetched_files (item_id, entry_index, file_name, byte_size)
                 VALUES (?1, ?2, ?3, ?4)",
                params![
                    id.to_string(),
                    index,
                    name,
                    i64::try_from(received.byte_size).unwrap_or(i64::MAX)
                ],
            )?;
        }
        tx.commit()?;
        Ok(true)
    }

    /// Removes every file fetched for `id`, finished or not. Call after the clip is erased.
    pub fn forget_transfers(&self, id: ItemId) -> Result<(), StoreError> {
        self.conn.execute(
            "DELETE FROM fetched_files WHERE item_id = ?1",
            params![id.to_string()],
        )?;
        ignore_missing(fs::remove_dir_all(self.fetched_dir(id)))?;
        let prefix = format!("{id}.");
        for path in self.partials()? {
            if path
                .file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.starts_with(&prefix))
            {
                ignore_missing(fs::remove_file(path))?;
            }
        }
        Ok(())
    }

    /// Removes partial transfers nobody has continued for `max_age`.
    pub fn sweep_partials(&self, now: SystemTime, max_age: Duration) -> Result<(), StoreError> {
        for path in self.partials()? {
            let stale = fs::metadata(&path)
                .and_then(|meta| meta.modified())
                .is_ok_and(|modified| now.duration_since(modified).is_ok_and(|age| age >= max_age));
            if stale {
                ignore_missing(fs::remove_file(path))?;
            }
        }
        Ok(())
    }

    fn partials(&self) -> io::Result<Vec<PathBuf>> {
        match fs::read_dir(self.root_dir().join(PARTIAL_DIR)) {
            Ok(entries) => entries.map(|entry| Ok(entry?.path())).collect(),
            Err(err) if err.kind() == ErrorKind::NotFound => Ok(Vec::new()),
            Err(err) => Err(err),
        }
    }

    fn fetched_dir(&self, id: ItemId) -> PathBuf {
        self.root_dir().join(FILES_DIR).join(id.to_string())
    }

    fn root_dir(&self) -> &Path {
        self.db_path().parent().unwrap_or_else(|| Path::new("."))
    }
}

fn file_entry(item: &ClipItem, index: u32) -> Option<&FileEntry> {
    match &item.details {
        ItemDetails::File(meta) => meta.entries.get(usize::try_from(index).ok()?),
        _ => None,
    }
}

fn ignore_missing(result: io::Result<()>) -> io::Result<()> {
    match result {
        Err(err) if err.kind() == ErrorKind::NotFound => Ok(()),
        other => other,
    }
}

fn create_private_dir(dir: &Path) -> io::Result<()> {
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)
}

/// Turns a name chosen by another device into one that is safe to create here: a single component,
/// no control characters, never `.` or `..`, and short enough, with its extension kept.
#[must_use]
pub fn safe_file_name(raw: &str) -> String {
    let mut name: String = raw
        .chars()
        .map(|c| {
            if c.is_control() || matches!(c, '/' | '\\' | ':') {
                '_'
            } else {
                c
            }
        })
        .collect();
    if name.len() > MAX_FILE_NAME_BYTES {
        let ext = Path::new(&name)
            .extension()
            .and_then(|ext| ext.to_str())
            .filter(|ext| ext.len() <= 16)
            .map_or_else(String::new, |ext| format!(".{ext}"));
        name.truncate(name.floor_char_boundary(MAX_FILE_NAME_BYTES - ext.len()));
        name.push_str(&ext);
    }
    if name.trim().is_empty() || name == "." || name == ".." {
        "file".to_owned()
    } else {
        name
    }
}

/// Size and modified time of an open file, for noticing an edit while it is being read.
type Stamp = (u64, i64, i64);

fn stamp(meta: &fs::Metadata) -> Stamp {
    (meta.len(), meta.mtime(), meta.mtime_nsec())
}

/// Verified bytes of one piece of a clip, read in order and hashed as they go.
pub struct ContentSource {
    reader: SourceReader,
    hasher: blake3::Hasher,
    byte_size: u64,
    position: u64,
}

enum SourceReader {
    Blob(zstd::stream::Decoder<'static, BufReader<File>>),
    File { file: File, opened: Stamp },
}

impl std::fmt::Debug for ContentSource {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ContentSource")
            .field("byte_size", &self.byte_size)
            .field("position", &self.position)
            .finish_non_exhaustive()
    }
}

impl Grant {
    /// Opens the content once. Every later check is made on that open handle, so swapping the path
    /// afterwards cannot change what is read.
    pub fn open(&self) -> Result<ContentSource, Unavailable> {
        let (reader, byte_size) = match self {
            Self::Blob { path, byte_size } => {
                let file = File::open(path).map_err(|err| unavailable(&err))?;
                let decoder = zstd::stream::Decoder::new(file).map_err(|err| unavailable(&err))?;
                (SourceReader::Blob(decoder), *byte_size)
            }
            Self::File {
                path,
                byte_size,
                modified_at_ms,
            } => {
                let (file, meta) = open_copied_file(path, *byte_size, *modified_at_ms)?;
                let opened = stamp(&meta);
                (SourceReader::File { file, opened }, meta.len())
            }
        };
        Ok(ContentSource {
            reader,
            hasher: blake3::Hasher::new(),
            byte_size,
            position: 0,
        })
    }
}

/// Opens the file a clip was made from, or says why it is no longer that file.
#[expect(
    clippy::disallowed_methods,
    reason = "home(files): read-only open with flags that keep it from hanging or being redirected"
)]
fn open_copied_file(
    path: &Path,
    byte_size: Option<u64>,
    modified_at_ms: Option<u64>,
) -> Result<(File, fs::Metadata), Unavailable> {
    // `NONBLOCK` keeps a pipe put in the file's place from hanging the open. A link is followed only
    // when the recorded size and time can prove it still leads to the file that was copied.
    let traceable = byte_size.is_some() && modified_at_ms.is_some();
    let flags = if traceable {
        OFlags::NONBLOCK
    } else {
        OFlags::NONBLOCK | OFlags::NOFOLLOW
    };
    let file = fs::OpenOptions::new()
        .read(true)
        .custom_flags(i32::try_from(flags.bits()).unwrap_or(0))
        .open(path)
        .map_err(|err| unavailable(&err))?;
    let meta = file.metadata().map_err(|err| unavailable(&err))?;
    if meta.is_dir() {
        return Err(Unavailable::Refused(FOLDERS_UNSUPPORTED.to_owned()));
    }
    if !meta.is_file() {
        return Err(Unavailable::Changed);
    }
    let unchanged = match (byte_size, modified_at_ms) {
        (Some(size), Some(modified)) => meta.len() == size && unix_ms(&meta) == Some(modified),
        (Some(size), None) => meta.len() == size,
        (None, None) => true,
        (None, Some(_)) => false,
    };
    // Nothing ties a clip without a recorded time to this exact file, so no folder on the way may
    // have been swapped for a link either. Links owned by root (`/tmp`, `/var`) are part of the
    // system. The last check proves the path still leads to the open handle.
    let same_place = traceable || !passes_through_user_link(path);
    let same_file =
        fs::metadata(path).is_ok_and(|now| (now.dev(), now.ino()) == (meta.dev(), meta.ino()));
    if unchanged && same_place && same_file {
        Ok((file, meta))
    } else {
        Err(Unavailable::Changed)
    }
}

fn unix_ms(meta: &fs::Metadata) -> Option<u64> {
    let since = meta.modified().ok()?.duration_since(SystemTime::UNIX_EPOCH);
    u64::try_from(since.ok()?.as_millis()).ok()
}

fn passes_through_user_link(path: &Path) -> bool {
    path.components().any(|c| c == Component::ParentDir)
        || path.ancestors().skip(1).any(|dir| {
            fs::symlink_metadata(dir).map_or(true, |meta| meta.is_symlink() && meta.uid() != 0)
        })
}

fn unavailable(err: &io::Error) -> Unavailable {
    match err.kind() {
        ErrorKind::NotFound | ErrorKind::NotADirectory => Unavailable::Gone,
        ErrorKind::PermissionDenied => {
            Unavailable::Refused("The other machine does not let Shelf read this file".to_owned())
        }
        _ if err.raw_os_error() == Some(rustix::io::Errno::LOOP.raw_os_error()) => {
            Unavailable::Changed
        }
        _ => Unavailable::Refused(format!("The other machine could not read it: {err}")),
    }
}

impl ContentSource {
    /// Total size that will be read.
    #[must_use]
    pub const fn byte_size(&self) -> u64 {
        self.byte_size
    }

    /// Reads up to `max` more bytes. Empty means everything was read.
    pub fn read_chunk(&mut self, max: usize) -> Result<Vec<u8>, Unavailable> {
        let left = usize::try_from(self.byte_size - self.position).unwrap_or(usize::MAX);
        let mut buf = vec![0; max.min(left)];
        let read = match &mut self.reader {
            SourceReader::Blob(decoder) => decoder.read_exact(&mut buf),
            SourceReader::File { file, .. } => file.read_exact(&mut buf),
        };
        read.map_err(|err| match (&self.reader, err.kind()) {
            (SourceReader::File { .. }, ErrorKind::UnexpectedEof) => Unavailable::Changed,
            (SourceReader::Blob(_), _) => {
                Unavailable::Refused("The other machine's stored copy is damaged".to_owned())
            }
            _ => unavailable(&err),
        })?;
        self.hasher.update(&buf);
        self.position += buf.len() as u64;
        Ok(buf)
    }

    /// Fails when the file was edited since it was opened.
    pub fn check_unchanged(&self) -> Result<(), Unavailable> {
        match &self.reader {
            SourceReader::Blob(_) => Ok(()),
            SourceReader::File { file, opened } => {
                let meta = file.metadata().map_err(|err| unavailable(&err))?;
                if stamp(&meta) == *opened {
                    Ok(())
                } else {
                    Err(Unavailable::Changed)
                }
            }
        }
    }

    /// Digest of everything read so far.
    #[must_use]
    pub fn hash(&self) -> ContentHash {
        ContentHash(*self.hasher.finalize().as_bytes())
    }
}

/// An unfinished transfer on disk, held under an exclusive lock. Bytes survive a drop, a cancel or
/// a restart, and [`Self::open`] picks up from them.
#[derive(Debug)]
pub struct Partial {
    file: File,
    path: PathBuf,
    hasher: blake3::Hasher,
    len: u64,
}

/// A complete, verified piece, synced to disk and ready for [`ShelfStore::publish`].
#[derive(Debug)]
pub struct Received {
    part: ContentPart,
    path: PathBuf,
    byte_size: u64,
    _lock: File,
}

impl Partial {
    /// Opens or creates the partial at `path`, re-reading what it already holds. Returns `None`
    /// while another transfer has it.
    #[expect(
        clippy::disallowed_methods,
        reason = "home(files): an append-only partial is resumable by design and never visible as content"
    )]
    pub fn open(path: PathBuf) -> io::Result<Option<Self>> {
        if let Some(dir) = path.parent() {
            create_private_dir(dir)?;
        }
        let mut file = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .open(&path)?;
        match file.try_lock() {
            Ok(()) => {}
            Err(fs::TryLockError::WouldBlock) => return Ok(None),
            Err(fs::TryLockError::Error(err)) => return Err(err),
        }
        // The previous holder may have published or removed it between the open and the lock.
        let meta = file.metadata()?;
        if !fs::metadata(&path).is_ok_and(|now| now.ino() == meta.ino()) {
            return Ok(None);
        }
        let mut hasher = blake3::Hasher::new();
        hasher.update_reader(&mut file)?;
        Ok(Some(Self {
            len: hasher.count(),
            hasher,
            file,
            path,
        }))
    }

    /// Bytes held so far.
    #[must_use]
    #[expect(
        clippy::len_without_is_empty,
        reason = "an offset into a transfer, not a collection"
    )]
    pub const fn len(&self) -> u64 {
        self.len
    }

    /// Appends the next bytes.
    pub fn append(&mut self, bytes: &[u8]) -> io::Result<()> {
        self.file.write_all(bytes)?;
        self.hasher.update(bytes);
        self.len += bytes.len() as u64;
        Ok(())
    }

    /// Starts over from nothing.
    pub fn restart(&mut self) -> io::Result<()> {
        self.file.set_len(0)?;
        self.file.seek(SeekFrom::Start(0))?;
        self.hasher.reset();
        self.len = 0;
        Ok(())
    }

    /// Deletes the partial and everything in it.
    pub fn discard(self) -> io::Result<()> {
        ignore_missing(fs::remove_file(&self.path))
    }

    /// Digest of the bytes held so far.
    #[must_use]
    pub fn hash(&self) -> ContentHash {
        ContentHash(*self.hasher.finalize().as_bytes())
    }

    /// Syncs a complete transfer and readies it for [`ShelfStore::publish`]. The caller has already
    /// compared [`Self::hash`]. Blobs are compressed here, from disk, as the blob store expects.
    #[expect(
        clippy::disallowed_methods,
        reason = "home(files): compresses into a sibling temporary file that publish renames"
    )]
    pub fn finish(mut self, part: ContentPart) -> io::Result<Received> {
        let byte_size = self.len;
        if matches!(part, ContentPart::File(_)) {
            self.file.sync_all()?;
            return Ok(Received {
                part,
                path: self.path,
                byte_size,
                _lock: self.file,
            });
        }
        let path = self.path.with_extension("zst");
        let packed = fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(&path)?;
        self.file.seek(SeekFrom::Start(0))?;
        zstd::stream::copy_encode(&mut self.file, &packed, 3)?;
        packed.sync_all()?;
        fs::remove_file(&self.path)?;
        Ok(Received {
            part,
            path,
            byte_size,
            _lock: self.file,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_from_another_device_stay_inside_their_folder() {
        assert_eq!(safe_file_name("report.pdf"), "report.pdf");
        assert_eq!(safe_file_name(".env"), ".env");
        assert_eq!(safe_file_name("../../.ssh/id"), ".._.._.ssh_id");
        assert_eq!(safe_file_name(".."), "file");
        assert_eq!(safe_file_name("a\nb\0c"), "a_b_c");
        let long = safe_file_name(&format!("{}.tar", "é".repeat(200)));
        assert!(long.len() <= MAX_FILE_NAME_BYTES);
        assert!(Path::new(&long).extension().is_some_and(|ext| ext == "tar"));
    }

    /// Clips made before sizes and times were recorded have only a path to go by.
    #[test]
    fn a_legacy_file_is_not_followed_through_links_put_there_later() {
        use std::os::unix::fs::symlink;
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let at = |rel: &str| root.join(rel);
        for rel in ["real/note.txt", "secret/note.txt"] {
            crate::durable::write_atomic(&at(rel), rel.as_bytes()).unwrap();
        }
        let open = |rel: &str, size, time| open_copied_file(&at(rel), size, time).map(|_| ());
        assert_eq!(open("real/note.txt", None, None), Ok(()));
        assert_eq!(open("real/note.txt", Some(13), None), Ok(()));
        assert_eq!(
            open("real/note.txt", Some(12), None),
            Err(Unavailable::Changed)
        );
        assert_eq!(
            open("real/note.txt", None, Some(1)),
            Err(Unavailable::Changed)
        );

        symlink(at("secret/note.txt"), at("link.txt")).unwrap();
        symlink(at("secret"), at("swapped")).unwrap();
        for rel in ["link.txt", "swapped/note.txt", "swapped/../real/note.txt"] {
            assert_eq!(open(rel, None, None), Err(Unavailable::Changed), "{rel}");
        }
        // With a size and time on record a link is fine while it leads to the same file.
        let meta = fs::metadata(at("secret/note.txt")).unwrap();
        let (size, time) = (Some(meta.len()), unix_ms(&meta));
        assert_eq!(open("link.txt", size, time), Ok(()));
        assert_eq!(open("link.txt", Some(1), time), Err(Unavailable::Changed));
        assert_eq!(open("missing", size, time), Err(Unavailable::Gone));
    }

    #[test]
    fn a_partial_keeps_its_bytes_and_has_one_writer() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("partial").join("x.part");
        let mut first = Partial::open(path.clone()).unwrap().unwrap();
        first.append(b"hello ").unwrap();
        assert!(Partial::open(path.clone()).unwrap().is_none());
        drop(first);
        let mut again = Partial::open(path).unwrap().unwrap();
        assert_eq!(again.len(), 6);
        again.append(b"world").unwrap();
        assert_eq!(again.hash(), shelf_core::hash_bytes(b"hello world"));
    }
}
