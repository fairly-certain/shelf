//! `shelf-sense` CLI: on-demand out-of-process OCR indexer for Shelf.

use std::collections::HashSet;
use std::fs::{self, DirBuilder, OpenOptions};
use std::io::{self, Write};
#[cfg(unix)]
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::thread;
use std::time::{Duration, Instant, SystemTime};

use serde::Serialize;
use shelf_core::{Clock, SystemClock};
use shelf_protocol::{DeviceId, ItemId};
use shelf_sense::zstd_sniff::sniff_image_ext;
use shelf_sense::{OcrBackend, SenseError, notify_shelf_sock};
use shelf_store::{OcrPendingImage, OcrStats, ShelfStore, StoreConfig, default_data_dir};

const DEFAULT_BATCH: usize = 16;
const DEFAULT_IDLE_EXIT_SECS: u64 = 30;
const DEFAULT_POLL_MS: u64 = 1_000;
/// Leftover batch dirs older than this inside `<data_dir>/tmp` are swept on startup (covers
/// SIGKILL/crash cleanup without requiring `unsafe` signal handlers under `unsafe_code = "forbid"`).
const STALE_TEMP_DIR_AGE: Duration = Duration::from_secs(300);
const TEMP_DIR_PREFIX: &str = "shelf-sense-";

#[derive(Debug)]
enum Command {
    Ocr {
        data_dir: PathBuf,
        limit: Option<usize>,
        batch: usize,
        dry_run: bool,
        json: bool,
    },
    Watch {
        data_dir: PathBuf,
        idle_exit: Duration,
        poll: Duration,
        batch: usize,
        require_ac: bool,
        json: bool,
    },
    Warm {
        json: bool,
    },
    Status {
        data_dir: PathBuf,
        json: bool,
    },
    Rebuild {
        data_dir: PathBuf,
        batch: usize,
        yes: bool,
        json: bool,
    },
}

#[derive(Debug, Default, Serialize)]
struct RunSummary {
    backend: String,
    model_name: String,
    model_version: String,
    processed: usize,
    indexed: usize,
    empty: usize,
    failed: usize,
    skipped_stale: usize,
    total_words: usize,
    dry_run: bool,
    notified_app: bool,
}

#[derive(Debug, Serialize)]
struct StatusReport {
    data_dir: String,
    model_name: String,
    model_version: String,
    stats: OcrStats,
}

#[derive(Debug, Serialize)]
struct RebuildReport {
    cleared: usize,
    summary: RunSummary,
}

fn select_backend() -> Result<(Box<dyn OcrBackend>, &'static str), SenseError> {
    #[cfg(target_os = "macos")]
    {
        let backend = shelf_sense::macos_vision::MacosVisionBackend::locate()?;
        Ok((Box::new(backend), "macos-vision"))
    }
    #[cfg(all(not(target_os = "macos"), feature = "oar-ocr"))]
    {
        Ok((
            Box::new(shelf_sense::linux_oar::LinuxOarBackend::new()),
            "linux-oar",
        ))
    }
    #[cfg(all(not(target_os = "macos"), not(feature = "oar-ocr")))]
    {
        Err(SenseError::Unavailable(
            "no OCR backend compiled for this platform (build with --features oar-ocr on Linux)"
                .to_owned(),
        ))
    }
}

fn model_identity() -> (String, String) {
    #[cfg(target_os = "macos")]
    {
        (
            shelf_sense::macos_vision::MODEL_NAME.to_owned(),
            shelf_sense::macos_vision::MODEL_VERSION.to_owned(),
        )
    }
    #[cfg(all(not(target_os = "macos"), feature = "oar-ocr"))]
    {
        (
            shelf_sense::linux_oar::MODEL_NAME.to_owned(),
            shelf_sense::linux_oar::MODEL_VERSION.to_owned(),
        )
    }
    #[cfg(all(not(target_os = "macos"), not(feature = "oar-ocr")))]
    {
        ("none".to_owned(), "v0".to_owned())
    }
}

fn write_out(line: &str) -> io::Result<()> {
    let mut stdout = io::stdout().lock();
    stdout.write_all(line.as_bytes())?;
    stdout.write_all(b"\n")?;
    stdout.flush()
}

fn write_err(msg: &str) {
    drop(writeln!(io::stderr().lock(), "shelf-sense: {msg}"));
}

fn usage() -> &'static str {
    "Usage:
  shelf-sense ocr [--data-dir PATH] [--limit N] [--batch N] [--dry-run] [--json]
  shelf-sense watch [--data-dir PATH] [--idle-exit SECS] [--poll-ms MS] [--batch N] [--require-ac] [--json]
  shelf-sense warm [--json]
  shelf-sense status [--data-dir PATH] [--json]
  shelf-sense rebuild [--data-dir PATH] [--batch N] [--yes] [--json]"
}

fn parse_usize(flag: &str, value: Option<String>) -> Result<usize, String> {
    let raw = value.ok_or_else(|| format!("missing value for {flag}"))?;
    raw.parse::<usize>()
        .map_err(|e| format!("invalid {flag} '{raw}': {e}"))
}

fn parse_u64(flag: &str, value: Option<String>) -> Result<u64, String> {
    let raw = value.ok_or_else(|| format!("missing value for {flag}"))?;
    raw.parse::<u64>()
        .map_err(|e| format!("invalid {flag} '{raw}': {e}"))
}

fn parse_args() -> Result<Option<Command>, String> {
    let mut args = std::env::args().skip(1);
    let Some(sub) = args.next() else {
        return Err(usage().to_owned());
    };
    if matches!(sub.as_str(), "-h" | "--help" | "help") {
        drop(write_out(usage()));
        return Ok(None);
    }

    let mut data_dir = default_data_dir();
    let mut limit: Option<usize> = None;
    let mut batch = DEFAULT_BATCH;
    let mut dry_run = false;
    let mut json = false;
    let mut idle_exit_secs = DEFAULT_IDLE_EXIT_SECS;
    let mut poll_ms = DEFAULT_POLL_MS;
    let mut require_ac = false;
    let mut yes = false;

    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--data-dir" => {
                let raw = args.next().ok_or("missing value for --data-dir")?;
                data_dir = PathBuf::from(raw);
            }
            "--limit" => limit = Some(parse_usize("--limit", args.next())?),
            "--batch" => batch = parse_usize("--batch", args.next())?.max(1),
            "--idle-exit" => idle_exit_secs = parse_u64("--idle-exit", args.next())?,
            "--poll-ms" => poll_ms = parse_u64("--poll-ms", args.next())?.max(50),
            "--dry-run" => dry_run = true,
            "--require-ac" => require_ac = true,
            "--yes" => yes = true,
            "--json" => json = true,
            "-h" | "--help" => {
                drop(write_out(usage()));
                return Ok(None);
            }
            other => return Err(format!("unknown argument '{other}'\n{}", usage())),
        }
    }

    let cmd = match sub.as_str() {
        "ocr" => Command::Ocr {
            data_dir,
            limit,
            batch,
            dry_run,
            json,
        },
        "watch" => Command::Watch {
            data_dir,
            idle_exit: Duration::from_secs(idle_exit_secs),
            poll: Duration::from_millis(poll_ms),
            batch,
            require_ac,
            json,
        },
        "warm" => Command::Warm { json },
        "status" => Command::Status { data_dir, json },
        "rebuild" => Command::Rebuild {
            data_dir,
            batch,
            yes,
            json,
        },
        other => return Err(format!("unknown subcommand '{other}'\n{}", usage())),
    };
    Ok(Some(cmd))
}

fn open_store(data_dir: &Path) -> Result<ShelfStore, SenseError> {
    let device = if cfg!(target_os = "macos") {
        DeviceId::new("mac")
    } else {
        DeviceId::new("linux")
    };
    Ok(ShelfStore::open(
        &StoreConfig::new(data_dir.to_path_buf()),
        device,
    )?)
}

/// Ensures `<data_dir>/tmp` exists with `0700` permissions on Unix so materialized screenshots
/// remain strictly inside the user's private Shelf data directory (never world-shared `/tmp`).
fn temp_root_dir(data_dir: &Path) -> io::Result<PathBuf> {
    let tmp_root = data_dir.join("tmp");
    let mut builder = DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    builder.mode(0o700);
    builder.create(&tmp_root)?;
    #[cfg(unix)]
    fs::set_permissions(&tmp_root, fs::Permissions::from_mode(0o700))?;
    Ok(tmp_root)
}

/// Removes stale `shelf-sense-*` batch directories left behind after an abrupt kill/crash.
#[expect(
    clippy::disallowed_methods,
    reason = "home(time): checks temp-dir mtime age to sweep crashed leftovers"
)]
fn sweep_stale_temp_dirs(tmp_root: &Path, max_age: Duration) {
    let Ok(entries) = fs::read_dir(tmp_root) else {
        return;
    };
    let now = SystemTime::now();
    for entry in entries.flatten() {
        let name = entry.file_name();
        if !name.to_string_lossy().starts_with(TEMP_DIR_PREFIX) {
            continue;
        }
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        if !meta.is_dir() {
            continue;
        }
        let Ok(modified) = meta.modified() else {
            continue;
        };
        if now.duration_since(modified).is_ok_and(|age| age >= max_age) {
            drop(fs::remove_dir_all(entry.path()));
        }
    }
}

/// Materializes one batch of image blobs into a single private `0700` directory (`0600` files)
/// inside `<data_dir>/tmp`. `ShelfStore::read_image_blob_bytes` already sniffs Zstd frames and
/// enforces the decompression ceiling.
#[expect(
    clippy::disallowed_methods,
    reason = "ephemeral 0600 scratch image inside a private 0700 batch dir, never durable store state"
)]
fn materialize_batch(
    store: &ShelfStore,
    pending: &[OcrPendingImage],
    tmp_root: &Path,
) -> (
    Option<tempfile::TempDir>,
    Vec<(OcrPendingImage, PathBuf)>,
    usize,
) {
    let batch_dir = match tempfile::Builder::new()
        .prefix(TEMP_DIR_PREFIX)
        .tempdir_in(tmp_root)
    {
        Ok(dir) => dir,
        Err(err) => {
            write_err(&format!("failed to create private batch dir: {err}"));
            return (None, Vec::new(), pending.len());
        }
    };
    #[cfg(unix)]
    if let Err(err) = fs::set_permissions(batch_dir.path(), fs::Permissions::from_mode(0o700)) {
        write_err(&format!("failed to restrict batch dir permissions: {err}"));
        return (None, Vec::new(), pending.len());
    }

    let mut ready = Vec::with_capacity(pending.len());
    let mut failed = 0usize;
    for (idx, item) in pending.iter().enumerate() {
        let decoded = match store.read_image_blob_bytes(&item.blob_hash) {
            Ok(Some(bytes)) => bytes,
            Ok(None) => {
                failed += 1;
                continue;
            }
            Err(err) => {
                write_err(&format!("failed to read blob for {}: {err}", item.item_id));
                failed += 1;
                continue;
            }
        };
        let ext = sniff_image_ext(&decoded);
        let path = batch_dir.path().join(format!("item-{idx}.{ext}"));
        let mut opts = OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        opts.mode(0o600);
        let mut file = match opts.open(&path) {
            Ok(f) => f,
            Err(err) => {
                write_err(&format!("failed to create temp image: {err}"));
                failed += 1;
                continue;
            }
        };
        if let Err(err) = file.write_all(&decoded).and_then(|()| file.flush()) {
            write_err(&format!("failed to write temp image: {err}"));
            failed += 1;
            continue;
        }
        ready.push((item.clone(), path));
    }
    (Some(batch_dir), ready, failed)
}

#[expect(
    clippy::too_many_arguments,
    reason = "internal orchestration helper kept explicit for deterministic tests"
)]
fn run_ocr_pass(
    store: &mut ShelfStore,
    data_dir: &Path,
    backend: &dyn OcrBackend,
    backend_label: &str,
    limit: Option<usize>,
    batch: usize,
    dry_run: bool,
    clock: &dyn Clock,
) -> Result<RunSummary, SenseError> {
    let model_name = backend.model_name().to_owned();
    let model_version = backend.model_version().to_owned();
    let max_items = limit.unwrap_or(usize::MAX);
    let mut summary = RunSummary {
        backend: backend_label.to_owned(),
        model_name: model_name.clone(),
        model_version: model_version.clone(),
        dry_run,
        ..Default::default()
    };

    if dry_run {
        let pending = store.list_unindexed_images(&model_name, &model_version, None, max_items)?;
        summary.processed = pending.len();
        return Ok(summary);
    }

    let tmp_root = temp_root_dir(data_dir)?;
    let mut before_recency: Option<i64> = None;
    let mut attempted: HashSet<ItemId> = HashSet::new();
    let mut committed_any = false;

    while summary.processed < max_items {
        let want = batch.min(max_items - summary.processed);
        let pending =
            store.list_unindexed_images(&model_name, &model_version, before_recency, want)?;
        if pending.is_empty() {
            break;
        }
        before_recency = pending.last().map(|p| p.recency);

        let batch_items: Vec<OcrPendingImage> = pending
            .into_iter()
            .filter(|item| attempted.insert(item.item_id))
            .collect();
        if batch_items.is_empty() {
            continue;
        }
        summary.processed += batch_items.len();

        let (batch_dir, ready, read_failures) = materialize_batch(store, &batch_items, &tmp_root);
        summary.failed += read_failures;
        if ready.is_empty() {
            drop(batch_dir);
            continue;
        }

        let paths: Vec<PathBuf> = ready.iter().map(|(_, path)| path.clone()).collect();
        let results = backend.ocr_batch(&paths)?;
        drop(batch_dir);

        if results.len() != ready.len() {
            return Err(SenseError::Backend(format!(
                "expected {} OCR results, got {}",
                ready.len(),
                results.len()
            )));
        }

        for ((item, _path), result) in ready.into_iter().zip(results) {
            if let Some(err) = result.error {
                write_err(&format!("OCR failed for {}: {err}", item.item_id));
                summary.failed += 1;
                continue;
            }
            let stored = store.set_item_ocr(
                item.item_id,
                &item.content_hash,
                &model_name,
                &model_version,
                &result.text,
                clock.now_unix_ms(),
            )?;
            if !stored {
                summary.skipped_stale += 1;
                continue;
            }
            committed_any = true;
            if result.word_count == 0 {
                summary.empty += 1;
            } else {
                summary.indexed += 1;
                summary.total_words += result.word_count;
            }
        }
    }

    if committed_any {
        summary.notified_app = notify_shelf_sock(data_dir);
    }
    Ok(summary)
}

fn run_rebuild(
    store: &mut ShelfStore,
    data_dir: &Path,
    backend: &dyn OcrBackend,
    backend_label: &str,
    batch: usize,
    clock: &dyn Clock,
) -> Result<RebuildReport, SenseError> {
    let cleared = store.clear_ocr_cache(Some((backend.model_name(), backend.model_version())))?;
    let summary = run_ocr_pass(
        store,
        data_dir,
        backend,
        backend_label,
        None,
        batch,
        false,
        clock,
    )?;
    Ok(RebuildReport { cleared, summary })
}

#[cfg_attr(
    target_os = "macos",
    expect(
        clippy::disallowed_methods,
        reason = "home(process): reads macOS pmset power source for --require-ac"
    )
)]
fn is_on_ac_power() -> bool {
    #[cfg(target_os = "macos")]
    {
        let Ok(out) = std::process::Command::new("pmset")
            .args(["-g", "ps"])
            .output()
        else {
            return true;
        };
        if !out.status.success() {
            return true;
        }
        let text = String::from_utf8_lossy(&out.stdout);
        !text.contains("Battery Power")
    }
    #[cfg(target_os = "linux")]
    {
        let Ok(entries) = std::fs::read_dir("/sys/class/power_supply") else {
            return true;
        };
        let mut saw_ac = false;
        for entry in entries.flatten() {
            let path = entry.path();
            let kind = std::fs::read_to_string(path.join("type")).unwrap_or_default();
            if kind.trim() == "Mains" {
                saw_ac = true;
                if std::fs::read_to_string(path.join("online")).is_ok_and(|v| v.trim() == "1") {
                    return true;
                }
            }
        }
        !saw_ac
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        true
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "injectable clock/poll/power hooks keep watch loop deterministically testable"
)]
fn run_watch_loop<Now, Sleep, OnAc, Stop>(
    store: &mut ShelfStore,
    data_dir: &Path,
    backend: &dyn OcrBackend,
    label: &str,
    idle_exit: Duration,
    poll: Duration,
    batch: usize,
    require_ac: bool,
    clock: &dyn Clock,
    mut now: Now,
    mut sleep: Sleep,
    mut is_on_ac: OnAc,
    mut should_stop: Stop,
) -> Result<RunSummary, SenseError>
where
    Now: FnMut() -> Instant,
    Sleep: FnMut(Duration),
    OnAc: FnMut() -> bool,
    Stop: FnMut() -> bool,
{
    let mut last_activity = now();
    let mut last_data_version = store.data_version()?;
    let mut total = RunSummary {
        backend: label.to_owned(),
        model_name: backend.model_name().to_owned(),
        model_version: backend.model_version().to_owned(),
        ..Default::default()
    };

    let mut check_pending = true;
    loop {
        if should_stop() {
            break;
        }
        if check_pending && (!require_ac || is_on_ac()) {
            // Sample data_version BEFORE the pass so commits arriving from another process
            // mid-pass trigger another scan on the very next poll (closing the TOCTOU window).
            let version_before = store.data_version()?;
            let pass = run_ocr_pass(store, data_dir, backend, label, None, batch, false, clock)?;
            total.processed += pass.processed;
            total.indexed += pass.indexed;
            total.empty += pass.empty;
            total.failed += pass.failed;
            total.skipped_stale += pass.skipped_stale;
            total.total_words += pass.total_words;
            total.notified_app |= pass.notified_app;
            // Only real indexed text resets the idle timer so broken/stale images never spin forever.
            if pass.indexed > 0 {
                last_activity = now();
            }
            last_data_version = version_before;
            check_pending = false;
        }

        if now().saturating_duration_since(last_activity) >= idle_exit {
            break;
        }
        sleep(poll);
        let version = store.data_version()?;
        if version != last_data_version {
            last_data_version = version;
            check_pending = true;
        }
    }

    Ok(total)
}

#[expect(
    clippy::disallowed_methods,
    reason = "home(time): watch loop sleeps between PRAGMA data_version polls and exits when idle"
)]
fn run_watch(
    data_dir: &Path,
    idle_exit: Duration,
    poll: Duration,
    batch: usize,
    require_ac: bool,
    json: bool,
) -> Result<(), SenseError> {
    let (backend, label) = select_backend()?;
    let mut store = open_store(data_dir)?;
    let clock = SystemClock;
    let total = run_watch_loop(
        &mut store,
        data_dir,
        backend.as_ref(),
        label,
        idle_exit,
        poll,
        batch,
        require_ac,
        &clock,
        Instant::now,
        thread::sleep,
        is_on_ac_power,
        || false,
    )?;

    if json {
        write_out(&serde_json::to_string(&total)?)?;
    } else {
        write_out(&format!(
            "watch idle-exit: indexed={} empty={} failed={} words={}",
            total.indexed, total.empty, total.failed, total.total_words
        ))?;
    }
    Ok(())
}

fn run() -> Result<ExitCode, SenseError> {
    let cmd = match parse_args() {
        Ok(Some(cmd)) => cmd,
        Ok(None) => return Ok(ExitCode::SUCCESS),
        Err(msg) => {
            write_err(&msg);
            return Ok(ExitCode::from(2));
        }
    };

    match cmd {
        Command::Warm { json } => {
            let (backend, _) = select_backend()?;
            let report = backend.warm()?;
            if json {
                write_out(&serde_json::to_string(&report)?)?;
            } else {
                write_out(&format!(
                    "warmed {} ({}@{}) in {:.1} ms",
                    report.backend, report.model_name, report.model_version, report.ms
                ))?;
            }
        }
        Command::Status { data_dir, json } => {
            let store = open_store(&data_dir)?;
            let (model_name, model_version) = model_identity();
            let stats = store.ocr_stats(&model_name, &model_version)?;
            if json {
                let report = StatusReport {
                    data_dir: data_dir.display().to_string(),
                    model_name,
                    model_version,
                    stats,
                };
                write_out(&serde_json::to_string(&report)?)?;
            } else {
                write_out(&format!(
                    "model: {model_name}@{model_version}\nimages: {} total, {} indexed, {} other-model, {} pending-local, {} pending-remote, {} words",
                    stats.total_images,
                    stats.indexed_current_model,
                    stats.indexed_other_model,
                    stats.pending_local,
                    stats.pending_remote,
                    stats.total_words
                ))?;
            }
        }
        Command::Ocr {
            data_dir,
            limit,
            batch,
            dry_run,
            json,
        } => {
            let (backend, label) = select_backend()?;
            let mut store = open_store(&data_dir)?;
            if !dry_run && let Ok(tmp_root) = temp_root_dir(&data_dir) {
                sweep_stale_temp_dirs(&tmp_root, STALE_TEMP_DIR_AGE);
            }
            let clock = SystemClock;
            let summary = run_ocr_pass(
                &mut store,
                &data_dir,
                backend.as_ref(),
                label,
                limit,
                batch,
                dry_run,
                &clock,
            )?;
            if json {
                write_out(&serde_json::to_string(&summary)?)?;
            } else if dry_run {
                write_out(&format!(
                    "dry-run: {} local image(s) pending for {}@{}",
                    summary.processed, summary.model_name, summary.model_version
                ))?;
            } else {
                write_out(&format!(
                    "ocr done: indexed={} empty={} failed={} skipped_stale={} words={} notified={}",
                    summary.indexed,
                    summary.empty,
                    summary.failed,
                    summary.skipped_stale,
                    summary.total_words,
                    summary.notified_app
                ))?;
            }
        }
        Command::Watch {
            data_dir,
            idle_exit,
            poll,
            batch,
            require_ac,
            json,
        } => {
            if let Ok(tmp_root) = temp_root_dir(&data_dir) {
                sweep_stale_temp_dirs(&tmp_root, STALE_TEMP_DIR_AGE);
            }
            run_watch(&data_dir, idle_exit, poll, batch, require_ac, json)?;
        }
        Command::Rebuild {
            data_dir,
            batch,
            yes,
            json,
        } => {
            if !yes {
                write_err("rebuild clears cached OCR text; pass --yes to confirm");
                return Ok(ExitCode::from(2));
            }
            let (backend, label) = select_backend()?;
            let mut store = open_store(&data_dir)?;
            if let Ok(tmp_root) = temp_root_dir(&data_dir) {
                sweep_stale_temp_dirs(&tmp_root, STALE_TEMP_DIR_AGE);
            }
            let clock = SystemClock;
            let report = run_rebuild(
                &mut store,
                &data_dir,
                backend.as_ref(),
                label,
                batch,
                &clock,
            )?;
            if json {
                write_out(&serde_json::to_string(&report)?)?;
            } else {
                write_out(&format!(
                    "rebuild done: cleared={} indexed={} empty={} failed={} words={}",
                    report.cleared,
                    report.summary.indexed,
                    report.summary.empty,
                    report.summary.failed,
                    report.summary.total_words
                ))?;
            }
        }
    }

    Ok(ExitCode::SUCCESS)
}

fn main() -> ExitCode {
    match run() {
        Ok(code) => code,
        Err(err) => {
            write_err(&err.to_string());
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use shelf_core::{FakeClock, ParsedQuery, PrivacyPolicy};
    use shelf_protocol::ClipItem;
    use shelf_sense::{OcrFileResult, WarmReport};
    use shelf_store::{IngestOptions, IngestOutcome, RawRepresentation, ingest_clipboard_items};
    use std::cell::{Cell, RefCell};
    use std::collections::VecDeque;

    type CallHook = Box<dyn Fn(&[PathBuf])>;

    struct MockBackend {
        model: &'static str,
        version: &'static str,
        calls: RefCell<Vec<Vec<PathBuf>>>,
        responses: RefCell<VecDeque<Result<Vec<OcrFileResult>, SenseError>>>,
        on_call: Option<CallHook>,
    }

    impl MockBackend {
        fn new(responses: Vec<Result<Vec<OcrFileResult>, SenseError>>) -> Self {
            Self {
                model: "mock-ocr",
                version: "v1",
                calls: RefCell::new(Vec::new()),
                responses: RefCell::new(responses.into()),
                on_call: None,
            }
        }
    }

    impl OcrBackend for MockBackend {
        fn model_name(&self) -> &str {
            self.model
        }

        fn model_version(&self) -> &str {
            self.version
        }

        fn ocr_batch(&self, paths: &[PathBuf]) -> Result<Vec<OcrFileResult>, SenseError> {
            self.calls.borrow_mut().push(paths.to_vec());
            if let Some(ref hook) = self.on_call {
                hook(paths);
            }
            self.responses
                .borrow_mut()
                .pop_front()
                .expect("MockBackend ran out of scripted responses")
        }

        fn warm(&self) -> Result<WarmReport, SenseError> {
            Ok(WarmReport {
                backend: "mock".to_owned(),
                model_name: self.model.to_owned(),
                model_version: self.version.to_owned(),
                warmed: true,
                ms: 1.0,
            })
        }
    }

    fn ok_result(path: &Path, text: &str) -> OcrFileResult {
        OcrFileResult {
            path: path.to_string_lossy().into_owned(),
            text: text.to_owned(),
            word_count: text.split_whitespace().count(),
            ms: 1.0,
            error: None,
        }
    }

    fn err_result(path: &Path, err: &str) -> OcrFileResult {
        OcrFileResult {
            path: path.to_string_lossy().into_owned(),
            text: String::new(),
            word_count: 0,
            ms: 1.0,
            error: Some(err.to_owned()),
        }
    }

    fn test_png(seed: u8) -> Vec<u8> {
        let mut bytes = b"\x89PNG\r\n\x1a\n".to_vec();
        bytes.extend_from_slice(&[seed; 32]);
        bytes
    }

    fn open_test_store(dir: &Path) -> ShelfStore {
        ShelfStore::open(&StoreConfig::new(dir.to_path_buf()), DeviceId::new("mac")).unwrap()
    }

    fn add_image(store: &mut ShelfStore, clock: &FakeClock, seed: u8) -> ClipItem {
        clock.advance(1_000);
        let outcome = ingest_clipboard_items(
            store,
            &[vec![RawRepresentation {
                uti: "public.png".to_owned(),
                bytes: test_png(seed),
            }]],
            None,
            &PrivacyPolicy::default(),
            &DeviceId::new("mac"),
            clock,
            &IngestOptions {
                defer_thumbnail: true,
                ..Default::default()
            },
        )
        .unwrap();
        match outcome {
            IngestOutcome::Stored { item, .. } => *item,
            other => panic!("expected stored image, got {other:?}"),
        }
    }

    #[test]
    fn happy_path_indexes_searches_and_second_pass_is_idempotent() {
        let dir = tempfile::tempdir().unwrap();
        let clock = FakeClock::new(1_766_586_000_000);
        let mut store = open_test_store(dir.path());
        let img = add_image(&mut store, &clock, 1);

        let backend = MockBackend::new(vec![Ok(vec![ok_result(
            Path::new("a.png"),
            "Quarterly receipt ZEBRA_OK",
        )])]);
        let pass1 = run_ocr_pass(
            &mut store,
            dir.path(),
            &backend,
            "mock",
            None,
            16,
            false,
            &clock,
        )
        .unwrap();
        assert_eq!(pass1.processed, 1);
        assert_eq!(pass1.indexed, 1);
        assert_eq!(pass1.failed, 0);
        assert_eq!(pass1.total_words, 3);

        let hits = store
            .search(&ParsedQuery::parse("ZEBRA_OK"), 10, 0)
            .unwrap();
        assert_eq!(hits.items.len(), 1);
        assert_eq!(hits.items[0].id, img.id);

        // Private temp batch directory is removed after ocr_batch finishes.
        let tmp_entries: Vec<_> = fs::read_dir(dir.path().join("tmp"))
            .unwrap()
            .flatten()
            .collect();
        assert!(
            tmp_entries.is_empty(),
            "leftover temp dirs: {tmp_entries:?}"
        );

        // Second pass finds zero unindexed images and does not call backend again.
        let pass2 = run_ocr_pass(
            &mut store,
            dir.path(),
            &backend,
            "mock",
            None,
            16,
            false,
            &clock,
        )
        .unwrap();
        assert_eq!(pass2.processed, 0);
        assert_eq!(pass2.indexed, 0);
        assert_eq!(backend.calls.borrow().len(), 1);
    }

    #[test]
    fn failing_image_does_not_loop_and_advances_to_healthy_images() {
        let dir = tempfile::tempdir().unwrap();
        let clock = FakeClock::new(1_766_586_000_000);
        let mut store = open_test_store(dir.path());
        let older_healthy = add_image(&mut store, &clock, 1);
        let _newer_broken = add_image(&mut store, &clock, 2);

        // Batch size 1 forces cursor pagination from newer_broken -> older_healthy.
        let backend = MockBackend::new(vec![
            Ok(vec![err_result(Path::new("bad.png"), "decode failed")]),
            Ok(vec![ok_result(
                Path::new("good.png"),
                "Recovered HEALTHY_IMAGE",
            )]),
        ]);
        let summary = run_ocr_pass(
            &mut store,
            dir.path(),
            &backend,
            "mock",
            None,
            1,
            false,
            &clock,
        )
        .unwrap();
        assert_eq!(summary.processed, 2);
        assert_eq!(summary.failed, 1);
        assert_eq!(summary.indexed, 1);
        assert_eq!(backend.calls.borrow().len(), 2);

        let hits = store
            .search(&ParsedQuery::parse("HEALTHY_IMAGE"), 10, 0)
            .unwrap();
        assert_eq!(hits.items.len(), 1);
        assert_eq!(hits.items[0].id, older_healthy.id);
    }

    #[test]
    fn empty_ocr_marks_processed_and_is_not_re_ocred() {
        let dir = tempfile::tempdir().unwrap();
        let clock = FakeClock::new(1_766_586_000_000);
        let mut store = open_test_store(dir.path());
        let _img = add_image(&mut store, &clock, 3);

        let backend = MockBackend::new(vec![Ok(vec![ok_result(Path::new("blank.png"), "")])]);
        let pass1 = run_ocr_pass(
            &mut store,
            dir.path(),
            &backend,
            "mock",
            None,
            16,
            false,
            &clock,
        )
        .unwrap();
        assert_eq!(pass1.processed, 1);
        assert_eq!(pass1.empty, 1);
        assert_eq!(pass1.indexed, 0);

        let pass2 = run_ocr_pass(
            &mut store,
            dir.path(),
            &backend,
            "mock",
            None,
            16,
            false,
            &clock,
        )
        .unwrap();
        assert_eq!(pass2.processed, 0);
        assert_eq!(backend.calls.borrow().len(), 1);
    }

    #[test]
    fn erased_mid_ocr_reports_skipped_stale_without_looping() {
        let dir = tempfile::tempdir().unwrap();
        let clock = FakeClock::new(1_766_586_000_000);
        let mut store = open_test_store(dir.path());
        let img = add_image(&mut store, &clock, 4);
        let dir_path = dir.path().to_path_buf();
        let item_id = img.id;

        let mut backend = MockBackend::new(vec![Ok(vec![ok_result(
            Path::new("gone.png"),
            "Stale text",
        )])]);
        backend.on_call = Some(Box::new(move |_| {
            let mut second =
                ShelfStore::open(&StoreConfig::new(dir_path.clone()), DeviceId::new("mac"))
                    .unwrap();
            let c = FakeClock::new(1_766_586_100_000);
            let report = second.erase_item(item_id, &c).unwrap();
            assert!(
                report.unfinished.is_none(),
                "erase left unfinished: {:?}",
                report.unfinished
            );
        }));

        let summary = run_ocr_pass(
            &mut store,
            dir.path(),
            &backend,
            "mock",
            None,
            16,
            false,
            &clock,
        )
        .unwrap();
        assert_eq!(summary.processed, 1);
        assert_eq!(summary.skipped_stale, 1);
        assert_eq!(summary.indexed, 0);
    }

    #[test]
    fn short_result_slice_returns_backend_error() {
        let dir = tempfile::tempdir().unwrap();
        let clock = FakeClock::new(1_766_586_000_000);
        let mut store = open_test_store(dir.path());
        let _img1 = add_image(&mut store, &clock, 5);
        let _img2 = add_image(&mut store, &clock, 6);

        let backend = MockBackend::new(vec![Ok(vec![ok_result(Path::new("only1.png"), "one")])]);
        let err = run_ocr_pass(
            &mut store,
            dir.path(),
            &backend,
            "mock",
            None,
            16,
            false,
            &clock,
        )
        .unwrap_err();
        assert!(
            matches!(err, SenseError::Backend(msg) if msg.contains("expected 2 OCR results, got 1"))
        );
    }

    #[test]
    #[expect(
        clippy::disallowed_methods,
        reason = "test seeds fake monotonic Instant clock for watch loop"
    )]
    fn watch_exits_after_idle_and_does_not_reset_timer_on_failures_or_drop_battery_pending() {
        let dir = tempfile::tempdir().unwrap();
        let clock = FakeClock::new(1_766_586_000_000);
        let mut store = open_test_store(dir.path());
        let _img = add_image(&mut store, &clock, 7);

        // First: failures must NOT reset idle timer.
        let fake_now = Cell::new(Instant::now());
        let backend_fail = MockBackend::new(vec![Ok(vec![err_result(
            Path::new("bad.png"),
            "still broken",
        )])]);
        let summary = run_watch_loop(
            &mut store,
            dir.path(),
            &backend_fail,
            "mock",
            Duration::from_secs(30),
            Duration::from_secs(10),
            16,
            false,
            &clock,
            || fake_now.get(),
            |d| fake_now.set(fake_now.get() + d),
            || true,
            || false,
        )
        .unwrap();
        assert_eq!(summary.failed, 1);
        assert_eq!(summary.indexed, 0);

        // Second: with --require-ac, starting on battery keeps check_pending = true so plugging in
        // AC runs the pending work immediately.
        let fake_now2 = Cell::new(Instant::now());
        let ac_checks = Cell::new(0usize);
        let backend_ac = MockBackend::new(vec![Ok(vec![ok_result(
            Path::new("ok.png"),
            "AC_RESUMED_TOKEN",
        )])]);
        let summary_ac = run_watch_loop(
            &mut store,
            dir.path(),
            &backend_ac,
            "mock",
            Duration::from_secs(30),
            Duration::from_secs(10),
            16,
            true,
            &clock,
            || fake_now2.get(),
            |d| fake_now2.set(fake_now2.get() + d),
            || {
                let n = ac_checks.get();
                ac_checks.set(n + 1);
                n >= 1
            },
            || false,
        )
        .unwrap();
        assert_eq!(ac_checks.get(), 2);
        assert_eq!(summary_ac.indexed, 1);
        assert_eq!(
            store
                .search(&ParsedQuery::parse("AC_RESUMED_TOKEN"), 10, 0)
                .unwrap()
                .items
                .len(),
            1
        );
    }

    #[test]
    fn rebuild_clears_cache_and_restores_base_search_text() {
        let dir = tempfile::tempdir().unwrap();
        let clock = FakeClock::new(1_766_586_000_000);
        let mut store = open_test_store(dir.path());
        let img = add_image(&mut store, &clock, 8);

        let backend = MockBackend::new(vec![
            Ok(vec![ok_result(Path::new("a.png"), "OLD_MODEL_TOKEN")]),
            Ok(vec![ok_result(Path::new("a.png"), "NEW_MODEL_TOKEN")]),
        ]);
        run_ocr_pass(
            &mut store,
            dir.path(),
            &backend,
            "mock",
            None,
            16,
            false,
            &clock,
        )
        .unwrap();
        assert_eq!(
            store
                .search(&ParsedQuery::parse("OLD_MODEL_TOKEN"), 10, 0)
                .unwrap()
                .items
                .len(),
            1
        );

        let report = run_rebuild(&mut store, dir.path(), &backend, "mock", 16, &clock).unwrap();
        assert_eq!(report.cleared, 1);
        assert_eq!(report.summary.indexed, 1);
        assert!(
            store
                .search(&ParsedQuery::parse("OLD_MODEL_TOKEN"), 10, 0)
                .unwrap()
                .items
                .is_empty()
        );
        let hits = store
            .search(&ParsedQuery::parse("NEW_MODEL_TOKEN"), 10, 0)
            .unwrap();
        assert_eq!(hits.items.len(), 1);
        assert_eq!(hits.items[0].id, img.id);
    }

    #[test]
    fn materialize_batch_uses_private_0700_dir_and_0600_files() {
        let dir = tempfile::tempdir().unwrap();
        let clock = FakeClock::new(1_766_586_000_000);
        let mut store = open_test_store(dir.path());
        let _img = add_image(&mut store, &clock, 9);
        let pending = store.list_unindexed_images("mock", "v1", None, 10).unwrap();
        let tmp_root = temp_root_dir(dir.path()).unwrap();

        let (batch_dir, ready, failed) = materialize_batch(&store, &pending, &tmp_root);
        assert_eq!(failed, 0);
        assert_eq!(ready.len(), 1);
        let batch_dir = batch_dir.expect("batch_dir created");

        #[cfg(unix)]
        {
            let root_mode = fs::metadata(&tmp_root).unwrap().permissions().mode() & 0o777;
            let dir_mode = fs::metadata(batch_dir.path()).unwrap().permissions().mode() & 0o777;
            let file_mode = fs::metadata(&ready[0].1).unwrap().permissions().mode() & 0o777;
            assert_eq!(root_mode, 0o700);
            assert_eq!(dir_mode, 0o700);
            assert_eq!(file_mode, 0o600);
        }
        let batch_path = batch_dir.path().to_path_buf();
        drop(batch_dir);
        assert!(!batch_path.exists());
    }
}
