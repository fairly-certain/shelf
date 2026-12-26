//! Plain Unix socket client for `<data_dir>/sense.sock` with zero ML dependencies.
//!
//! Runs query embedding round-trips on a single lazily-spawned background thread so neither the
//! UI thread nor `ShelfWorker` ever blocks on `shelf-sense`. Uses a latest-wins mailbox so rapid
//! typing drops superseded queries immediately. When `item_vectors` is empty, `SenseClient` never
//! spawns a thread, touches the socket, or launches `shelf-sense`.

use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::Shutdown;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

use serde_json::Value;
use shelf_core::{Clock, ParsedQuery};
use shelf_protocol::ItemId;

/// Socket filename placed by `shelf-sense serve` inside Shelf's data directory.
pub(crate) const SENSE_SOCKET_FILENAME: &str = "sense.sock";
/// Bounded write timeout when sending an `embed_query` request line.
const WRITE_TIMEOUT: Duration = Duration::from_millis(250);
/// Bounded read timeout while waiting for `shelf-sense` to embed a query.
const READ_TIMEOUT: Duration = Duration::from_millis(1_500);
/// Maximum accepted single JSON response line (matches `shelf-sense/src/serve.rs`).
const MAX_RESPONSE_BYTES: u64 = 256 * 1024;
/// Minimum interval between detached `shelf-sense serve` spawn attempts.
const SPAWN_THROTTLE_MS: u64 = 15_000;
/// Maximum time to wait for a freshly spawned `shelf-sense serve` helper to bind `sense.sock`.
const SPAWN_RETRY_BUDGET_MS: u64 = 3_000;
/// Delay between `sense.sock` connection retries after spawning the helper.
const SPAWN_RETRY_STEP: Duration = Duration::from_millis(100);
/// Hard cap on retry iterations so a frozen fake clock can never spin forever.
const MAX_SPAWN_RETRIES: usize = 30;
/// Poll interval for reaping an active helper child process once idle.
const CHILD_REAP_POLL: Duration = Duration::from_secs(5);
/// Idle timeout passed to spawned `shelf-sense serve` helpers (seconds).
const HELPER_IDLE_EXIT_SECS: &str = "30";
/// Minimum interval between detached `shelf-sense watch` auto-indexing spawns.
const WATCH_SPAWN_THROTTLE_MS: u64 = 5 * 60 * 1_000;

/// Validated embedding reply returned by `sense.sock`.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct EmbedQueryReply {
    pub(crate) model_name: String,
    pub(crate) model_version: String,
    pub(crate) dim: u16,
    pub(crate) vec: Vec<f32>,
}

/// Pending latest-wins semantic search request handed to the background thread.
#[derive(Debug, Clone)]
pub(crate) struct SenseQueryJob {
    pub(crate) generation: u64,
    pub(crate) query: String,
    pub(crate) filter: Box<ParsedQuery>,
    pub(crate) exclude: Vec<ItemId>,
    pub(crate) limit: usize,
}

#[derive(Default)]
struct Mailbox {
    pending: Option<SenseQueryJob>,
    stop: bool,
}

type OnEmbedded = Arc<dyn Fn(SenseQueryJob, EmbedQueryReply) + Send + Sync + 'static>;

/// Lazily-started single background thread talking to `<data_dir>/sense.sock`.
pub(crate) struct SenseClient {
    data_dir: PathBuf,
    clock: Arc<dyn Clock>,
    on_embedded: OnEmbedded,
    mailbox: Arc<(Mutex<Mailbox>, Condvar)>,
    thread: Option<JoinHandle<()>>,
}

impl std::fmt::Debug for SenseClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SenseClient")
            .field("data_dir", &self.data_dir)
            .field("running", &self.thread.is_some())
            .finish_non_exhaustive()
    }
}

impl SenseClient {
    pub(crate) fn new(
        data_dir: PathBuf,
        clock: Arc<dyn Clock>,
        on_embedded: impl Fn(SenseQueryJob, EmbedQueryReply) + Send + Sync + 'static,
    ) -> Self {
        Self {
            data_dir,
            clock,
            on_embedded: Arc::new(on_embedded),
            mailbox: Arc::new((Mutex::new(Mailbox::default()), Condvar::new())),
            thread: None,
        }
    }

    /// Submits a query embedding job, overwriting any older job not yet picked up.
    /// Spawns the single `shelf-sense-client` thread lazily on first use.
    pub(crate) fn submit(&mut self, job: SenseQueryJob) {
        if self.thread.is_none() {
            self.start_thread();
        }
        let (lock, cvar) = &*self.mailbox;
        let mut guard = lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.pending = Some(job);
        cvar.notify_one();
    }

    #[expect(
        clippy::disallowed_methods,
        reason = "home(spawn): SenseClient owns and joins its single background thread on stop/Drop"
    )]
    fn start_thread(&mut self) {
        let mailbox = Arc::clone(&self.mailbox);
        let data_dir = self.data_dir.clone();
        let clock = Arc::clone(&self.clock);
        let on_embedded = Arc::clone(&self.on_embedded);
        let handle = std::thread::Builder::new()
            .name("shelf-sense-client".into())
            .spawn(move || run_loop(data_dir, clock, mailbox, on_embedded));
        match handle {
            Ok(h) => self.thread = Some(h),
            Err(err) => {
                eprintln!("shelf-desktop: could not start sense client thread ({err})");
            }
        }
    }

    /// Signals the background thread to exit and joins it cleanly.
    pub(crate) fn stop(&mut self) {
        let Some(handle) = self.thread.take() else {
            return;
        };
        let (lock, cvar) = &*self.mailbox;
        let mut guard = lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.stop = true;
        guard.pending = None;
        cvar.notify_all();
        drop(guard);
        drop(handle.join());
    }
}

impl Drop for SenseClient {
    fn drop(&mut self) {
        self.stop();
    }
}

fn run_loop(
    data_dir: PathBuf,
    clock: Arc<dyn Clock>,
    mailbox: Arc<(Mutex<Mailbox>, Condvar)>,
    on_embedded: OnEmbedded,
) {
    let socket_path = data_dir.join(SENSE_SOCKET_FILENAME);
    let mut last_spawn_ms: Option<u64> = None;
    let mut last_child: Option<Child> = None;

    loop {
        let job = {
            let (lock, cvar) = &*mailbox;
            let mut guard = lock
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            loop {
                if guard.stop {
                    reap_child(&mut last_child);
                    return;
                }
                if let Some(job) = guard.pending.take() {
                    break job;
                }
                if last_child.is_some() {
                    let (next, _) = cvar
                        .wait_timeout(guard, CHILD_REAP_POLL)
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    guard = next;
                    reap_child(&mut last_child);
                } else {
                    guard = cvar
                        .wait(guard)
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                }
            }
        };

        reap_child(&mut last_child);

        match request_embed_query(&socket_path, &job.query) {
            Ok(reply) => {
                on_embedded(job, reply);
            }
            Err(err) if is_socket_absent(&err) => {
                let now_ms = clock.now_unix_ms();
                let mut should_retry = false;
                if last_child.is_some() {
                    // Previous helper is still alive and warming up; never spawn a duplicate.
                    should_retry = true;
                } else if should_auto_spawn()
                    && last_spawn_ms
                        .is_none_or(|prev| now_ms.saturating_sub(prev) >= SPAWN_THROTTLE_MS)
                {
                    last_spawn_ms = Some(now_ms);
                    last_child = try_spawn_sense_serve(&data_dir);
                    should_retry = last_child.is_some();
                }
                if should_retry
                    && let Some(reply) = retry_after_spawn(
                        &socket_path,
                        &job.query,
                        clock.as_ref(),
                        &mailbox,
                        &mut last_child,
                    )
                {
                    on_embedded(job, reply);
                }
            }
            Err(_) => {
                // Meaning search is a quiet enhancement; transient timeouts never surface errors.
            }
        }
    }
}

/// Polls `sense.sock` after auto-spawn until the helper binds, `SPAWN_RETRY_BUDGET_MS` elapses,
/// the helper exits, or a newer query/stop supersedes this wait.
fn retry_after_spawn(
    socket_path: &Path,
    query: &str,
    clock: &dyn Clock,
    mailbox: &(Mutex<Mailbox>, Condvar),
    last_child: &mut Option<Child>,
) -> Option<EmbedQueryReply> {
    let deadline_ms = clock.now_unix_ms().saturating_add(SPAWN_RETRY_BUDGET_MS);
    let (lock, cvar) = mailbox;
    for _ in 0..MAX_SPAWN_RETRIES {
        {
            let guard = lock
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if guard.stop || guard.pending.is_some() {
                return None;
            }
            let (guard, _) = cvar
                .wait_timeout(guard, SPAWN_RETRY_STEP)
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if guard.stop || guard.pending.is_some() {
                return None;
            }
        }
        reap_child(last_child);
        match request_embed_query(socket_path, query) {
            Ok(reply) => return Some(reply),
            Err(err) if is_socket_absent(&err) => {
                if last_child.is_none() || clock.now_unix_ms() >= deadline_ms {
                    return None;
                }
            }
            Err(_) => return None,
        }
    }
    None
}

fn should_auto_spawn() -> bool {
    if std::env::var("SHELF_FAKE_PLATFORM")
        .ok()
        .is_some_and(|v| v.trim() == "1")
    {
        return false;
    }
    if std::env::args_os().any(|a| a == "--fake-platform") {
        return false;
    }
    true
}

fn is_socket_absent(err: &io::Error) -> bool {
    matches!(
        err.kind(),
        io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
    )
}

fn reap_child(slot: &mut Option<Child>) {
    if let Some(child) = slot.as_mut()
        && matches!(child.try_wait(), Ok(Some(_)) | Err(_))
    {
        *slot = None;
    }
}

/// Sends `{"op":"embed_query","query":"..."}\n` to `socket_path` and validates the JSON response.
pub(crate) fn request_embed_query(socket_path: &Path, query: &str) -> io::Result<EmbedQueryReply> {
    let mut stream = UnixStream::connect(socket_path)?;
    stream.set_write_timeout(Some(WRITE_TIMEOUT))?;
    stream.set_read_timeout(Some(READ_TIMEOUT))?;

    let req = serde_json::json!({
        "op": "embed_query",
        "query": query,
    });
    let mut payload = serde_json::to_vec(&req)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e.to_string()))?;
    payload.push(b'\n');
    stream.write_all(&payload)?;
    stream.flush()?;
    drop(stream.shutdown(Shutdown::Write));

    let mut line = Vec::new();
    let reader = BufReader::new(stream);
    let mut limited = reader.take(MAX_RESPONSE_BYTES + 1);
    limited.read_until(b'\n', &mut line)?;
    if line.len() as u64 > MAX_RESPONSE_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "sense.sock response exceeded 256 KiB limit",
        ));
    }
    if line.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::UnexpectedEof,
            "sense.sock closed without replying",
        ));
    }
    parse_embed_reply(&line)
}

fn parse_embed_reply(line: &[u8]) -> io::Result<EmbedQueryReply> {
    let val: Value = serde_json::from_slice(line)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))?;
    if val.get("ok").and_then(Value::as_bool) != Some(true) {
        let msg = val
            .get("error")
            .and_then(Value::as_str)
            .unwrap_or("sense.sock returned error");
        return Err(io::Error::other(msg.to_owned()));
    }
    let model_name = val
        .get("model_name")
        .and_then(Value::as_str)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "missing model_name"))?
        .to_owned();
    let model_version = val
        .get("model_version")
        .and_then(Value::as_str)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "missing model_version"))?
        .to_owned();
    let dim_u64 = val
        .get("dim")
        .and_then(Value::as_u64)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "missing dim"))?;
    let dim = u16::try_from(dim_u64)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "invalid dim"))?;
    let arr = val
        .get("vec")
        .and_then(Value::as_array)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "missing vec"))?;
    let mut vec = Vec::with_capacity(arr.len());
    for entry in arr {
        let f = entry
            .as_f64()
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "non-numeric vec element"))?
            as f32;
        if !f.is_finite() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "non-finite vec element",
            ));
        }
        vec.push(f);
    }
    if vec.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "empty embedding vector",
        ));
    }
    Ok(EmbedQueryReply {
        model_name,
        model_version,
        dim,
        vec,
    })
}

fn find_shelf_sense_binary() -> Option<PathBuf> {
    if let Some(dir) = std::env::current_exe()
        .and_then(std::fs::canonicalize)
        .ok()
        .and_then(|p| p.parent().map(Path::to_owned))
    {
        let sibling = dir.join("shelf-sense");
        if sibling.is_file() {
            return Some(sibling);
        }
    }
    if let Some(home) = std::env::var_os("HOME") {
        let local = PathBuf::from(home).join(".local/bin/shelf-sense");
        if local.is_file() {
            return Some(local);
        }
    }
    None
}

#[expect(
    clippy::disallowed_methods,
    reason = "home(process): launches detached shelf-sense serve helper on demand with bounded 30 s idle exit"
)]
fn try_spawn_sense_serve(data_dir: &Path) -> Option<Child> {
    if !should_auto_spawn() {
        return None;
    }
    let bin = find_shelf_sense_binary()?;
    Command::new(bin)
        .args(["serve", "--data-dir"])
        .arg(data_dir)
        .args(["--idle-exit", HELPER_IDLE_EXIT_SECS])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .ok()
}

/// Tracks the single gentle AC-only background `shelf-sense watch` child process.
#[derive(Debug, Default)]
pub(crate) struct BackgroundIndexer {
    child: Option<Child>,
    last_spawn_ms: Option<u64>,
    #[cfg(test)]
    spawn_requests: Vec<(bool, bool)>,
}

impl BackgroundIndexer {
    /// Returns true when a watch child handle is currently tracked.
    pub(crate) const fn has_child(&self) -> bool {
        self.child.is_some()
    }

    #[cfg(test)]
    pub(crate) fn set_child_for_test(&mut self, child: Child) {
        self.child = Some(child);
        self.last_spawn_ms = Some(1);
    }

    #[cfg(test)]
    pub(crate) fn take_spawn_requests(&mut self) -> Vec<(bool, bool)> {
        std::mem::take(&mut self.spawn_requests)
    }

    /// Reaps the previous watch helper if it has already exited so no zombie lingers.
    pub(crate) fn reap(&mut self) {
        reap_child(&mut self.child);
    }

    /// Terminates and synchronously reaps an active watch helper, resetting spawn throttling so
    /// re-enabling later can launch cleanly.
    pub(crate) fn stop(&mut self) {
        if let Some(mut child) = self.child.take() {
            drop(child.kill());
            drop(child.wait());
        }
        self.last_spawn_ms = None;
    }

    /// Returns `Some(retry_at_ms)` if an active child or the 5-minute spawn throttle prevents
    /// spawning right now, allowing callers to defer expensive pending-work SQLite scans.
    pub(crate) fn retry_at_if_busy_or_throttled(&mut self, clock: &dyn Clock) -> Option<u64> {
        self.reap();
        let now_ms = clock.now_unix_ms();
        if self.child.is_some() {
            return Some(now_ms.saturating_add(30_000));
        }
        if let Some(prev) = self.last_spawn_ms
            && now_ms.saturating_sub(prev) < WATCH_SPAWN_THROTTLE_MS
        {
            return Some(prev.saturating_add(WATCH_SPAWN_THROTTLE_MS));
        }
        None
    }

    /// Wakes `shelf-sense watch --data-dir <dir> --idle-exit 30 --require-ac [--no-ocr] [--embed]`
    /// gently when enabled, no previous watch child is alive, and at least 5 minutes have elapsed.
    ///
    /// Returns `Some(retry_at_ms)` when a wake was deferred by an active child or the 5-minute
    /// throttle so the caller can schedule a one-shot follow-up check instead of losing the clip.
    pub(crate) fn maybe_spawn(
        &mut self,
        data_dir: &Path,
        ocr: bool,
        embed: bool,
        clock: &dyn Clock,
    ) -> Option<u64> {
        if !ocr && !embed {
            return None;
        }
        if let Some(retry_at) = self.retry_at_if_busy_or_throttled(clock) {
            return Some(retry_at);
        }
        let now_ms = clock.now_unix_ms();
        #[cfg(test)]
        {
            let _ = data_dir;
            self.last_spawn_ms = Some(now_ms);
            self.spawn_requests.push((ocr, embed));
            None
        }
        #[cfg(not(test))]
        {
            if !should_auto_spawn() {
                return None;
            }
            self.last_spawn_ms = Some(now_ms);
            self.child = maybe_spawn_background_indexer(data_dir, ocr, embed);
            None
        }
    }
}

impl Drop for BackgroundIndexer {
    fn drop(&mut self) {
        self.reap();
    }
}

/// Builds the CLI arguments for `shelf-sense watch`.
fn background_indexer_args(data_dir: &Path, ocr: bool, embed: bool) -> Vec<std::ffi::OsString> {
    let mut args = vec![
        std::ffi::OsString::from("watch"),
        std::ffi::OsString::from("--data-dir"),
        data_dir.as_os_str().to_owned(),
        std::ffi::OsString::from("--idle-exit"),
        std::ffi::OsString::from(HELPER_IDLE_EXIT_SECS),
        std::ffi::OsString::from("--require-ac"),
    ];
    if !ocr {
        args.push(std::ffi::OsString::from("--no-ocr"));
    }
    if embed {
        args.push(std::ffi::OsString::from("--embed"));
    }
    args
}

/// Spawns a detached `shelf-sense watch` helper gated to mains power (`--require-ac`) with null
/// stdio and a 30 s idle exit.
#[cfg(not(test))]
#[expect(
    clippy::disallowed_methods,
    reason = "home(process): launches detached shelf-sense watch helper on mains power with bounded 30 s idle exit"
)]
pub(crate) fn maybe_spawn_background_indexer(
    data_dir: &Path,
    ocr: bool,
    embed: bool,
) -> Option<Child> {
    if (!ocr && !embed) || !should_auto_spawn() {
        return None;
    }
    let bin = find_shelf_sense_binary()?;
    let mut cmd = Command::new(bin);
    cmd.args(background_indexer_args(data_dir, ocr, embed))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn background_indexer_args_reflect_ocr_and_embed_flags() {
        let dir = Path::new("/tmp/shelf-test");
        let base = vec![
            "watch",
            "--data-dir",
            "/tmp/shelf-test",
            "--idle-exit",
            "30",
            "--require-ac",
        ];
        let to_strs = |v: Vec<std::ffi::OsString>| -> Vec<String> {
            v.into_iter()
                .map(|s| s.to_string_lossy().into_owned())
                .collect()
        };

        let mut expected_embed_no_ocr = base.clone();
        expected_embed_no_ocr.extend(["--no-ocr", "--embed"]);
        assert_eq!(
            to_strs(background_indexer_args(dir, false, true)),
            expected_embed_no_ocr
        );

        let mut expected_both = base.clone();
        expected_both.push("--embed");
        assert_eq!(
            to_strs(background_indexer_args(dir, true, true)),
            expected_both
        );

        assert_eq!(to_strs(background_indexer_args(dir, true, false)), base);
    }

    #[test]
    #[expect(
        clippy::disallowed_methods,
        reason = "unit test spawns a trivial sleep child to verify BackgroundIndexer::stop kills and reaps it"
    )]
    fn background_indexer_stop_kills_reaps_and_resets_throttle() {
        let child = Command::new("sleep")
            .arg("30")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let mut indexer = BackgroundIndexer {
            child: Some(child),
            last_spawn_ms: Some(123_456),
            spawn_requests: Vec::new(),
        };
        assert!(indexer.has_child());
        indexer.stop();
        assert!(!indexer.has_child());
        assert_eq!(indexer.last_spawn_ms, None);
    }
}
