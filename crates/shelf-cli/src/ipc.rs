//! Same-user `0600` local Unix domain socket notification bus (`shelf.sock`).
//!
//! CLI and MCP writes succeed standalone against SQLite WAL even when `Shelf.app` is closed, and
//! send a best-effort notification over `shelf.sock` so a running visual shelf refreshes
//! in `< 1 ms`.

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
use tokio::io::{AsyncBufReadExt, AsyncReadExt};
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinSet;
use tokio::time::{sleep, timeout};

/// Default socket filename inside Shelf's data directory.
pub const SOCKET_FILENAME: &str = "shelf.sock";
/// Maximum bytes accepted per single IPC connection (bounds memory against malformed peers).
const MAX_IPC_CONNECTION_BYTES: u64 = 64 * 1024;
/// How long one client may stay connected. Real ones are done in under a millisecond.
const CLIENT_DEADLINE: Duration = Duration::from_secs(1);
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

/// Sends a best-effort, bounded-timeout notification to a running listener at `<data_dir>/shelf.sock`.
/// Returns `true` if a live listener accepted the event, `false` otherwise.
pub fn notify_listener(data_dir: &Path, event: &ShelfNotifyEvent) -> bool {
    let path = socket_path(data_dir);
    if !path.exists() {
        return false;
    }
    let Ok(mut stream) = UnixStream::connect(&path) else {
        return false;
    };
    let timeout = Some(Duration::from_millis(50));
    drop(stream.set_write_timeout(timeout));
    drop(stream.set_read_timeout(timeout));
    let Ok(mut line) = serde_json::to_string(event) else {
        return false;
    };
    line.push('\n');
    let sent =
        stream.write_all(line.as_bytes()).is_ok() && stream.shutdown(Shutdown::Write).is_ok();
    // The listener asks who is calling, and macOS cannot say once the caller has gone. So stay
    // until it hangs up.
    drop(stream.read(&mut [0]));
    sent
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

    /// Starts a thread that sleeps in the kernel until a client writes, and calls `on_event` on
    /// that thread for each event. Dropping the returned [`IpcThread`] stops and joins it and
    /// removes the socket.
    ///
    /// Clients are read side by side, so one that connects and says nothing delays nobody. Each
    /// gets [`CLIENT_DEADLINE`] and [`MAX_IPC_CONNECTION_BYTES`], and must be the user this
    /// process runs as. `on_event` should hand the event over and return, since the next one waits for it.
    #[expect(
        clippy::disallowed_methods,
        reason = "home(process): IpcThread owns this thread and joins it on drop"
    )]
    pub fn spawn(
        self,
        on_event: impl FnMut(ShelfNotifyEvent) + Send + 'static,
    ) -> std::io::Result<IpcThread> {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_io()
            .enable_time()
            .build()?;
        let (stop, stopped) = oneshot::channel();
        let thread = std::thread::Builder::new()
            .name("shelf-ipc".to_owned())
            .spawn(move || runtime.block_on(self.serve(on_event, stopped)))?;
        Ok(IpcThread {
            stop: Some(stop),
            thread: Some(thread),
        })
    }

    async fn serve(
        self,
        mut on_event: impl FnMut(ShelfNotifyEvent),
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
        let (events, mut arrived) = mpsc::channel(MAX_CLIENTS);
        let mut clients = JoinSet::new();
        loop {
            tokio::select! {
                _ = &mut stopped => return,
                Some(event) = arrived.recv() => on_event(event),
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
            drop(stream.set_read_timeout(Some(Duration::from_millis(50))));
            let mut reader = BufReader::new(stream.take(MAX_IPC_CONNECTION_BYTES));
            let mut line = String::new();
            loop {
                line.clear();
                match reader.read_line(&mut line) {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {
                        if let Ok(ev) = serde_json::from_str::<ShelfNotifyEvent>(line.trim()) {
                            events.push(ev);
                        }
                    }
                }
            }
        }
        events
    }
}

/// Reads one client's events, a line each, until it closes or has sent too much.
async fn read_client(client: tokio::net::UnixStream, events: mpsc::Sender<ShelfNotifyEvent>) {
    let mut lines = tokio::io::BufReader::new(client.take(MAX_IPC_CONNECTION_BYTES)).lines();
    while let Ok(Some(line)) = lines.next_line().await {
        if let Ok(event) = serde_json::from_str(line.trim())
            && events.send(event).await.is_err()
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

/// A running listener from [`IpcListener::spawn`]. Dropping it stops the thread and waits for it.
#[derive(Debug)]
pub struct IpcThread {
    stop: Option<oneshot::Sender<()>>,
    thread: Option<JoinHandle<()>>,
}

impl Drop for IpcThread {
    fn drop(&mut self) {
        drop(self.stop.take());
        if let Some(thread) = self.thread.take()
            // Dropped from inside `on_event`: the thread cannot wait for itself.
            && thread.thread().id() != std::thread::current().id()
        {
            drop(thread.join());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unix_socket_listener_receives_0600_notifications() {
        let dir = tempfile::tempdir().unwrap();
        let listener = IpcListener::bind(dir.path()).unwrap();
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
        let drained = listener.drain_events();
        assert_eq!(drained, vec![ev, toggle]);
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
