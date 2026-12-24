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
use std::thread::JoinHandle;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use shelf_protocol::ItemId;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt};
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinSet;
use tokio::time::{sleep, timeout};

/// Default socket filename inside Shelf's data directory.
pub const SOCKET_FILENAME: &str = "shelf.sock";
/// Maximum bytes accepted per single IPC connection (bounds memory against malformed peers).
const MAX_IPC_CONNECTION_BYTES: u64 = 64 * 1024;
/// The listener's answer to an event it has taken.
const TAKEN: u8 = b'+';
/// How long one client may stay connected. Real ones are done in under a millisecond.
const CLIENT_DEADLINE: Duration = Duration::from_secs(1);
/// How long a sender waits for its answer. Longer than [`CLIENT_DEADLINE`], so a full house of
/// silent clients is thrown out first.
const ANSWER_WAIT: Duration = Duration::from_secs(2);
/// Events held for a callback that is still busy with an earlier one. When it is full, senders
/// wait.
const MAX_WAITING_EVENTS: usize = 256;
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
    },
}

/// Returns the canonical path `<data_dir>/shelf.sock`.
#[must_use]
pub fn socket_path(data_dir: &Path) -> PathBuf {
    data_dir.join(SOCKET_FILENAME)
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
    #[expect(
        clippy::disallowed_methods,
        reason = "home(process): IpcThread owns these threads and joins them on drop"
    )]
    pub fn spawn(
        self,
        mut on_event: impl FnMut(ShelfNotifyEvent) + Send + 'static,
    ) -> std::io::Result<IpcThread> {
        let runtime = tokio::runtime::Builder::new_current_thread()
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
        let listener = std::thread::Builder::new()
            .name("shelf-ipc".to_owned())
            .spawn(move || runtime.block_on(self.serve(events, stopped)))?;
        Ok(IpcThread {
            stop: Some(stop),
            threads: vec![listener, callback],
        })
    }

    async fn serve(
        self,
        events: mpsc::Sender<ShelfNotifyEvent>,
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
                            clients.spawn(async move {
                                drop(timeout(CLIENT_DEADLINE, read_client(client, events)).await);
                            });
                        }
                    }
                    // Out of file descriptors, most likely. Trying again at once would spin.
                    Err(_) => sleep(ACCEPT_RETRY).await,
                },
            }
        }
    }

    /// Drains all pending notifications without blocking. Used only by the desktop worker's
    /// polling loop; delete it when that loop moves to [`Self::spawn`].
    pub fn drain_events(&self) -> Vec<ShelfNotifyEvent> {
        let mut events = Vec::new();
        while let Ok((stream, _)) = self.listener.accept() {
            // On macOS a client starts out non-blocking because the listener is, and an event that
            // is still on its way would be missed.
            if stream.set_nonblocking(false).is_err()
                || stream
                    .set_read_timeout(Some(Duration::from_millis(50)))
                    .is_err()
            {
                continue;
            }
            let mut reader = BufReader::new((&stream).take(MAX_IPC_CONNECTION_BYTES));
            let mut line = String::new();
            loop {
                line.clear();
                match reader.read_line(&mut line) {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {
                        if let Ok(ev) = serde_json::from_str::<ShelfNotifyEvent>(line.trim()) {
                            events.push(ev);
                            drop((&stream).write_all(&[TAKEN]));
                        }
                    }
                }
            }
        }
        events
    }
}

/// Takes one client's events, a line each, until it closes or has sent too much.
async fn read_client(mut client: tokio::net::UnixStream, events: mpsc::Sender<ShelfNotifyEvent>) {
    let (from, mut to) = client.split();
    let mut lines = tokio::io::BufReader::new(from.take(MAX_IPC_CONNECTION_BYTES)).lines();
    while let Ok(Some(line)) = lines.next_line().await {
        if let Ok(event) = serde_json::from_str(line.trim())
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
        };
        assert!(notify_listener(dir.path(), &toggle));
        assert_eq!(rx.recv().unwrap(), ev);
        assert_eq!(rx.recv().unwrap(), toggle);
        let legacy: ShelfNotifyEvent = serde_json::from_str(r#"{"event":"toggle_shelf"}"#).unwrap();
        assert_eq!(
            legacy,
            ShelfNotifyEvent::ToggleShelf {
                activation_token: None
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

        // The loop the desktop worker still has.
        let listener = IpcListener::bind(dir.path()).unwrap();
        for _ in 0..200 {
            let mut events = Vec::new();
            std::thread::scope(|threads| {
                let sender =
                    threads.spawn(|| notify_listener(dir.path(), &ShelfNotifyEvent::SyncUpdated));
                while !sender.is_finished() {
                    events.extend(listener.drain_events());
                }
                assert!(sender.join().unwrap());
            });
            assert_eq!(events, [ShelfNotifyEvent::SyncUpdated]);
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
}
