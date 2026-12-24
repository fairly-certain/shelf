//! Crash-safe atomic filesystem helpers (designated `home(files)` for workspace lints).

use std::fs::{self, File};
use std::io::Write;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};

static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

/// Atomically writes `bytes` to `target` by creating a sibling temp file, flushing with
/// `sync_all`, and renaming into place.
#[expect(
    clippy::disallowed_methods,
    reason = "home(files): durable atomic write implementation"
)]
pub fn write_atomic(target: &Path, bytes: &[u8]) -> std::io::Result<()> {
    if let Some(parent) = target.parent() {
        fs::create_dir_all(parent)?;
    }
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    let file_name = target
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("blob");
    let tmp_path = target.with_file_name(format!(".{file_name}.{pid}.{seq}.tmp"));

    let write_res = (|| -> std::io::Result<()> {
        let mut f = File::create(&tmp_path)?;
        f.write_all(bytes)?;
        f.sync_all()?;
        Ok(())
    })();

    if let Err(err) = write_res {
        drop(fs::remove_file(&tmp_path));
        return Err(err);
    }

    if let Err(err) = fs::rename(&tmp_path, target) {
        drop(fs::remove_file(&tmp_path));
        return Err(err);
    }

    Ok(())
}
