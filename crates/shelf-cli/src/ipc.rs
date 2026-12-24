//! Same-user `0600` local Unix domain socket notification bus (`shelf.sock`).
//!
//! CLI and MCP writes succeed standalone against SQLite WAL even when `Shelf.app` is closed, and
//! send a best-effort non-blocking notification over `shelf.sock` so a running visual shelf refreshes
//! in `< 1 ms`.

use std::io::{BufRead, BufReader, Read, Write};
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
    stream.write_all(line.as_bytes()).is_ok()
}

/// Same-user `0600` Unix socket at `<data_dir>/shelf.sock`, removed on drop.
#[derive(Debug)]
pub struct IpcListener {
    listener: UnixListener,
    path: PathBuf,
}

impl IpcListener {
    /// Binds a fresh `0600` Unix socket inside a `0700` data directory at `<data_dir>/shelf.sock`.
    /// Refuses to unlink a socket that has an active live listener.
    pub fn bind(data_dir: &Path) -> std::io::Result<Self> {
        std::fs::create_dir_all(data_dir)?;
        std::fs::set_permissions(data_dir, std::fs::Permissions::from_mode(0o700))?;
        let path = socket_path(data_dir);
        if path.exists() {
            if UnixStream::connect(&path).is_ok() {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::AddrInUse,
                    "another Shelf listener is already active on shelf.sock",
                ));
            }
            drop(std::fs::remove_file(&path));
        }
        let listener = UnixListener::bind(&path)?;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))?;
        listener.set_nonblocking(true)?;
        Ok(Self { listener, path })
    }

    /// Starts a thread that sleeps in the kernel until a client writes, and calls `on_event` on
    /// that thread for each event. Dropping the returned [`IpcThread`] stops and joins it and
    /// removes the socket.
    ///
    /// Clients are read side by side, so one that connects and says nothing delays nobody. Each
    /// gets [`CLIENT_DEADLINE`] and [`MAX_IPC_CONNECTION_BYTES`], and must be the user who owns the
    /// socket. `on_event` should hand the event over and return, since the next one waits for it.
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
        let (Ok(owner), Ok(listener)) = (
            std::fs::metadata(&self.path).map(|m| m.uid()),
            self.listener
                .try_clone()
                .and_then(tokio::net::UnixListener::from_std),
        ) else {
            return;
        };
        let (events, mut arrived) = mpsc::channel(MAX_CLIENTS);
        let mut clients = JoinSet::new();
        loop {
            tokio::select! {
                _ = &mut stopped => return,
                Some(event) = arrived.recv() => on_event(event),
                Some(_) = clients.join_next() => {}
                accepted = listener.accept(), if clients.len() < MAX_CLIENTS => match accepted {
                    Ok((client, _)) => {
                        // The 0600 socket in a 0700 folder already keeps other users out. A
                        // client that has written and gone can no longer be asked who it was.
                        if client.peer_cred().map_or(true, |peer| peer.uid() == owner) {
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
        drop(std::fs::remove_file(&self.path));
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
    fn a_silent_client_delays_nobody_and_dropping_the_thread_stops_it() {
        let dir = tempfile::tempdir().unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        let thread = IpcListener::bind(dir.path())
            .unwrap()
            .spawn(move |event| tx.send(event).unwrap())
            .unwrap();
        let mode = std::fs::metadata(socket_path(dir.path())).unwrap().mode();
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
