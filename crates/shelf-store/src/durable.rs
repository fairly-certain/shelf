//! Crash-safe atomic filesystem helpers (designated `home(files)` for workspace lints).

use std::collections::BTreeSet;
use std::fs::{self, File};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

static TMP_SEQ: AtomicU64 = AtomicU64::new(0);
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
    write_all_atomic(&[(target, bytes)])
}

/// Atomically writes several files and returns once all of them, and their directory entries, have
/// reached the drive.
///
/// macOS separates handing bytes to the drive (`fsync`) from emptying the drive's own cache
/// (`F_FULLFSYNC`, about 4 ms). The slow one covers everything handed over before it, so it runs
/// once however many files there are.
#[expect(
    clippy::disallowed_methods,
    reason = "home(files): durable atomic write implementation"
)]
pub fn write_all_atomic(files: &[(&Path, &[u8])]) -> io::Result<()> {
    let mut temps: Vec<(PathBuf, File)> = Vec::with_capacity(files.len());
    let result = (|| -> io::Result<()> {
        let mut dirs: BTreeSet<&Path> = BTreeSet::new();
        for (target, bytes) in files {
            if let Some(parent) = named_parent(target) {
                if !parent.exists() {
                    fs::create_dir_all(parent)?;
                    dirs.extend(named_parent(parent));
                }
                dirs.insert(parent);
            }
            let tmp = temp_path(target);
            let mut file = File::create(&tmp)?;
            let written = file.write_all(bytes);
            temps.push((tmp, file));
            written?;
        }
        for (_, file) in &temps {
            flush(file)?;
        }
        for ((target, _), (tmp, _)) in files.iter().zip(&temps) {
            fs::rename(tmp, target)?;
        }
        for dir in dirs {
            flush(File::open(dir)?)?;
        }
        #[cfg(target_vendor = "apple")]
        if let Some((_, file)) = temps.last() {
            FLUSHES.fetch_add(1, Ordering::Relaxed);
            rustix::fs::fcntl_fullfsync(file)?;
        }
        Ok(())
    })();
    if result.is_err() {
        for (tmp, _) in &temps {
            drop(fs::remove_file(tmp));
        }
    }
    result
}

fn named_parent(path: &Path) -> Option<&Path> {
    path.parent().filter(|p| !p.as_os_str().is_empty())
}

fn temp_path(target: &Path) -> PathBuf {
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    let name = target
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("blob");
    target.with_file_name(format!(".{name}.{pid}.{seq}.tmp"))
}
