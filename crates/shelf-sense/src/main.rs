//! `shelf-sense` CLI: on-demand out-of-process OCR indexer for Shelf.

use std::collections::HashSet;
use std::fs::{self, DirBuilder, OpenOptions};
use std::io::{self, Write};
#[cfg(unix)]
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant, SystemTime};

use serde::Serialize;
use shelf_core::{Clock, SystemClock};
use shelf_protocol::{DeviceId, ItemId};
use shelf_sense::embed::{
    EmbedBackend, EmbedRunSummary, run_audition, run_embed_pass, run_meaning_search,
};
use shelf_sense::serve::{SENSE_SOCKET_FILENAME, serve_socket};
use shelf_sense::zstd_sniff::sniff_image_ext;
use shelf_sense::{OcrBackend, SenseError, notify_shelf_sock};
use shelf_store::{
    DEFAULT_MEANING_MIN_SCORE, DEFAULT_VECTOR_DIM, MAX_VECTOR_DIM, MIN_VECTOR_DIM, OcrPendingImage,
    OcrStats, ShelfStore, StoreConfig, VectorStats, default_data_dir,
};

const DEFAULT_BATCH: usize = 16;
const DEFAULT_INTRA_THREADS: usize = 4;
#[cfg(feature = "embed-onnx")]
const MAX_INTRA_THREADS: usize = shelf_sense::embed_onnx::MAX_INTRA_THREADS;
#[cfg(not(feature = "embed-onnx"))]
const MAX_INTRA_THREADS: usize = 64;
const DEFAULT_IDLE_EXIT_SECS: u64 = 30;
const DEFAULT_POLL_MS: u64 = 1_000;
const DEFAULT_SEARCH_LIMIT: usize = 10;
const DEFAULT_AUDITION_LIMIT: usize = 200;
/// Local `search_miss` query pairs older than 90 days are pruned on `shelf-sense` startup.
const SEARCH_MISS_RETENTION_MS: u64 = 90 * 86_400_000;
/// Leftover batch dirs older than this inside `<data_dir>/tmp` are swept on startup (covers
/// SIGKILL/crash cleanup without requiring `unsafe` signal handlers under `unsafe_code = "forbid"`).
const STALE_TEMP_DIR_AGE: Duration = Duration::from_secs(300);
const TEMP_DIR_PREFIX: &str = "shelf-sense-";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RebuildKind {
    Ocr,
    Vectors,
    All,
}

#[derive(Debug)]
enum Command {
    Ocr {
        data_dir: PathBuf,
        limit: Option<usize>,
        batch: usize,
        dry_run: bool,
        json: bool,
    },
    Embed {
        data_dir: PathBuf,
        dim: u16,
        limit: Option<usize>,
        batch: usize,
        threads: usize,
        dry_run: bool,
        json: bool,
    },
    Search {
        data_dir: PathBuf,
        query: String,
        limit: usize,
        min_score: f32,
        threads: usize,
        json: bool,
    },
    Serve {
        data_dir: PathBuf,
        idle_exit: Duration,
        threads: usize,
        json: bool,
    },
    Audition {
        data_dir: PathBuf,
        limit: usize,
        threads: usize,
        json: bool,
    },
    Watch {
        data_dir: PathBuf,
        idle_exit: Duration,
        poll: Duration,
        batch: usize,
        require_ac: bool,
        embed: bool,
        no_ocr: bool,
        dim: u16,
        threads: usize,
        json: bool,
    },
    Warm {
        json: bool,
    },
    Status {
        data_dir: PathBuf,
        dim: u16,
        json: bool,
    },
    Rebuild {
        data_dir: PathBuf,
        kind: RebuildKind,
        batch: usize,
        dim: u16,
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

#[derive(Debug, Default, Serialize)]
struct WatchReport {
    #[serde(flatten)]
    ocr: RunSummary,
    vectors_indexed: usize,
    vectors_failed: usize,
}

#[derive(Debug, Serialize)]
struct StatusReport {
    data_dir: String,
    model_name: String,
    model_version: String,
    ocr: OcrStats,
    embed_model_name: String,
    embed_model_version: String,
    vectors: VectorStats,
}

#[derive(Debug, Serialize)]
struct RebuildReport {
    cleared_ocr: usize,
    cleared_vectors: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    ocr: Option<RunSummary>,
    #[serde(skip_serializing_if = "Option::is_none")]
    vectors: Option<EmbedRunSummary>,
}

fn select_embed_backend(
    threads: usize,
) -> Result<(Arc<dyn EmbedBackend + Send + Sync>, &'static str), SenseError> {
    #[cfg(feature = "embed-onnx")]
    {
        Ok((
            Arc::new(shelf_sense::embed_onnx::OnnxGemmaBackend::with_threads(
                threads,
            )),
            "onnx-gemma2",
        ))
    }
    #[cfg(not(feature = "embed-onnx"))]
    {
        let _ = threads;
        Err(SenseError::Unavailable(
            "no embedding backend compiled (build with --features embed-onnx)".to_owned(),
        ))
    }
}

fn embed_model_identity() -> (String, String) {
    #[cfg(feature = "embed-onnx")]
    {
        (
            shelf_sense::embed_onnx::MODEL_NAME.to_owned(),
            shelf_sense::embed_onnx::MODEL_VERSION.to_owned(),
        )
    }
    #[cfg(not(feature = "embed-onnx"))]
    {
        (
            shelf_sense::embed::DEFAULT_EMBED_MODEL_NAME.to_owned(),
            shelf_sense::embed::DEFAULT_EMBED_MODEL_VERSION.to_owned(),
        )
    }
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
  shelf-sense embed [--data-dir PATH] [--dim 768] [--limit N] [--batch 16] [--threads 4] [--dry-run] [--json]
  shelf-sense search <query> [--data-dir PATH] [--limit 10] [--min-score 0.25] [--threads 4] [--json]
  shelf-sense serve [--data-dir PATH] [--idle-exit 30] [--threads 4] [--json]
  shelf-sense audition [--data-dir PATH] [--limit 200] [--threads 4] [--json]
  shelf-sense watch [--data-dir PATH] [--idle-exit SECS] [--poll-ms MS] [--batch N] [--require-ac] [--embed] [--no-ocr] [--dim 768] [--threads 4] [--json]
  shelf-sense warm [--json]
  shelf-sense status [--data-dir PATH] [--dim 768] [--json]
  shelf-sense rebuild [--data-dir PATH] [--kind ocr|vectors|all] [--batch N] [--dim 768] [--yes] [--json]"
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

fn parse_threads(value: Option<String>) -> Result<usize, String> {
    let raw = value.ok_or("missing value for --threads")?;
    let threads = raw
        .parse::<usize>()
        .map_err(|e| format!("invalid --threads '{raw}': {e}"))?;
    if !(1..=MAX_INTRA_THREADS).contains(&threads) {
        return Err(format!(
            "--threads must be between 1 and {MAX_INTRA_THREADS}, got {threads}"
        ));
    }
    Ok(threads)
}

fn parse_dim(value: Option<String>) -> Result<u16, String> {
    let raw = value.ok_or("missing value for --dim")?;
    let dim = raw
        .parse::<u16>()
        .map_err(|e| format!("invalid --dim '{raw}': {e}"))?;
    if !(MIN_VECTOR_DIM..=MAX_VECTOR_DIM).contains(&dim) {
        return Err(format!(
            "--dim must be between {MIN_VECTOR_DIM} and {MAX_VECTOR_DIM}, got {dim}"
        ));
    }
    Ok(dim)
}

fn parse_f32(flag: &str, value: Option<String>) -> Result<f32, String> {
    let raw = value.ok_or_else(|| format!("missing value for {flag}"))?;
    let val = raw
        .parse::<f32>()
        .map_err(|e| format!("invalid {flag} '{raw}': {e}"))?;
    if !val.is_finite() {
        return Err(format!("{flag} must be finite, got '{raw}'"));
    }
    Ok(val)
}

fn parse_rebuild_kind(value: Option<String>) -> Result<RebuildKind, String> {
    let raw = value.ok_or("missing value for --kind")?;
    match raw.as_str() {
        "ocr" => Ok(RebuildKind::Ocr),
        "vectors" => Ok(RebuildKind::Vectors),
        "all" => Ok(RebuildKind::All),
        other => Err(format!(
            "invalid --kind '{other}' (use ocr, vectors, or all)"
        )),
    }
}

fn parse_args() -> Result<Option<Command>, String> {
    parse_args_from(std::env::args().skip(1), true)
}

fn parse_args_from<I>(raw_args: I, print_help: bool) -> Result<Option<Command>, String>
where
    I: IntoIterator<Item = String>,
{
    let mut args = raw_args.into_iter();
    let Some(sub) = args.next() else {
        return Err(usage().to_owned());
    };
    if matches!(sub.as_str(), "-h" | "--help" | "help") {
        if print_help {
            drop(write_out(usage()));
        }
        return Ok(None);
    }

    let mut data_dir = default_data_dir();
    let mut limit: Option<usize> = None;
    let mut batch = DEFAULT_BATCH;
    let mut threads: Option<usize> = None;
    let mut dim = DEFAULT_VECTOR_DIM;
    let mut min_score = DEFAULT_MEANING_MIN_SCORE;
    let mut dry_run = false;
    let mut json = false;
    let mut idle_exit_secs = DEFAULT_IDLE_EXIT_SECS;
    let mut poll_ms = DEFAULT_POLL_MS;
    let mut require_ac = false;
    let mut embed = false;
    let mut no_ocr = false;
    let mut yes = false;
    let mut kind = RebuildKind::All;
    let mut query: Option<String> = None;

    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--data-dir" => {
                let raw = args.next().ok_or("missing value for --data-dir")?;
                data_dir = PathBuf::from(raw);
            }
            "--limit" => limit = Some(parse_usize("--limit", args.next())?),
            "--batch" => batch = parse_usize("--batch", args.next())?.max(1),
            "--threads" => threads = Some(parse_threads(args.next())?),
            "--dim" => dim = parse_dim(args.next())?,
            "--min-score" => min_score = parse_f32("--min-score", args.next())?,
            "--kind" => kind = parse_rebuild_kind(args.next())?,
            "--idle-exit" => idle_exit_secs = parse_u64("--idle-exit", args.next())?,
            "--poll-ms" => poll_ms = parse_u64("--poll-ms", args.next())?.max(50),
            "--dry-run" => dry_run = true,
            "--require-ac" => require_ac = true,
            "--embed" => embed = true,
            "--no-ocr" => no_ocr = true,
            "--yes" => yes = true,
            "--json" => json = true,
            "-h" | "--help" => {
                if print_help {
                    drop(write_out(usage()));
                }
                return Ok(None);
            }
            other if !other.starts_with('-') && sub == "search" && query.is_none() => {
                query = Some(other.to_owned());
            }
            other => return Err(format!("unknown argument '{other}'\n{}", usage())),
        }
    }

    if no_ocr && sub != "watch" {
        return Err(format!(
            "--no-ocr is only supported for 'watch'\n{}",
            usage()
        ));
    }

    let cmd = match sub.as_str() {
        "ocr" => {
            if threads.is_some() {
                return Err(format!("--threads is not supported for 'ocr'\n{}", usage()));
            }
            Command::Ocr {
                data_dir,
                limit,
                batch,
                dry_run,
                json,
            }
        }
        "embed" => Command::Embed {
            data_dir,
            dim,
            limit,
            batch,
            threads: threads.unwrap_or(DEFAULT_INTRA_THREADS),
            dry_run,
            json,
        },
        "search" => {
            let q = query.ok_or_else(|| format!("missing search query\n{}", usage()))?;
            Command::Search {
                data_dir,
                query: q,
                limit: limit.unwrap_or(DEFAULT_SEARCH_LIMIT),
                min_score,
                threads: threads.unwrap_or(DEFAULT_INTRA_THREADS),
                json,
            }
        }
        "serve" => Command::Serve {
            data_dir,
            idle_exit: Duration::from_secs(idle_exit_secs),
            threads: threads.unwrap_or(DEFAULT_INTRA_THREADS),
            json,
        },
        "audition" => Command::Audition {
            data_dir,
            limit: limit.unwrap_or(DEFAULT_AUDITION_LIMIT),
            threads: threads.unwrap_or(DEFAULT_INTRA_THREADS),
            json,
        },
        "watch" => {
            if no_ocr && !embed {
                return Err(format!("--no-ocr requires --embed\n{}", usage()));
            }
            Command::Watch {
                data_dir,
                idle_exit: Duration::from_secs(idle_exit_secs),
                poll: Duration::from_millis(poll_ms),
                batch,
                require_ac,
                embed,
                no_ocr,
                dim,
                threads: threads.unwrap_or(DEFAULT_INTRA_THREADS),
                json,
            }
        }
        "warm" => {
            if threads.is_some() {
                return Err(format!(
                    "--threads is not supported for 'warm'\n{}",
                    usage()
                ));
            }
            Command::Warm { json }
        }
        "status" => {
            if threads.is_some() {
                return Err(format!(
                    "--threads is not supported for 'status'\n{}",
                    usage()
                ));
            }
            Command::Status {
                data_dir,
                dim,
                json,
            }
        }
        "rebuild" => {
            if threads.is_some() {
                return Err(format!(
                    "--threads is not supported for 'rebuild'\n{}",
                    usage()
                ));
            }
            Command::Rebuild {
                data_dir,
                kind,
                batch,
                dim,
                yes,
                json,
            }
        }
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
    let cleared_ocr =
        store.clear_ocr_cache(Some((backend.model_name(), backend.model_version())))?;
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
    Ok(RebuildReport {
        cleared_ocr,
        cleared_vectors: 0,
        ocr: Some(summary),
        vectors: None,
    })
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

fn prune_expired_search_misses(store: &ShelfStore, clock: &dyn Clock) {
    let cutoff = clock.now_unix_ms().saturating_sub(SEARCH_MISS_RETENTION_MS);
    drop(store.prune_old_search_misses(cutoff));
}

#[expect(
    clippy::too_many_arguments,
    reason = "injectable clock/poll/power hooks keep watch loop deterministically testable"
)]
fn run_watch_loop<Now, Sleep, OnAc, Stop>(
    store: &mut ShelfStore,
    data_dir: &Path,
    ocr_backend: Option<&dyn OcrBackend>,
    label: &str,
    embed_backend: Option<(&dyn EmbedBackend, &str, u16)>,
    idle_exit: Duration,
    poll: Duration,
    batch: usize,
    require_ac: bool,
    clock: &dyn Clock,
    mut now: Now,
    mut sleep: Sleep,
    mut is_on_ac: OnAc,
    mut should_stop: Stop,
) -> Result<WatchReport, SenseError>
where
    Now: FnMut() -> Instant,
    Sleep: FnMut(Duration),
    OnAc: FnMut() -> bool,
    Stop: FnMut() -> bool,
{
    let mut last_activity = now();
    let mut last_data_version = store.data_version()?;
    let mut total = WatchReport {
        ocr: match ocr_backend {
            Some(backend) => RunSummary {
                backend: label.to_owned(),
                model_name: backend.model_name().to_owned(),
                model_version: backend.model_version().to_owned(),
                ..Default::default()
            },
            None => RunSummary {
                backend: "disabled".to_owned(),
                model_name: "none".to_owned(),
                model_version: "v0".to_owned(),
                ..Default::default()
            },
        },
        vectors_indexed: 0,
        vectors_failed: 0,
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
            let mut ocr_indexed = 0usize;
            if let Some(backend) = ocr_backend {
                let pass =
                    run_ocr_pass(store, data_dir, backend, label, None, batch, false, clock)?;
                ocr_indexed = pass.indexed;
                total.ocr.processed += pass.processed;
                total.ocr.indexed += pass.indexed;
                total.ocr.empty += pass.empty;
                total.ocr.failed += pass.failed;
                total.ocr.skipped_stale += pass.skipped_stale;
                total.ocr.total_words += pass.total_words;
                total.ocr.notified_app |= pass.notified_app;
            }

            let mut embed_indexed = 0usize;
            if let Some((eb, elabel, dim)) = embed_backend {
                match run_embed_pass(store, data_dir, eb, elabel, dim, None, batch, false, clock) {
                    Ok(ep) => {
                        embed_indexed = ep.indexed;
                        total.vectors_indexed += ep.indexed;
                        total.vectors_failed += ep.failed;
                        total.ocr.notified_app |= ep.notified_app;
                    }
                    Err(err) => {
                        write_err(&format!("embed pass failed during watch: {err}"));
                    }
                }
            }

            // Only real indexed text or vectors reset the idle timer so broken/stale rows never
            // spin forever.
            if ocr_indexed > 0 || embed_indexed > 0 {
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
    clippy::too_many_arguments,
    reason = "watch runner forwards explicit CLI options"
)]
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
    embed: bool,
    no_ocr: bool,
    dim: u16,
    threads: usize,
    json: bool,
) -> Result<(), SenseError> {
    let ocr_opt = if no_ocr {
        None
    } else {
        Some(select_backend()?)
    };
    let embed_opt = if embed {
        Some(select_embed_backend(threads)?)
    } else {
        None
    };
    let mut store = open_store(data_dir)?;
    let clock = SystemClock;
    prune_expired_search_misses(&store, &clock);
    let (ocr_ref, label) = match ocr_opt.as_ref() {
        Some((backend, lbl)) => (Some(backend.as_ref() as &dyn OcrBackend), *lbl),
        None => (None, "disabled"),
    };
    let embed_ref = embed_opt
        .as_ref()
        .map(|(eb, elabel)| (eb.as_ref() as &dyn EmbedBackend, *elabel, dim));
    let total = run_watch_loop(
        &mut store,
        data_dir,
        ocr_ref,
        label,
        embed_ref,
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
            "watch idle-exit: indexed={} empty={} failed={} words={} vectors_indexed={} vectors_failed={}",
            total.ocr.indexed,
            total.ocr.empty,
            total.ocr.failed,
            total.ocr.total_words,
            total.vectors_indexed,
            total.vectors_failed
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
        Command::Status {
            data_dir,
            dim,
            json,
        } => {
            let store = open_store(&data_dir)?;
            prune_expired_search_misses(&store, &SystemClock);
            let (model_name, model_version) = model_identity();
            let ocr = store.ocr_stats(&model_name, &model_version)?;
            let (embed_model_name, embed_model_version) = embed_model_identity();
            let vectors = store.vector_stats(&embed_model_name, &embed_model_version, dim)?;
            if json {
                let report = StatusReport {
                    data_dir: data_dir.display().to_string(),
                    model_name,
                    model_version,
                    ocr,
                    embed_model_name,
                    embed_model_version,
                    vectors,
                };
                write_out(&serde_json::to_string(&report)?)?;
            } else {
                write_out(&format!(
                    "ocr: {model_name}@{model_version} — {} total, {} indexed, {} other-model, {} pending-local, {} pending-remote, {} words\nvectors: {embed_model_name}@{embed_model_version} ({dim}d) — {} eligible, {} indexed, {} other-model, {} pending, {} bytes",
                    ocr.total_images,
                    ocr.indexed_current_model,
                    ocr.indexed_other_model,
                    ocr.pending_local,
                    ocr.pending_remote,
                    ocr.total_words,
                    vectors.total_eligible,
                    vectors.indexed_current_model,
                    vectors.indexed_other_model,
                    vectors.pending,
                    vectors.bytes_stored
                ))?;
            }
        }
        Command::Embed {
            data_dir,
            dim,
            limit,
            batch,
            threads,
            dry_run,
            json,
        } => {
            let (backend, label) = select_embed_backend(threads)?;
            let mut store = open_store(&data_dir)?;
            let clock = SystemClock;
            prune_expired_search_misses(&store, &clock);
            let summary = run_embed_pass(
                &mut store,
                &data_dir,
                backend.as_ref(),
                label,
                dim,
                limit,
                batch,
                dry_run,
                &clock,
            )?;
            if json {
                write_out(&serde_json::to_string(&summary)?)?;
            } else if dry_run {
                write_out(&format!(
                    "dry-run: {} clip(s) pending for {}@{} ({dim}d)",
                    summary.processed, summary.model_name, summary.model_version
                ))?;
            } else {
                write_out(&format!(
                    "embed done: indexed={} failed={} skipped_stale={} dim={} notified={}",
                    summary.indexed,
                    summary.failed,
                    summary.skipped_stale,
                    summary.dim,
                    summary.notified_app
                ))?;
            }
        }
        Command::Search {
            data_dir,
            query,
            limit,
            min_score,
            threads,
            json,
        } => {
            let (backend, _) = select_embed_backend(threads)?;
            let store = open_store(&data_dir)?;
            let report = run_meaning_search(&store, backend.as_ref(), &query, limit, min_score)?;
            if json {
                write_out(&serde_json::to_string(&report)?)?;
            } else {
                let mut lines = Vec::new();
                lines.push(format!(
                    "search '{}' ({} vectors, {:.1} ms):",
                    report.query, report.vector_count, report.search_ms
                ));
                for h in &report.exact_hits {
                    lines.push(format!("  [fts] {} ({}) {}", h.item_id, h.kind, h.preview));
                }
                for h in &report.meaning_hits {
                    lines.push(format!(
                        "  [vec {:.3}] {} ({}) {}",
                        h.score.unwrap_or(0.0),
                        h.item_id,
                        h.kind,
                        h.preview
                    ));
                }
                write_out(&lines.join("\n"))?;
            }
        }
        Command::Serve {
            data_dir,
            idle_exit,
            threads,
            json,
        } => {
            let (backend, _) = select_embed_backend(threads)?;
            let sock_path = data_dir.join(SENSE_SOCKET_FILENAME);
            let summary = serve_socket(&sock_path, backend, idle_exit)?;
            if json {
                write_out(&serde_json::to_string(&summary)?)?;
            } else {
                write_out(&format!(
                    "serve exit ({}): requests={}",
                    summary.reason, summary.requests_served
                ))?;
            }
        }
        Command::Audition {
            data_dir,
            limit,
            threads,
            json,
        } => {
            let (backend, _) = select_embed_backend(threads)?;
            let store = open_store(&data_dir)?;
            prune_expired_search_misses(&store, &SystemClock);
            let report = run_audition(&store, backend.as_ref(), limit)?;
            if json {
                write_out(&serde_json::to_string(&report)?)?;
            } else {
                write_out(&format!(
                    "audition: pairs={} fts_hit@8={:.3} meaning_hit@8={:.3} lift={:+.3} abs_lift={:+} fts_mrr={:.3} meaning_mrr={:.3} min50={} promote={}",
                    report.pairs,
                    report.fts_hit_at_8,
                    report.meaning_hit_at_8,
                    report.lift_at_8,
                    report.abs_lift_at_8,
                    report.fts_mrr,
                    report.meaning_mrr,
                    report.meets_min_pairs_50,
                    report.meets_promotion_bar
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
            prune_expired_search_misses(&store, &clock);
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
            embed,
            no_ocr,
            dim,
            threads,
            json,
        } => {
            if !no_ocr && let Ok(tmp_root) = temp_root_dir(&data_dir) {
                sweep_stale_temp_dirs(&tmp_root, STALE_TEMP_DIR_AGE);
            }
            run_watch(
                &data_dir, idle_exit, poll, batch, require_ac, embed, no_ocr, dim, threads, json,
            )?;
        }
        Command::Rebuild {
            data_dir,
            kind,
            batch,
            dim,
            yes,
            json,
        } => {
            if !yes {
                write_err("rebuild clears cached index data; pass --yes to confirm");
                return Ok(ExitCode::from(2));
            }
            let mut store = open_store(&data_dir)?;
            let clock = SystemClock;
            let mut report = RebuildReport {
                cleared_ocr: 0,
                cleared_vectors: 0,
                ocr: None,
                vectors: None,
            };
            if matches!(kind, RebuildKind::Ocr | RebuildKind::All) {
                let (backend, label) = select_backend()?;
                if let Ok(tmp_root) = temp_root_dir(&data_dir) {
                    sweep_stale_temp_dirs(&tmp_root, STALE_TEMP_DIR_AGE);
                }
                let ocr_report = run_rebuild(
                    &mut store,
                    &data_dir,
                    backend.as_ref(),
                    label,
                    batch,
                    &clock,
                )?;
                report.cleared_ocr = ocr_report.cleared_ocr;
                report.ocr = ocr_report.ocr;
            }
            if matches!(kind, RebuildKind::Vectors | RebuildKind::All) {
                let (backend, label) = select_embed_backend(DEFAULT_INTRA_THREADS)?;
                report.cleared_vectors = store
                    .clear_vector_cache(Some((backend.model_name(), backend.model_version())))?;
                report.vectors = Some(run_embed_pass(
                    &mut store,
                    &data_dir,
                    backend.as_ref(),
                    label,
                    dim,
                    None,
                    batch,
                    false,
                    &clock,
                )?);
            }
            if json {
                write_out(&serde_json::to_string(&report)?)?;
            } else {
                write_out(&format!(
                    "rebuild done: cleared_ocr={} cleared_vectors={}",
                    report.cleared_ocr, report.cleared_vectors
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
            Some(&backend_fail),
            "mock",
            None,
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
        assert_eq!(summary.ocr.failed, 1);
        assert_eq!(summary.ocr.indexed, 0);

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
            Some(&backend_ac),
            "mock",
            None,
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
        assert_eq!(summary_ac.ocr.indexed, 1);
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
    #[expect(
        clippy::disallowed_methods,
        reason = "test seeds fake monotonic Instant clock for watch loop"
    )]
    fn watch_with_embed_indexes_vectors_and_respects_require_ac() {
        struct MockEmbed {
            calls: Cell<usize>,
            fail: bool,
        }

        impl EmbedBackend for MockEmbed {
            fn model_name(&self) -> &str {
                "mock-embed"
            }

            fn model_version(&self) -> &str {
                "v1"
            }

            fn native_dim(&self) -> u16 {
                64
            }

            fn embed_documents(&self, texts: &[String]) -> Result<Vec<Vec<f32>>, SenseError> {
                self.calls.set(self.calls.get() + 1);
                if self.fail {
                    return Err(SenseError::Backend("embed down".to_owned()));
                }
                Ok(texts
                    .iter()
                    .map(|_| {
                        let mut v = vec![0.0f32; 64];
                        v[0] = 1.0;
                        v
                    })
                    .collect())
            }

            fn embed_query(&self, _query: &str) -> Result<Vec<f32>, SenseError> {
                let mut v = vec![0.0f32; 64];
                v[0] = 1.0;
                Ok(v)
            }

            fn warm(&self) -> Result<WarmReport, SenseError> {
                Ok(WarmReport {
                    backend: "mock".to_owned(),
                    model_name: "mock-embed".to_owned(),
                    model_version: "v1".to_owned(),
                    warmed: true,
                    ms: 0.1,
                })
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let clock = FakeClock::new(1_766_586_000_000);
        let mut store = open_test_store(dir.path());
        let _img = add_image(&mut store, &clock, 11);

        // On battery with --require-ac, neither OCR nor embed runs until AC is present.
        let fake_now = Cell::new(Instant::now());
        let ac_checks = Cell::new(0usize);
        let ocr_backend = MockBackend::new(vec![Ok(vec![ok_result(
            Path::new("ac.png"),
            "EMBEDDED_ON_AC",
        )])]);
        let embed_ok = MockEmbed {
            calls: Cell::new(0),
            fail: false,
        };
        let report = run_watch_loop(
            &mut store,
            dir.path(),
            Some(&ocr_backend),
            "mock",
            Some((&embed_ok, "mock-embed", 64)),
            Duration::from_secs(30),
            Duration::from_secs(10),
            16,
            true,
            &clock,
            || fake_now.get(),
            |d| fake_now.set(fake_now.get() + d),
            || {
                let n = ac_checks.get();
                ac_checks.set(n + 1);
                n >= 1
            },
            || false,
        )
        .unwrap();
        assert_eq!(ac_checks.get(), 2);
        assert_eq!(report.ocr.indexed, 1);
        assert_eq!(report.vectors_indexed, 1);
        assert_eq!(report.vectors_failed, 0);
        assert_eq!(embed_ok.calls.get(), 1);
        assert_eq!(store.vector_revision().unwrap().0, 1);

        // A failing embed pass logs to stderr instead of failing the OCR watch loop.
        let _img2 = add_image(&mut store, &clock, 12);
        let ocr_backend2 = MockBackend::new(vec![Ok(vec![ok_result(
            Path::new("ok2.png"),
            "OCR_STILL_WORKS",
        )])]);
        let embed_fail = MockEmbed {
            calls: Cell::new(0),
            fail: true,
        };
        let fake_now2 = Cell::new(Instant::now());
        let report2 = run_watch_loop(
            &mut store,
            dir.path(),
            Some(&ocr_backend2),
            "mock",
            Some((&embed_fail, "mock-embed", 64)),
            Duration::from_secs(30),
            Duration::from_secs(10),
            16,
            false,
            &clock,
            || fake_now2.get(),
            |d| fake_now2.set(fake_now2.get() + d),
            || true,
            || false,
        )
        .unwrap();
        assert_eq!(report2.ocr.indexed, 1);
        assert_eq!(report2.vectors_indexed, 0);
        assert_eq!(embed_fail.calls.get(), 1);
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
        assert_eq!(report.cleared_ocr, 1);
        assert_eq!(report.ocr.as_ref().unwrap().indexed, 1);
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

    #[test]
    fn parse_threads_accepts_valid_counts_and_rejects_out_of_range() {
        let parse = |argv: &[&str]| parse_args_from(argv.iter().map(|s| (*s).to_owned()), false);

        match parse(&["embed", "--threads", "8"]).unwrap().unwrap() {
            Command::Embed { threads, .. } => assert_eq!(threads, 8),
            other => panic!("expected Embed, got {other:?}"),
        }
        match parse(&["embed"]).unwrap().unwrap() {
            Command::Embed { threads, .. } => assert_eq!(threads, DEFAULT_INTRA_THREADS),
            other => panic!("expected Embed, got {other:?}"),
        }
        match parse(&["search", "hello", "--threads", "6"])
            .unwrap()
            .unwrap()
        {
            Command::Search { threads, .. } => assert_eq!(threads, 6),
            other => panic!("expected Search, got {other:?}"),
        }
        match parse(&["serve", "--threads", "2"]).unwrap().unwrap() {
            Command::Serve { threads, .. } => assert_eq!(threads, 2),
            other => panic!("expected Serve, got {other:?}"),
        }
        match parse(&["watch", "--embed", "--threads", "12"])
            .unwrap()
            .unwrap()
        {
            Command::Watch { threads, .. } => assert_eq!(threads, 12),
            other => panic!("expected Watch, got {other:?}"),
        }
        match parse(&["audition", "--threads", "1"]).unwrap().unwrap() {
            Command::Audition { threads, .. } => assert_eq!(threads, 1),
            other => panic!("expected Audition, got {other:?}"),
        }

        let err_zero = parse(&["embed", "--threads", "0"]).unwrap_err();
        assert!(
            err_zero.contains("--threads must be between 1 and 64"),
            "{err_zero}"
        );

        let err_high = parse(&["embed", "--threads", "99"]).unwrap_err();
        assert!(
            err_high.contains("--threads must be between 1 and 64"),
            "{err_high}"
        );

        for unsupported in [
            &["rebuild", "--yes", "--threads", "8"][..],
            &["ocr", "--threads", "4"][..],
            &["warm", "--threads", "2"][..],
            &["status", "--threads", "2"][..],
        ] {
            let err = parse(unsupported).unwrap_err();
            assert!(
                err.contains("--threads is not supported"),
                "expected rejection for {unsupported:?}, got: {err}"
            );
        }
    }

    #[test]
    fn parse_watch_no_ocr_requires_embed_and_rejects_other_commands() {
        let parse = |argv: &[&str]| parse_args_from(argv.iter().map(|s| (*s).to_owned()), false);

        match parse(&["watch", "--no-ocr", "--embed"]).unwrap().unwrap() {
            Command::Watch { embed, no_ocr, .. } => {
                assert!(embed);
                assert!(no_ocr);
            }
            other => panic!("expected Watch, got {other:?}"),
        }
        match parse(&["watch", "--embed"]).unwrap().unwrap() {
            Command::Watch { embed, no_ocr, .. } => {
                assert!(embed);
                assert!(!no_ocr);
            }
            other => panic!("expected Watch, got {other:?}"),
        }

        let err = parse(&["watch", "--no-ocr"]).unwrap_err();
        assert!(err.contains("--no-ocr requires --embed"), "{err}");

        let err_other = parse(&["ocr", "--no-ocr"]).unwrap_err();
        assert!(
            err_other.contains("--no-ocr is only supported for 'watch'"),
            "{err_other}"
        );
    }

    #[test]
    #[expect(
        clippy::disallowed_methods,
        reason = "test seeds fake monotonic Instant clock for watch loop"
    )]
    fn watch_with_no_ocr_indexes_vectors_without_running_ocr() {
        struct MockEmbed {
            calls: Cell<usize>,
        }

        impl EmbedBackend for MockEmbed {
            fn model_name(&self) -> &str {
                "mock-embed"
            }

            fn model_version(&self) -> &str {
                "v1"
            }

            fn native_dim(&self) -> u16 {
                64
            }

            fn embed_documents(&self, texts: &[String]) -> Result<Vec<Vec<f32>>, SenseError> {
                self.calls.set(self.calls.get() + 1);
                Ok(texts
                    .iter()
                    .map(|_| {
                        let mut v = vec![0.0f32; 64];
                        v[0] = 1.0;
                        v
                    })
                    .collect())
            }

            fn embed_query(&self, _query: &str) -> Result<Vec<f32>, SenseError> {
                let mut v = vec![0.0f32; 64];
                v[0] = 1.0;
                Ok(v)
            }

            fn warm(&self) -> Result<WarmReport, SenseError> {
                Ok(WarmReport {
                    backend: "mock".to_owned(),
                    model_name: "mock-embed".to_owned(),
                    model_version: "v1".to_owned(),
                    warmed: true,
                    ms: 0.1,
                })
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let clock = FakeClock::new(1_766_586_000_000);
        let mut store = open_test_store(dir.path());
        let _img = add_image(&mut store, &clock, 21);
        clock.advance(1_000);
        let _text = ingest_clipboard_items(
            &mut store,
            &[vec![RawRepresentation {
                uti: "public.utf8-plain-text".to_owned(),
                bytes: b"embed-only watch text clip".to_vec(),
            }]],
            None,
            &PrivacyPolicy::default(),
            &DeviceId::new("mac"),
            &clock,
            &IngestOptions::default(),
        )
        .unwrap();

        let embed = MockEmbed {
            calls: Cell::new(0),
        };
        let fake_now = Cell::new(Instant::now());
        let report = run_watch_loop(
            &mut store,
            dir.path(),
            None,
            "disabled",
            Some((&embed, "mock-embed", 64)),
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

        assert_eq!(report.ocr.backend, "disabled");
        assert_eq!(report.ocr.processed, 0);
        assert_eq!(report.ocr.indexed, 0);
        assert_eq!(report.ocr.empty, 0);
        assert_eq!(report.ocr.failed, 0);
        assert_eq!(report.vectors_indexed, 2);
        assert_eq!(report.vectors_failed, 0);
        assert_eq!(embed.calls.get(), 1);
        assert_eq!(store.vector_revision().unwrap().0, 2);

        // Screenshot remains completely un-OCRed and no temp OCR directory was created.
        let ocr_stats = store.ocr_stats("mock-ocr", "v1").unwrap();
        assert_eq!(ocr_stats.pending_local, 1);
        assert_eq!(ocr_stats.indexed_current_model, 0);
        assert!(!dir.path().join("tmp").exists());
    }
}
