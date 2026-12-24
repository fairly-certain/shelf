//! Same-user `0600` local Unix domain socket notification bus (`shelf.sock`).
//!
//! CLI and MCP writes succeed standalone against SQLite WAL even when `Shelf.app` is closed, and
//! send a best-effort non-blocking notification over `shelf.sock` so a running visual shelf refreshes
//! in `< 1 ms`.

use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use shelf_protocol::ItemId;

/// Default socket filename inside Shelf's data directory.
pub const SOCKET_FILENAME: &str = "shelf.sock";
/// Maximum bytes accepted per single IPC connection (bounds memory against malformed peers).
const MAX_IPC_CONNECTION_BYTES: u64 = 64 * 1024;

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
#[cfg(unix)]
pub fn notify_listener(data_dir: &Path, event: &ShelfNotifyEvent) -> bool {
    use std::os::unix::net::UnixStream;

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

#[cfg(not(unix))]
pub fn notify_listener(_data_dir: &Path, _event: &ShelfNotifyEvent) -> bool {
    false
}

/// Non-blocking `0600` Unix domain socket listener used by headless `shelf watch` and `Shelf.app`.
#[cfg(unix)]
#[derive(Debug)]
pub struct IpcListener {
    listener: std::os::unix::net::UnixListener,
    path: PathBuf,
}

#[cfg(unix)]
impl IpcListener {
    /// Binds a fresh `0600` Unix socket inside a `0700` data directory at `<data_dir>/shelf.sock`.
    /// Refuses to unlink a socket that has an active live listener.
    pub fn bind(data_dir: &Path) -> std::io::Result<Self> {
        use std::os::unix::fs::PermissionsExt;
        use std::os::unix::net::{UnixListener, UnixStream};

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

    /// Drains all pending notifications without blocking or allowing unbounded reads.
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

#[cfg(unix)]
impl Drop for IpcListener {
    fn drop(&mut self) {
        drop(std::fs::remove_file(&self.path));
    }
}

#[cfg(all(test, unix))]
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
}
