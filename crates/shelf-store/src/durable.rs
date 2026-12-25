//! Crash-safe atomic filesystem helpers (designated `home(files)` for workspace lints).

use std::collections::BTreeSet;
use std::fs::{self, File};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

static TMP_SEQ: AtomicU64 = AtomicU64::new(0);
/// How many files are open at once while many are written. Linux often allows a process 1024.
const OPEN_AT_ONCE: usize = 128;
static FLUSHES: AtomicU64 = AtomicU64::new(0);

/// Times this process has waited for the drive here. For the work budgets in `shelf-climb`.
pub fn flushes() -> u64 {
    FLUSHES.load(Ordering::Relaxed)
}

fn flush(file: impl std::os::fd::AsFd) -> io::Result<()> {
    FLUSHES.fetch_add(1, Ordering::Relaxed);
    Ok(rustix::fs::fsync(file)?)
}

/// Atomically writes `bytes` to `target` through a sibling temp file, a flush and a rename.
pub fn write_atomic(target: &Path, bytes: &[u8]) -> io::Result<()> {
    write_all_atomic(&[(target, bytes)], None, true)
}

/// Atomically writes several files and returns once all of them, and their directory entries, have
/// reached the drive. Until then they are in `temp_dir`, or beside their targets without one.
///
/// macOS separates handing bytes to the drive (`fsync`) from emptying the drive's own cache
/// (`F_FULLFSYNC`, about 4 ms). The slow one covers everything handed over before it, so it runs
/// once however many files there are.
///
/// Without `reach_drive` nothing waits for the drive. Every reader still finds whole files, but they
/// can be lost or damaged if the machine stops. Only `ShelfStore::open_for_test_without_drive` asks
/// for that.
#[expect(
    clippy::disallowed_methods,
    reason = "home(files): durable atomic write implementation"
)]
pub(crate) fn write_all_atomic(
    files: &[(&Path, &[u8])],
    temp_dir: Option<&Path>,
    reach_drive: bool,
) -> io::Result<()> {
    let mut temps: Vec<PathBuf> = Vec::with_capacity(files.len());
    let result = (|| -> io::Result<()> {
        let mut dirs: BTreeSet<&Path> = BTreeSet::new();
        for group in files.chunks(OPEN_AT_ONCE) {
            let mut open = Vec::with_capacity(group.len());
            for (target, bytes) in group {
                if let Some(parent) = named_parent(target) {
                    if !parent.exists() {
                        fs::create_dir_all(parent)?;
                        dirs.extend(named_parent(parent));
                    }
                    dirs.insert(parent);
                }
                let tmp = temp_path(target, temp_dir);
                let mut file = File::create(&tmp)?;
                temps.push(tmp);
                file.write_all(bytes)?;
                open.push(file);
            }
            if reach_drive {
                for file in &open {
                    flush(file)?;
                }
            }
        }
        for ((target, _), tmp) in files.iter().zip(&temps) {
            fs::rename(tmp, target)?;
        }
        if !reach_drive {
            return Ok(());
        }
        for dir in dirs {
            flush(File::open(dir)?)?;
        }
        #[cfg(target_vendor = "apple")]
        if let Some((target, _)) = files.last() {
            FLUSHES.fetch_add(1, Ordering::Relaxed);
            rustix::fs::fcntl_fullfsync(File::open(target)?)?;
        }
        Ok(())
    })();
    if result.is_err() {
        for tmp in &temps {
            drop(fs::remove_file(tmp));
        }
    }
    result
}

fn named_parent(path: &Path) -> Option<&Path> {
    path.parent().filter(|p| !p.as_os_str().is_empty())
}

fn temp_path(target: &Path, temp_dir: Option<&Path>) -> PathBuf {
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    let name = target
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("blob");
    let name = format!(".{name}.{pid}.{seq}.tmp");
    match temp_dir {
        Some(dir) => dir.join(name),
        None => target.with_file_name(name),
    }
}
