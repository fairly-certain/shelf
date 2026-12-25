//! Same-user `0600` local Unix domain socket notification bus (`shelf.sock`).
//!
//! CLI and MCP writes succeed standalone against SQLite WAL even when `Shelf.app` is closed, and
//! send a best-effort notification over `shelf.sock` so a running visual shelf refreshes
//! in `< 1 ms`.
//!
//! A client writes one event per line. The listener answers each with [`TAKEN`] once it knows who is
//! calling and has the event in its queue, so a client knows whether anybody heard it.

use std::fs::{self, File, TryLockError};
use std::io::{BufRead, BufReader, ErrorKind, Read, Write};
use std::net::Shutdown;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self as std_mpsc, TrySendError};
use std::thread::JoinHandle;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use shelf_protocol::{ActorMeta, ClipProvenance, ContentKind, ItemId};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt};
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinSet;
use tokio::time::{sleep, timeout};

/// Default socket filename inside Shelf's data directory.
pub const SOCKET_FILENAME: &str = "shelf.sock";
/// Maximum bytes accepted per single IPC connection (bounds memory against malformed peers).
const MAX_IPC_CONNECTION_BYTES: u64 = 512 * 1024;
/// Maximum total raw representation bytes eligible for `put` over `shelf.sock`.
pub const MAX_SOCKET_PUT_RAW_BYTES: usize = 256 * 1024;
/// Maximum total raw representation bytes eligible for `copy` over `shelf.sock`.
pub const MAX_SOCKET_COPY_RAW_BYTES: usize = 256 * 1024;
/// Sentinel error code telling the CLI to fall back seamlessly to SQLite without failing or auditing.
pub const SOCKET_ERR_FALLBACK_TOO_LARGE: u8 = 250;
/// Maximum bytes read from a single [`SocketReply`] line (comfortably fits 200 clip summaries).
const MAX_IPC_REPLY_BYTES: u64 = 4 * 1024 * 1024;
/// The listener's answer to an event it has taken.
const TAKEN: u8 = b'+';
/// The listener's prefix byte before a single-line JSON [`SocketReply`].
const QUERY_REPLY: u8 = b'=';
/// How long one client may stay connected. Real ones are done in under a millisecond.
const CLIENT_DEADLINE: Duration = Duration::from_secs(1);
/// How long a sender waits for its answer. Longer than [`CLIENT_DEADLINE`], so a full house of
/// silent clients is thrown out first.
const ANSWER_WAIT: Duration = Duration::from_secs(2);
/// Tight read/write timeout for read-only [`query_listener`] calls so the CLI falls back to
/// opening SQLite immediately when the app is busy or predates query RPC.
const QUERY_WAIT: Duration = Duration::from_millis(150);
/// Client timeout for mutating [`SocketQuery::Put`] and [`SocketQuery::Copy`] RPC calls.
pub const MUTATE_WAIT: Duration = Duration::from_millis(500);
/// Events held for a callback that is still busy with an earlier one. When it is full, senders
/// wait.
const MAX_WAITING_EVENTS: usize = 256;
/// Queries held for the query thread before answering with an error so callers fall back cleanly.
const MAX_WAITING_QUERIES: usize = 64;
/// Clients read at the same time. More wait in the kernel's queue.
const MAX_CLIENTS: usize = 32;
const ACCEPT_RETRY: Duration = Duration::from_millis(100);

/// Event broadcast over `shelf.sock` when an item or clipboard state changes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum ShelfNotifyEvent {
    ItemStored {
        item_id: ItemId,
        copied_live: bool,
    },
    ItemSaved {
        item_id: ItemId,
        is_saved: bool,
    },
    ItemDeleted {
        item_id: ItemId,
    },
    ClipboardCopied {
        item_id: ItemId,
    },
    SyncUpdated,
    ToggleShelf {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        activation_token: Option<String>,
        /// Set when a key ran the command, which it does again and again while it is held: when it
        /// ran, in milliseconds since the machine started.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pressed_at_ms: Option<u64>,
    },
}

/// Base64-encoded clipboard representation exchanged over `shelf.sock`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SocketRep {
    pub uti: String,
    pub bytes_b64: String,
}

impl SocketRep {
    /// Encodes raw bytes into a [`SocketRep`].
    #[must_use]
    pub fn from_raw(uti: String, bytes: &[u8]) -> Self {
        use base64::Engine;
        Self {
            uti,
            bytes_b64: base64::engine::general_purpose::STANDARD.encode(bytes),
        }
    }

    /// Decodes this [`SocketRep`] back into `(uti, raw_bytes)`.
    pub fn into_raw(self) -> Result<(String, Vec<u8>), base64::DecodeError> {
        use base64::Engine;
        let bytes = base64::engine::general_purpose::STANDARD.decode(self.bytes_b64)?;
        Ok((self.uti, bytes))
    }
}

/// Multi-item clipboard payload returned by [`SocketQuery::Copy`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SocketCopyPayload {
    pub item_id: String,
    pub plain_only: bool,
    pub items: Vec<Vec<SocketRep>>,
}

/// RPC query sent over `shelf.sock` to bypass opening SQLite when `Shelf.app` is warm.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "query", rename_all = "snake_case")]
pub enum SocketQuery {
    Latest {
        kind: Option<ContentKind>,
        agent: Option<String>,
    },
    List {
        limit: usize,
        offset: usize,
        kind: Option<ContentKind>,
        agent: Option<String>,
    },
    Search {
        text: String,
        limit: usize,
        offset: usize,
        agent: Option<String>,
    },
    Get {
        id: ItemId,
        agent: Option<String>,
    },
    Put {
        reps: Vec<SocketRep>,
        title: Option<String>,
        save: bool,
        copy: bool,
        agent: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        actor: Option<Box<ActorMeta>>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        provenance: Option<Box<ClipProvenance>>,
    },
    Copy {
        target: String,
        plain_only: bool,
        agent: Option<String>,
        max_bytes: usize,
    },
}

/// Outcome of sending a [`SocketQuery`] over `shelf.sock`.
///
/// Distinguishes [`Self::Unavailable`] (safe to fall back to SQLite) from [`Self::TimedOut`]
/// (request was already written to a query-capable listener, so mutating callers must not retry).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SocketCallOutcome {
    Reply(SocketReply),
    Unavailable,
    TimedOut,
}

/// Reply returned over `shelf.sock` after a [`QUERY_REPLY`] (`b'='`) prefix byte.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum SocketReply {
    Ok { payload_json: String },
    Err { message: String, code: i32 },
}

struct QueryRequest {
    query: SocketQuery,
    reply: oneshot::Sender<SocketReply>,
}

/// Returns the canonical path `<data_dir>/shelf.sock`.
#[must_use]
pub fn socket_path(data_dir: &Path) -> PathBuf {
    data_dir.join(SOCKET_FILENAME)
}

/// Sends a [`SocketQuery`] to `<data_dir>/shelf.sock` with `wait` as the socket read/write timeout.
///
/// Returns [`SocketCallOutcome::Unavailable`] when no listener is running, the request exceeds
/// [`MAX_IPC_CONNECTION_BYTES`], connecting or writing fails, the peer predates query RPC (EOF),
/// or the reply is malformed. Returns [`SocketCallOutcome::TimedOut`] only after the full query
/// was written and waiting for the reply timed out.
#[must_use]
pub fn query_listener_with_timeout(
    data_dir: &Path,
    query: &SocketQuery,
    wait: Duration,
) -> SocketCallOutcome {
    let path = socket_path(data_dir);
    if !path.exists() {
        return SocketCallOutcome::Unavailable;
    }
    let Ok(mut line) = serde_json::to_string(query) else {
        return SocketCallOutcome::Unavailable;
    };
    line.push('\n');
    if (line.len() as u64) > MAX_IPC_CONNECTION_BYTES {
        return SocketCallOutcome::Unavailable;
    }
    let Ok(mut stream) = UnixStream::connect(&path) else {
        return SocketCallOutcome::Unavailable;
    };
    if stream.set_write_timeout(Some(wait)).is_err() || stream.set_read_timeout(Some(wait)).is_err()
    {
        return SocketCallOutcome::Unavailable;
    }
    if stream.write_all(line.as_bytes()).is_err() || stream.shutdown(Shutdown::Write).is_err() {
        return SocketCallOutcome::Unavailable;
    }
    let mut prefix = [0u8; 1];
    if let Err(err) = stream.read_exact(&mut prefix) {
        return if matches!(err.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) {
            SocketCallOutcome::TimedOut
        } else {
            SocketCallOutcome::Unavailable
        };
    }
    if prefix[0] != QUERY_REPLY {
        return SocketCallOutcome::Unavailable;
    }
    let mut reader = BufReader::new(stream.take(MAX_IPC_REPLY_BYTES));
    let mut reply_line = String::new();
    match reader.read_line(&mut reply_line) {
        Ok(n) if n > 0 && reply_line.ends_with('\n') => {}
        Err(err) if matches!(err.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {
            return SocketCallOutcome::TimedOut;
        }
        _ => return SocketCallOutcome::Unavailable,
    }
    serde_json::from_str::<SocketReply>(reply_line.trim())
        .map_or(SocketCallOutcome::Unavailable, SocketCallOutcome::Reply)
}

/// Sends a read-only [`SocketQuery`] to `<data_dir>/shelf.sock` with a tight [`QUERY_WAIT`]
/// timeout. Returns `None` if no listener is running, the peer predates query RPC, or the request
/// times out.
#[must_use]
pub fn query_listener(data_dir: &Path, query: &SocketQuery) -> Option<SocketReply> {
    match query_listener_with_timeout(data_dir, query, QUERY_WAIT) {
        SocketCallOutcome::Reply(reply) => Some(reply),
        SocketCallOutcome::Unavailable | SocketCallOutcome::TimedOut => None,
    }
}

/// Sends an event to the listener at `<data_dir>/shelf.sock`, if one is running, and waits at most
/// [`ANSWER_WAIT`] for its answer. Returns `true` only when the listener said it has the event.
pub fn notify_listener(data_dir: &Path, event: &ShelfNotifyEvent) -> bool {
    let path = socket_path(data_dir);
    if !path.exists() {
        return false;
    }
    let Ok(mut stream) = UnixStream::connect(&path) else {
        return false;
    };
    // Without a limit, a listener that hangs would hang every sender.
    if stream.set_write_timeout(Some(ANSWER_WAIT)).is_err()
        || stream.set_read_timeout(Some(ANSWER_WAIT)).is_err()
    {
        return false;
    }
    let Ok(mut line) = serde_json::to_string(event) else {
        return false;
    };
    line.push('\n');
    let mut answer = [0];
    // Staying for the answer matters for one more reason: the listener asks who is calling, and
    // macOS cannot say once the caller has gone.
    stream.write_all(line.as_bytes()).is_ok()
        && stream.shutdown(Shutdown::Write).is_ok()
        && stream.read_exact(&mut answer).is_ok()
        && answer == [TAKEN]
}

/// Same-user `0600` Unix socket at `<data_dir>/shelf.sock`, removed on drop.
#[derive(Debug)]
pub struct IpcListener {
    listener: UnixListener,
    path: PathBuf,
    /// Which socket at `path` is this one.
    socket: (u64, u64),
    /// The data folder, locked for as long as this listener exists. The system lets go of the lock
    /// when a process dies, so a socket found while holding it belongs to nobody.
    _lock: File,
}

fn identity(path: &Path) -> std::io::Result<(u64, u64)> {
    fs::symlink_metadata(path).map(|m| (m.dev(), m.ino()))
}

impl IpcListener {
    /// Binds a fresh `0600` Unix socket inside a `0700` data directory at `<data_dir>/shelf.sock`,
    /// replacing one left by a crash. Fails with `AddrInUse` while another listener is running.
    pub fn bind(data_dir: &Path) -> std::io::Result<Self> {
        fs::create_dir_all(data_dir)?;
        fs::set_permissions(data_dir, fs::Permissions::from_mode(0o700))?;
        let lock = File::open(data_dir)?;
        lock.try_lock().map_err(|e| match e {
            TryLockError::WouldBlock => std::io::Error::new(
                ErrorKind::AddrInUse,
                "another Shelf listener is already active on shelf.sock",
            ),
            TryLockError::Error(e) => e,
        })?;
        let path = socket_path(data_dir);
        match fs::remove_file(&path) {
            Err(e) if e.kind() != ErrorKind::NotFound => return Err(e),
            _ => {}
        }
        let listener = UnixListener::bind(&path)?;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600))?;
        listener.set_nonblocking(true)?;
        Ok(Self {
            listener,
            socket: identity(&path)?,
            path,
            _lock: lock,
        })
    }

    /// Starts a thread that sleeps in the kernel until a client writes, and a second one that calls
    /// `on_event` for each event in turn. Dropping the returned [`IpcThread`] stops and joins both
    /// and removes the socket.
    ///
    /// Clients are read side by side, so one that connects and says nothing delays nobody. Each
    /// gets [`CLIENT_DEADLINE`] and [`MAX_IPC_CONNECTION_BYTES`], and must be the user this
    /// process runs as. A slow `on_event` delays the events after it, but no client.
    pub fn spawn(
        self,
        on_event: impl FnMut(ShelfNotifyEvent) + Send + 'static,
    ) -> std::io::Result<IpcThread> {
        self.spawn_inner(on_event, None)
    }

    /// Starts the listener like [`Self::spawn`] and also spawns a dedicated query thread for
    /// read-only [`SocketQuery`] requests. Queries run off the accept loop and off Tokio's
    /// blocking pool, so no extra worker threads are created and slow queries never stall events.
    pub fn spawn_with_queries(
        self,
        on_event: impl FnMut(ShelfNotifyEvent) + Send + 'static,
        on_query: impl FnMut(SocketQuery) -> SocketReply + Send + 'static,
    ) -> std::io::Result<IpcThread> {
        self.spawn_inner(on_event, Some(Box::new(on_query)))
    }

    #[expect(
        clippy::disallowed_methods,
        reason = "home(process): IpcThread owns these threads and joins them on drop"
    )]
    fn spawn_inner(
        self,
        mut on_event: impl FnMut(ShelfNotifyEvent) + Send + 'static,
        on_query: Option<Box<dyn FnMut(SocketQuery) -> SocketReply + Send + 'static>>,
    ) -> std::io::Result<IpcThread> {
        // Keep a single current-thread runtime (zero worker/blocking threads) because `rustix`
        // lacks macOS `getpeereid`/`LOCAL_PEERCRED` and `shelf-cli` forbids unsafe code.
        let runtime = tokio::runtime::Builder::new_current_thread()
            .max_blocking_threads(2)
            .enable_io()
            .enable_time()
            .build()?;
        let (stop, stopped) = oneshot::channel();
        let (events, mut arrived) = mpsc::channel(MAX_WAITING_EVENTS);
        // It ends by itself when the other thread, which holds the only sender, is gone.
        let callback = std::thread::Builder::new()
            .name("shelf-ipc-events".to_owned())
            .spawn(move || {
                while let Some(event) = arrived.blocking_recv() {
                    on_event(event);
                }
            })?;
        let mut threads = vec![callback];
        let queries = if let Some(mut on_query) = on_query {
            let (tx, rx) = std_mpsc::sync_channel::<QueryRequest>(MAX_WAITING_QUERIES);
            let query_thread = std::thread::Builder::new()
                .name("shelf-ipc-queries".to_owned())
                .spawn(move || {
                    while let Ok(req) = rx.recv() {
                        if req.reply.is_closed() {
                            continue;
                        }
                        let reply = on_query(req.query);
                        drop(req.reply.send(reply));
                    }
                })?;
            threads.push(query_thread);
            Some(tx)
        } else {
            None
        };
        let listener = std::thread::Builder::new()
            .name("shelf-ipc".to_owned())
            .spawn(move || runtime.block_on(self.serve(events, queries, stopped)))?;
        threads.insert(0, listener);
        Ok(IpcThread {
            stop: Some(stop),
            threads,
        })
    }

    async fn serve(
        self,
        events: mpsc::Sender<ShelfNotifyEvent>,
        queries: Option<std_mpsc::SyncSender<QueryRequest>>,
        mut stopped: oneshot::Receiver<()>,
    ) {
        let Ok(listener) = self
            .listener
            .try_clone()
            .and_then(tokio::net::UnixListener::from_std)
        else {
            return;
        };
        let user = rustix::process::geteuid().as_raw();
        let mut clients = JoinSet::new();
        loop {
            tokio::select! {
                _ = &mut stopped => return,
                Some(_) = clients.join_next() => {}
                accepted = listener.accept(), if clients.len() < MAX_CLIENTS => match accepted {
                    Ok((client, _)) => {
                        if client.peer_cred().is_ok_and(|peer| peer.uid() == user) {
                            let events = events.clone();
                            let queries = queries.clone();
                            clients.spawn(async move {
                                drop(timeout(CLIENT_DEADLINE, read_client(client, events, queries)).await);
                            });
                        }
                    }
                    // Out of file descriptors, most likely. Trying again at once would spin.
                    Err(_) => sleep(ACCEPT_RETRY).await,
                },
            }
        }
    }
}

/// Writes one `b'='` + JSON + `'\n'` reply for a [`SocketQuery`].
async fn write_reply(to: &mut tokio::net::unix::WriteHalf<'_>, reply: &SocketReply) -> bool {
    let Ok(mut line) = serde_json::to_string(reply) else {
        return false;
    };
    line.push('\n');
    to.write_all(&[QUERY_REPLY]).await.is_ok() && to.write_all(line.as_bytes()).await.is_ok()
}

/// Takes one client's events or read queries, a line each, until it closes or has sent too much.
async fn read_client(
    mut client: tokio::net::UnixStream,
    events: mpsc::Sender<ShelfNotifyEvent>,
    queries: Option<std_mpsc::SyncSender<QueryRequest>>,
) {
    let (from, mut to) = client.split();
    let mut lines = tokio::io::BufReader::new(from.take(MAX_IPC_CONNECTION_BYTES)).lines();
    while let Ok(Some(line)) = lines.next_line().await {
        let trimmed = line.trim();
        if let Ok(query) = serde_json::from_str::<SocketQuery>(trimmed) {
            let Some(ref tx) = queries else {
                // Event-only listener: ignore query lines so `query_listener` falls back cleanly.
                continue;
            };
            let (reply_tx, reply_rx) = oneshot::channel();
            match tx.try_send(QueryRequest {
                query,
                reply: reply_tx,
            }) {
                Ok(()) => match reply_rx.await {
                    Ok(reply) => {
                        if !write_reply(&mut to, &reply).await {
                            return;
                        }
                    }
                    Err(_) => return,
                },
                Err(TrySendError::Full(_)) => {
                    let busy = SocketReply::Err {
                        message: "query queue full".to_owned(),
                        code: 1,
                    };
                    if !write_reply(&mut to, &busy).await {
                        return;
                    }
                }
                Err(TrySendError::Disconnected(_)) => return,
            }
            continue;
        }
        if let Ok(event) = serde_json::from_str(trimmed)
            && (events.send(event).await.is_err() || to.write_all(&[TAKEN]).await.is_err())
        {
            return;
        }
    }
}

impl Drop for IpcListener {
    fn drop(&mut self) {
        if identity(&self.path).is_ok_and(|there| there == self.socket) {
            drop(fs::remove_file(&self.path));
        }
    }
}

/// A running listener from [`IpcListener::spawn`]. Dropping it stops the listener, lets the callback
/// have the events that were taken, and waits for both.
#[derive(Debug)]
pub struct IpcThread {
    stop: Option<oneshot::Sender<()>>,
    threads: Vec<JoinHandle<()>>,
}

impl Drop for IpcThread {
    fn drop(&mut self) {
        drop(self.stop.take());
        for thread in self.threads.drain(..) {
            // Dropped from inside `on_event`: that thread cannot wait for itself.
            if thread.thread().id() != std::thread::current().id() {
                drop(thread.join());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The app listens for as long as it runs, and it is the one that erases.
    #[test]
    fn listening_does_not_keep_the_history_from_being_rewritten() {
        let dir = tempfile::tempdir().unwrap();
        let clock = shelf_core::FakeClock::new(1_766_586_000_000);
        let mut store = crate::content::tests::store(dir.path());
        let _listener = IpcListener::bind(dir.path()).unwrap();
        for n in 0..20 {
            let words = format!("abcdefghij{n} klmnopqrst{n} uvwxyz{n}");
            let item = crate::content::tests::keep(&mut store, &words, &clock);
            let done = store.erase_item(item.id, &clock).unwrap();
            assert_eq!((done.erased, done.unfinished), (1, None), "{n}");
        }
    }

    #[test]
    fn unix_socket_listener_receives_0600_notifications() {
        let dir = tempfile::tempdir().unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        let _thread = IpcListener::bind(dir.path())
            .unwrap()
            .spawn(move |event| tx.send(event).unwrap())
            .unwrap();
        let id = ItemId::from_unix_ms(1_766_586_000_000, [4; 10]);
        let ev = ShelfNotifyEvent::ItemStored {
            item_id: id,
            copied_live: true,
        };
        assert!(notify_listener(dir.path(), &ev));
        let toggle = ShelfNotifyEvent::ToggleShelf {
            activation_token: Some("tok-123".to_owned()),
            pressed_at_ms: Some(12),
        };
        assert_eq!(rx.recv_timeout(Duration::from_secs(5)).unwrap(), ev);
        assert!(notify_listener(dir.path(), &toggle));
        assert_eq!(rx.recv_timeout(Duration::from_secs(5)).unwrap(), toggle);
        let legacy: ShelfNotifyEvent = serde_json::from_str(r#"{"event":"toggle_shelf"}"#).unwrap();
        assert_eq!(
            legacy,
            ShelfNotifyEvent::ToggleShelf {
                activation_token: None,
                pressed_at_ms: None,
            }
        );
    }

    #[test]
    fn one_of_many_starting_at_once_gets_the_socket_and_keeps_it() {
        for _ in 0..50 {
            let dir = tempfile::tempdir().unwrap();
            // What a crash leaves behind: a socket nobody is listening on.
            drop(UnixListener::bind(socket_path(dir.path())).unwrap());
            let start = std::sync::Barrier::new(8);
            let bound: Vec<IpcListener> = std::thread::scope(|threads| {
                let starting: Vec<_> = (0..8)
                    .map(|_| {
                        threads.spawn(|| {
                            start.wait();
                            IpcListener::bind(dir.path())
                        })
                    })
                    .collect();
                starting
                    .into_iter()
                    .filter_map(|thread| thread.join().unwrap().ok())
                    .collect()
            });
            assert_eq!(bound.len(), 1);
            // Its socket is the one at the path, not one that another start has since removed.
            let _client = UnixStream::connect(socket_path(dir.path())).unwrap();
            assert!(bound[0].listener.accept().is_ok());
        }
    }

    #[test]
    fn a_listener_leaves_a_socket_that_is_no_longer_its_own() {
        let dir = tempfile::tempdir().unwrap();
        let first = IpcListener::bind(dir.path()).unwrap();
        fs::remove_file(socket_path(dir.path())).unwrap();
        // Still running, so nobody else may start, even with its socket gone.
        assert_eq!(
            IpcListener::bind(dir.path()).unwrap_err().kind(),
            ErrorKind::AddrInUse
        );
        let other = UnixListener::bind(socket_path(dir.path())).unwrap();
        drop(first);
        assert!(UnixStream::connect(socket_path(dir.path())).is_ok());
        drop(other);
        assert!(IpcListener::bind(dir.path()).is_ok());
    }

    #[test]
    fn a_sender_is_told_yes_only_by_a_listener_that_has_its_event() {
        let dir = tempfile::tempdir().unwrap();
        // Something listens, but never reads.
        let deaf = UnixListener::bind(socket_path(dir.path())).unwrap();
        assert!(!notify_listener(dir.path(), &ShelfNotifyEvent::SyncUpdated));
        drop(deaf);

        let (tx, rx) = std::sync::mpsc::channel();
        let _thread = IpcListener::bind(dir.path())
            .unwrap()
            .spawn(move |event| tx.send(event).unwrap())
            .unwrap();
        for _ in 0..200 {
            assert!(notify_listener(dir.path(), &ShelfNotifyEvent::SyncUpdated));
            let heard = rx.recv_timeout(Duration::from_secs(5));
            assert_eq!(heard, Ok(ShelfNotifyEvent::SyncUpdated));
        }
    }

    #[test]
    fn a_slow_callback_loses_nothing_and_holds_no_sender_up() {
        let dir = tempfile::tempdir().unwrap();
        let (release, held) = std::sync::mpsc::channel::<()>();
        let (tx, rx) = std::sync::mpsc::channel();
        let _thread = IpcListener::bind(dir.path())
            .unwrap()
            .spawn(move |event| {
                assert!(held.recv().is_err());
                tx.send(event).unwrap();
            })
            .unwrap();
        // All ten are taken while the first is still being handled.
        for _ in 0..10 {
            assert!(notify_listener(dir.path(), &ShelfNotifyEvent::SyncUpdated));
        }
        assert!(rx.try_recv().is_err());
        drop(release);
        assert_eq!(rx.iter().take(10).count(), 10);
    }

    #[test]
    fn a_silent_client_delays_nobody_and_dropping_the_thread_stops_it() {
        let dir = tempfile::tempdir().unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        let thread = IpcListener::bind(dir.path())
            .unwrap()
            .spawn(move |event| tx.send(event).unwrap())
            .unwrap();
        let mode = fs::metadata(socket_path(dir.path())).unwrap().mode();
        assert_eq!(mode & 0o777, 0o600);

        let stuck: Vec<UnixStream> = (0..10)
            .map(|_| UnixStream::connect(socket_path(dir.path())).unwrap())
            .collect();
        (&stuck[0]).write_all(b"{\"event\":").unwrap();
        // One client floods without ever finishing a line.
        let mut flood = UnixStream::connect(socket_path(dir.path())).unwrap();
        flood
            .set_write_timeout(Some(Duration::from_millis(200)))
            .unwrap();
        drop(flood.write_all(&vec![b'x'; 1024 * 1024]));

        for _ in 0..5 {
            assert!(notify_listener(dir.path(), &ShelfNotifyEvent::SyncUpdated));
            // Well inside CLIENT_DEADLINE, so it was not the silent clients timing out.
            let event = rx.recv_timeout(Duration::from_millis(300)).unwrap();
            assert_eq!(event, ShelfNotifyEvent::SyncUpdated);
        }

        drop(thread);
        // The callback, and with it the sender, is gone: the thread really ended.
        assert!(rx.recv().is_err());
        assert!(!socket_path(dir.path()).exists());
        assert!(!notify_listener(dir.path(), &ShelfNotifyEvent::SyncUpdated));
        drop(stuck);
    }

    #[test]
    fn socket_query_round_trips_and_coexists_with_notifications() {
        let dir = tempfile::tempdir().unwrap();
        let (ev_tx, ev_rx) = std::sync::mpsc::channel();
        let id = ItemId::from_unix_ms(1_766_586_000_000, [7; 10]);
        let thread = IpcListener::bind(dir.path())
            .unwrap()
            .spawn_with_queries(
                move |event| ev_tx.send(event).unwrap(),
                move |query| match query {
                    SocketQuery::Latest { kind, agent } => SocketReply::Ok {
                        payload_json: serde_json::json!({
                            "op": "latest",
                            "kind": kind,
                            "agent": agent,
                        })
                        .to_string(),
                    },
                    SocketQuery::List {
                        limit,
                        offset,
                        kind,
                        agent,
                    } => SocketReply::Ok {
                        payload_json: serde_json::json!({
                            "op": "list",
                            "limit": limit,
                            "offset": offset,
                            "kind": kind,
                            "agent": agent,
                        })
                        .to_string(),
                    },
                    SocketQuery::Search {
                        text,
                        limit,
                        offset,
                        agent,
                    } => SocketReply::Ok {
                        payload_json: serde_json::json!({
                            "op": "search",
                            "text": text,
                            "limit": limit,
                            "offset": offset,
                            "agent": agent,
                        })
                        .to_string(),
                    },
                    SocketQuery::Get { id, agent } => SocketReply::Err {
                        message: format!("missing {id} for {agent:?}"),
                        code: 3,
                    },
                    SocketQuery::Put { .. } => SocketReply::Err {
                        message: "unused".to_owned(),
                        code: 1,
                    },
                    SocketQuery::Copy { .. } => SocketReply::Err {
                        message: "unused".to_owned(),
                        code: 1,
                    },
                },
            )
            .unwrap();

        let latest = query_listener(
            dir.path(),
            &SocketQuery::Latest {
                kind: Some(ContentKind::Code),
                agent: Some("cli".to_owned()),
            },
        )
        .unwrap();
        assert!(matches!(latest, SocketReply::Ok { .. }));
        if let SocketReply::Ok { payload_json } = latest {
            let v: serde_json::Value = serde_json::from_str(&payload_json).unwrap();
            assert_eq!(v["op"], "latest");
            assert_eq!(v["kind"], "code");
            assert_eq!(v["agent"], "cli");
        }

        let list = query_listener(
            dir.path(),
            &SocketQuery::List {
                limit: 10,
                offset: 2,
                kind: None,
                agent: None,
            },
        )
        .unwrap();
        if let SocketReply::Ok { payload_json } = list {
            let v: serde_json::Value = serde_json::from_str(&payload_json).unwrap();
            assert_eq!(v["limit"], 10);
            assert_eq!(v["offset"], 2);
        } else {
            panic!("expected Ok reply");
        }

        let search = query_listener(
            dir.path(),
            &SocketQuery::Search {
                text: "rust".to_owned(),
                limit: 5,
                offset: 0,
                agent: None,
            },
        )
        .unwrap();
        if let SocketReply::Ok { payload_json } = search {
            let v: serde_json::Value = serde_json::from_str(&payload_json).unwrap();
            assert_eq!(v["text"], "rust");
        } else {
            panic!("expected Ok reply");
        }

        let err = query_listener(dir.path(), &SocketQuery::Get { id, agent: None }).unwrap();
        assert_eq!(
            err,
            SocketReply::Err {
                message: format!("missing {id} for None"),
                code: 3,
            }
        );

        assert!(notify_listener(dir.path(), &ShelfNotifyEvent::SyncUpdated));
        assert_eq!(
            ev_rx.recv_timeout(Duration::from_secs(5)).unwrap(),
            ShelfNotifyEvent::SyncUpdated
        );
        drop(thread);
        assert_eq!(
            query_listener(
                dir.path(),
                &SocketQuery::Latest {
                    kind: None,
                    agent: None,
                },
            ),
            None
        );
    }

    #[test]
    fn query_listener_falls_back_when_no_query_handler_or_slow_or_malformed() {
        // 1. Event-only listener (older server) ignores queries so caller gets None.
        let dir = tempfile::tempdir().unwrap();
        let (ev_tx, ev_rx) = std::sync::mpsc::channel();
        let thread = IpcListener::bind(dir.path())
            .unwrap()
            .spawn(move |event| ev_tx.send(event).unwrap())
            .unwrap();
        assert_eq!(
            query_listener(
                dir.path(),
                &SocketQuery::Latest {
                    kind: None,
                    agent: None,
                },
            ),
            None
        );
        assert!(notify_listener(dir.path(), &ShelfNotifyEvent::SyncUpdated));
        assert_eq!(
            ev_rx.recv_timeout(Duration::from_secs(5)).unwrap(),
            ShelfNotifyEvent::SyncUpdated
        );
        drop(thread);

        // 2. Slow query handler times out within QUERY_WAIT without blocking events.
        let dir2 = tempfile::tempdir().unwrap();
        let (ev_tx2, ev_rx2) = std::sync::mpsc::channel();
        let (release, held) = std::sync::mpsc::channel::<()>();
        let thread2 = IpcListener::bind(dir2.path())
            .unwrap()
            .spawn_with_queries(
                move |event| ev_tx2.send(event).unwrap(),
                move |_query| {
                    assert!(held.recv().is_err());
                    SocketReply::Ok {
                        payload_json: "{}".to_owned(),
                    }
                },
            )
            .unwrap();
        #[expect(
            clippy::disallowed_methods,
            reason = "home(time): test checks real socket read timeout"
        )]
        let started = std::time::Instant::now();
        assert_eq!(
            query_listener(
                dir2.path(),
                &SocketQuery::Latest {
                    kind: None,
                    agent: None,
                },
            ),
            None
        );
        assert!(started.elapsed() < Duration::from_secs(1));
        assert!(notify_listener(dir2.path(), &ShelfNotifyEvent::SyncUpdated));
        assert_eq!(
            ev_rx2.recv_timeout(Duration::from_millis(300)).unwrap(),
            ShelfNotifyEvent::SyncUpdated
        );
        drop(release);
        drop(thread2);

        // 3. Malformed response bytes return None cleanly.
        let dir3 = tempfile::tempdir().unwrap();
        let listener = UnixListener::bind(socket_path(dir3.path())).unwrap();
        #[expect(
            clippy::disallowed_methods,
            reason = "home(process): test joins its one responder thread before returning"
        )]
        let responder = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut buf = [0u8; 256];
            drop(stream.read(&mut buf));
            drop(stream.write_all(b"=not-json\n"));
        });
        assert_eq!(
            query_listener(
                dir3.path(),
                &SocketQuery::Latest {
                    kind: None,
                    agent: None,
                },
            ),
            None
        );
        responder.join().unwrap();
    }

    #[test]
    fn socket_rep_and_put_copy_round_trip_within_512_kib_limit() {
        let raw = vec![0xABu8; 256 * 1024];
        let rep = SocketRep::from_raw("public.data".to_owned(), &raw);
        let (uti, decoded) = rep.clone().into_raw().unwrap();
        assert_eq!(uti, "public.data");
        assert_eq!(decoded, raw);

        let dir = tempfile::tempdir().unwrap();
        let _thread =
            IpcListener::bind(dir.path())
                .unwrap()
                .spawn_with_queries(
                    |_| {},
                    |query| {
                        match query {
                    SocketQuery::Put { reps, title, save, copy, agent, .. } => SocketReply::Ok {
                        payload_json: serde_json::json!({
                            "count": reps.len(),
                            "bytes": reps.into_iter().next().unwrap().into_raw().unwrap().1.len(),
                            "title": title,
                            "save": save,
                            "copy": copy,
                            "agent": agent,
                        })
                        .to_string(),
                    },
                    SocketQuery::Copy { target, plain_only, agent, max_bytes } => {
                        let payload = SocketCopyPayload {
                            item_id: target,
                            plain_only,
                            items: vec![vec![SocketRep::from_raw(
                                "public.utf8-plain-text".to_owned(),
                                format!("{agent:?}:{max_bytes}").as_bytes(),
                            )]],
                        };
                        SocketReply::Ok {
                            payload_json: serde_json::to_string(&payload).unwrap(),
                        }
                    }
                    _ => SocketReply::Err {
                        message: "unexpected".to_owned(),
                        code: 1,
                    },
                }
                    },
                )
                .unwrap();

        let put_outcome = query_listener_with_timeout(
            dir.path(),
            &SocketQuery::Put {
                reps: vec![rep],
                title: Some("big".to_owned()),
                save: true,
                copy: false,
                agent: Some("tester".to_owned()),
                actor: None,
                provenance: None,
            },
            MUTATE_WAIT,
        );
        let SocketCallOutcome::Reply(SocketReply::Ok { payload_json }) = put_outcome else {
            panic!("expected Reply(Ok), got {put_outcome:?}");
        };
        let v: serde_json::Value = serde_json::from_str(&payload_json).unwrap();
        assert_eq!(v["bytes"], 256 * 1024);
        assert_eq!(v["title"], "big");
        assert_eq!(v["save"], true);
        assert_eq!(v["copy"], false);
        assert_eq!(v["agent"], "tester");

        let copy_outcome = query_listener_with_timeout(
            dir.path(),
            &SocketQuery::Copy {
                target: "latest".to_owned(),
                plain_only: true,
                agent: Some("tester".to_owned()),
                max_bytes: MAX_SOCKET_COPY_RAW_BYTES,
            },
            MUTATE_WAIT,
        );
        let SocketCallOutcome::Reply(SocketReply::Ok { payload_json }) = copy_outcome else {
            panic!("expected Reply(Ok), got {copy_outcome:?}");
        };
        let payload: SocketCopyPayload = serde_json::from_str(&payload_json).unwrap();
        assert_eq!(payload.item_id, "latest");
        assert!(payload.plain_only);
        assert_eq!(payload.items.len(), 1);
    }

    #[test]
    fn query_listener_with_timeout_distinguishes_unavailable_from_timed_out() {
        let missing_dir = tempfile::tempdir().unwrap();
        assert_eq!(
            query_listener_with_timeout(
                missing_dir.path(),
                &SocketQuery::Latest {
                    kind: None,
                    agent: None,
                },
                Duration::from_millis(50),
            ),
            SocketCallOutcome::Unavailable
        );

        // Event-only listener closes without answering -> Unavailable (safe fallback).
        let ev_dir = tempfile::tempdir().unwrap();
        let ev_thread = IpcListener::bind(ev_dir.path())
            .unwrap()
            .spawn(|_| {})
            .unwrap();
        assert_eq!(
            query_listener_with_timeout(
                ev_dir.path(),
                &SocketQuery::Latest {
                    kind: None,
                    agent: None,
                },
                Duration::from_millis(100),
            ),
            SocketCallOutcome::Unavailable
        );
        drop(ev_thread);

        // Active query-capable listener that stalls past wait -> TimedOut (must not retry writes).
        let slow_dir = tempfile::tempdir().unwrap();
        let (release, held) = std::sync::mpsc::channel::<()>();
        let slow_thread = IpcListener::bind(slow_dir.path())
            .unwrap()
            .spawn_with_queries(
                |_| {},
                move |_| {
                    assert!(held.recv().is_err());
                    SocketReply::Ok {
                        payload_json: "{}".to_owned(),
                    }
                },
            )
            .unwrap();
        assert_eq!(
            query_listener_with_timeout(
                slow_dir.path(),
                &SocketQuery::Put {
                    reps: vec![SocketRep::from_raw(
                        "public.utf8-plain-text".to_owned(),
                        b"hi",
                    )],
                    title: None,
                    save: false,
                    copy: false,
                    agent: None,
                    actor: None,
                    provenance: None,
                },
                Duration::from_millis(80),
            ),
            SocketCallOutcome::TimedOut
        );
        drop(release);
        drop(slow_thread);
    }
}
