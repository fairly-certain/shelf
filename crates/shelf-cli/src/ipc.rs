//! Same-user `0600` local Unix domain socket notification bus (`shelf.sock`).
//!
//! CLI and MCP writes succeed standalone against SQLite WAL even when `Shelf.app` is closed, and
//! send a best-effort notification over `shelf.sock` so a running visual shelf refreshes
//! in `< 1 ms`.
//!
//! A client writes one event per line. The listener answers each with [`TAKEN`] once it knows who is
//! calling and has the event in its queue, so a client knows whether anybody heard it.
//!
//! Push subscribers connect with `{"subscribe":{...}}\n` and enter a dedicated
//! [`MAX_SUBSCRIBERS`] pool exempt from [`MAX_CLIENTS`] and [`CLIENT_DEADLINE`]. Each push frame is
//! written as `b'>'` + JSON + `'\n'` with a [`SUBSCRIBER_WRITE_TIMEOUT`] drop timeout so a stalled
//! subscriber can never block capture, UI, or other subscribers.

use std::collections::{HashMap, VecDeque};
use std::fs::{self, File, TryLockError};
use std::io::{BufRead, BufReader, ErrorKind, Read, Write};
use std::net::Shutdown;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{self as std_mpsc, TrySendError};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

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
/// The listener's prefix byte before a single-line JSON [`PushFrame`].
pub const PUSH_FRAME: u8 = b'>';
/// Dedicated subscriber pool size, strictly exempt from [`MAX_CLIENTS`] and [`CLIENT_DEADLINE`].
pub const MAX_SUBSCRIBERS: usize = 16;
/// Drop timeout for writing one push frame to a subscriber socket.
pub const SUBSCRIBER_WRITE_TIMEOUT: Duration = Duration::from_millis(50);
/// Bounded in-memory push event replay ring capacity.
pub const REPLAY_CAPACITY: usize = 256;
/// Per-subscriber bounded outbound frame channel capacity.
const SUBSCRIBER_CHANNEL_CAPACITY: usize = 64;
/// How long one regular client may stay connected. Real ones are done in under a millisecond.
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
/// Regular clients read at the same time. More wait in the kernel's queue.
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
    Trigger {
        source: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        item_id: Option<ItemId>,
        seq: i64,
        event_id: String,
    },
    EventsCleared {
        boot_epoch: u64,
    },
    SyncUpdated,
    /// Emitted by `shelf-sense` after committing OCR or vector updates so the desktop worker
    /// refreshes its in-memory indexes without re-spawning `shelf-sense`.
    SenseUpdated,
    /// Emitted by `shelf mirror` after updating `mirror_latest_dir` so the desktop worker reloads
    /// the mirror target directory immediately.
    MirrorConfigChanged,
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
    Find {
        text: String,
        limit: usize,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cursor: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        agent: Option<String>,
        #[serde(default)]
        all_history: bool,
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

/// Request sent by a push subscriber as the first line on `shelf.sock` wrapped in
/// `{"subscribe": ...}`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SubscribeRequest {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub after_seq: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub boot_epoch: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub device: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    /// Marks internal infrastructure bridges (e.g. `shelf-inbox-ipc`) so they receive push
    /// wakeups without appearing as an "Agent waiting" indicator on desktop.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub internal: bool,
}

impl SubscribeRequest {
    /// Returns `true` when `event` satisfies this subscriber's filters.
    #[must_use]
    pub fn matches(&self, event: &PushEvent) -> bool {
        if let Some(ref k) = self.kind
            && !event.kind.eq_ignore_ascii_case(k)
        {
            return false;
        }
        if let Some(ref s) = self.source
            && event
                .source
                .as_deref()
                .is_none_or(|ev_s| !ev_s.eq_ignore_ascii_case(s))
        {
            return false;
        }
        if let Some(ref d) = self.device
            && event
                .device
                .as_deref()
                .is_none_or(|ev_d| !ev_d.eq_ignore_ascii_case(d))
        {
            return false;
        }
        true
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct SubscribeEnvelope {
    subscribe: SubscribeRequest,
}

/// Metadata-only event pushed over `shelf.sock` (never carries clip bodies or private context).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PushEvent {
    pub seq: i64,
    pub boot_epoch: u64,
    pub event_id: String,
    pub kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub item_id: Option<ItemId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub device: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub actor_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub app_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    pub at_ms: u64,
}

/// Frame emitted by the server on a push subscriber connection after [`PUSH_FRAME`] (`b'>'`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum PushFrame {
    Ready { current_seq: i64, boot_epoch: u64 },
    Item(PushEvent),
    Lagged { earliest_seq: i64, boot_epoch: u64 },
}

/// Snapshot of one currently connected push subscriber (for non-nagging Settings/status cues).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActiveWaiter {
    pub id: u64,
    pub agent: Option<String>,
    pub label: Option<String>,
    pub kind_filter: Option<String>,
    pub connected_at_ms: u64,
}

/// Outcome of a durable SQLite replay lookup requested by [`EventBroadcaster`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReplayResult {
    Events(Vec<PushEvent>),
    Lagged { earliest_seq: i64 },
}

/// Reply handle for a durable replay lookup, keeping downstream crates free of `tokio` types.
#[derive(Debug)]
pub struct ReplayReply(oneshot::Sender<ReplayResult>);

impl ReplayReply {
    /// Sends the durable replay result back to the waiting subscriber handshake.
    pub fn send(self, result: ReplayResult) {
        drop(self.0.send(result));
    }
}

type ReplayFn = Arc<dyn Fn(i64, usize) -> oneshot::Receiver<ReplayResult> + Send + Sync>;
type WaiterChangeFn = Arc<dyn Fn() + Send + Sync>;
type SubscribeAuthFn =
    Arc<dyn Fn(Option<&str>) -> oneshot::Receiver<Result<(), String>> + Send + Sync>;

/// Std-channel reply handle for [`EventBroadcaster::set_auth_checker_std`].
#[derive(Debug)]
pub struct AuthReply(oneshot::Sender<Result<(), String>>);

impl AuthReply {
    /// Sends the authorisation verdict back to the subscriber handshake.
    pub fn send(self, result: Result<(), String>) {
        drop(self.0.send(result));
    }
}

struct SubscriberEntry {
    tx: mpsc::Sender<PushFrame>,
    filter: SubscribeRequest,
    waiter: ActiveWaiter,
}

struct EventHubInner {
    boot_epoch: u64,
    current_seq: i64,
    replay: VecDeque<PushEvent>,
    subscribers: HashMap<u64, SubscriberEntry>,
    next_sub_id: u64,
    replay_fn: Option<ReplayFn>,
    on_waiter_change: Option<WaiterChangeFn>,
    auth_fn: Option<SubscribeAuthFn>,
}

/// Cloneable non-blocking push event fan-out handle shared between [`IpcListener`] and `Worker`.
#[derive(Clone)]
pub struct EventBroadcaster {
    inner: Arc<Mutex<EventHubInner>>,
}

impl std::fmt::Debug for EventBroadcaster {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let g = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        f.debug_struct("EventBroadcaster")
            .field("boot_epoch", &g.boot_epoch)
            .field("current_seq", &g.current_seq)
            .field("replay_len", &g.replay.len())
            .field("subscribers", &g.subscribers.len())
            .finish()
    }
}

impl Default for EventBroadcaster {
    fn default() -> Self {
        Self::new(1, 0)
    }
}

impl EventBroadcaster {
    /// Creates a new broadcaster seeded with `boot_epoch` and `current_seq`.
    #[must_use]
    pub fn new(boot_epoch: u64, current_seq: i64) -> Self {
        Self {
            inner: Arc::new(Mutex::new(EventHubInner {
                boot_epoch: if boot_epoch == 0 { 1 } else { boot_epoch },
                current_seq,
                replay: VecDeque::with_capacity(REPLAY_CAPACITY),
                subscribers: HashMap::new(),
                next_sub_id: 1,
                replay_fn: None,
                on_waiter_change: None,
                auth_fn: None,
            })),
        }
    }

    /// Updates the store boot epoch announced in `Ready` / `Lagged` frames and clears the stale
    /// in-memory replay ring when the epoch changed.
    pub fn set_boot_epoch(&self, epoch: u64) {
        let mut g = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let next = if epoch == 0 { 1 } else { epoch };
        if g.boot_epoch != next {
            g.boot_epoch = next;
            g.replay.clear();
        }
    }

    /// Advances the tracked `current_seq` floor.
    pub fn set_current_seq(&self, seq: i64) {
        let mut g = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if seq > g.current_seq {
            g.current_seq = seq;
        }
    }

    /// Installs a non-blocking durable replay callback consulted when `after_seq` predates the
    /// bounded in-memory replay ring.
    pub fn set_replay_provider(
        &self,
        provider: impl Fn(i64, usize) -> oneshot::Receiver<ReplayResult> + Send + Sync + 'static,
    ) {
        let mut g = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        g.replay_fn = Some(Arc::new(provider));
    }

    /// Installs a non-blocking durable replay callback using [`ReplayReply`] so callers outside
    /// `shelf-cli` need not depend on or name `tokio`.
    pub fn set_replay_provider_std(
        &self,
        provider: impl Fn(i64, usize, ReplayReply) + Send + Sync + 'static,
    ) {
        let provider = Arc::new(provider);
        self.set_replay_provider(move |after_seq, limit| {
            let (tx, rx) = oneshot::channel();
            provider(after_seq, limit, ReplayReply(tx));
            rx
        });
    }

    /// Installs a lightweight callback invoked (outside the lock) whenever a subscriber connects
    /// or disconnects.
    pub fn set_on_waiter_change(&self, cb: impl Fn() + Send + Sync + 'static) {
        let mut g = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        g.on_waiter_change = Some(Arc::new(cb));
    }

    /// Installs an authorisation check invoked before accepting a push subscriber (so revoked
    /// clients or `allow_read = false` are denied before replaying any event metadata).
    pub fn set_auth_checker_std(
        &self,
        checker: impl Fn(Option<String>, AuthReply) + Send + Sync + 'static,
    ) {
        let checker = Arc::new(checker);
        let mut g = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        g.auth_fn = Some(Arc::new(move |agent: Option<&str>| {
            let (tx, rx) = oneshot::channel();
            checker(agent.map(ToOwned::to_owned), AuthReply(tx));
            rx
        }));
    }

    fn check_subscribe_auth(
        &self,
        agent: Option<&str>,
    ) -> Option<oneshot::Receiver<Result<(), String>>> {
        let checker = {
            let g = self
                .inner
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            g.auth_fn.clone()
        };
        checker.map(|f| f(agent))
    }

    /// Returns the current boot epoch.
    #[must_use]
    pub fn boot_epoch(&self) -> u64 {
        self.inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .boot_epoch
    }

    /// Returns the highest sequence number seen by this broadcaster.
    #[must_use]
    pub fn current_seq(&self) -> i64 {
        self.inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .current_seq
    }

    /// Returns snapshots of all currently connected external push subscribers (excluding internal
    /// infrastructure bridges marked with `internal: true`).
    #[must_use]
    pub fn active_waiters(&self) -> Vec<ActiveWaiter> {
        let g = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut waiters: Vec<ActiveWaiter> = g
            .subscribers
            .values()
            .filter(|e| !e.filter.internal)
            .map(|e| e.waiter.clone())
            .collect();
        waiters.sort_by_key(|w| w.id);
        waiters
    }

    /// Returns the count of currently connected push subscribers.
    #[must_use]
    pub fn subscriber_count(&self) -> usize {
        self.inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .subscribers
            .len()
    }

    /// Appends `event` to the bounded replay ring and fans it out via non-blocking `try_send`.
    /// Stalled subscribers whose bounded channel is full are dropped immediately without blocking.
    pub fn broadcast(&self, event: PushEvent) {
        let notify = {
            let mut g = self
                .inner
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if event.seq > g.current_seq {
                g.current_seq = event.seq;
            }
            if g.replay.len() >= REPLAY_CAPACITY {
                g.replay.pop_front();
            }
            g.replay.push_back(event.clone());
            let mut dropped_external = false;
            g.subscribers.retain(|_, entry| {
                if !entry.filter.matches(&event) {
                    return true;
                }
                let ok = entry.tx.try_send(PushFrame::Item(event.clone())).is_ok();
                if !ok && !entry.filter.internal {
                    dropped_external = true;
                }
                ok
            });
            if dropped_external {
                g.on_waiter_change.clone()
            } else {
                None
            }
        };
        if let Some(cb) = notify {
            cb();
        }
    }

    fn unregister(&self, sub_id: u64) {
        let notify = {
            let mut g = self
                .inner
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            match g.subscribers.remove(&sub_id) {
                Some(entry) if !entry.filter.internal => g.on_waiter_change.clone(),
                _ => None,
            }
        };
        if let Some(cb) = notify {
            cb();
        }
    }

    fn prepare_register(&self, req: &SubscribeRequest, connected_at_ms: u64) -> RegisterPlan {
        let mut g = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let boot_epoch = g.boot_epoch;
        let current_seq = g.current_seq;
        if let Some(wanted_epoch) = req.boot_epoch
            && wanted_epoch != boot_epoch
        {
            let earliest_seq = g.replay.front().map_or(current_seq, |e| e.seq);
            return RegisterPlan::Lagged {
                earliest_seq,
                boot_epoch,
            };
        }
        if let Some(after_seq) = req.after_seq {
            let oldest_in_ring = g.replay.front().map(|e| e.seq);
            let need_durable = match oldest_in_ring {
                Some(first) => after_seq < first.saturating_sub(1),
                None => after_seq < current_seq,
            };
            if need_durable {
                if let Some(ref provider) = g.replay_fn {
                    return RegisterPlan::NeedDurable {
                        boot_epoch,
                        current_seq,
                        rx: provider(after_seq, REPLAY_CAPACITY),
                    };
                }
                let earliest_seq = oldest_in_ring.unwrap_or(current_seq);
                return RegisterPlan::Lagged {
                    earliest_seq,
                    boot_epoch,
                };
            }
        }
        let replayed: Vec<PushEvent> = if let Some(after_seq) = req.after_seq {
            g.replay
                .iter()
                .filter(|e| e.seq > after_seq && req.matches(e))
                .cloned()
                .collect()
        } else {
            Vec::new()
        };
        let (sub_id, rx, cb) = insert_subscriber(&mut g, req, connected_at_ms);
        RegisterPlan::Ready {
            sub_id,
            rx,
            current_seq,
            boot_epoch,
            replayed,
            on_change: cb,
        }
    }

    fn finish_register(
        &self,
        req: &SubscribeRequest,
        connected_at_ms: u64,
        durable: Vec<PushEvent>,
    ) -> FinishRegisterOutcome {
        let mut g = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let boot_epoch = g.boot_epoch;
        let current_seq = g.current_seq;
        if let Some(wanted_epoch) = req.boot_epoch
            && wanted_epoch != boot_epoch
        {
            let earliest_seq = g.replay.front().map_or(current_seq, |e| e.seq);
            return FinishRegisterOutcome::Lagged {
                earliest_seq,
                boot_epoch,
            };
        }
        let max_durable = durable.last().map_or(0, |e| e.seq);
        let after_seq = req.after_seq.unwrap_or(0).max(max_durable);
        if let Some(front) = g.replay.front()
            && front.seq > after_seq.saturating_add(1)
        {
            return FinishRegisterOutcome::Lagged {
                earliest_seq: front.seq,
                boot_epoch,
            };
        }
        let mut replayed: Vec<PushEvent> = durable.into_iter().filter(|e| req.matches(e)).collect();
        for ev in &g.replay {
            if ev.seq > after_seq && req.matches(ev) {
                replayed.push(ev.clone());
            }
        }
        let (sub_id, rx, cb) = insert_subscriber(&mut g, req, connected_at_ms);
        FinishRegisterOutcome::Ready {
            sub_id,
            rx,
            current_seq,
            boot_epoch,
            replayed,
            on_change: cb,
        }
    }
}

enum FinishRegisterOutcome {
    Lagged {
        earliest_seq: i64,
        boot_epoch: u64,
    },
    Ready {
        sub_id: u64,
        rx: mpsc::Receiver<PushFrame>,
        current_seq: i64,
        boot_epoch: u64,
        replayed: Vec<PushEvent>,
        on_change: Option<WaiterChangeFn>,
    },
}

fn insert_subscriber(
    g: &mut EventHubInner,
    req: &SubscribeRequest,
    connected_at_ms: u64,
) -> (u64, mpsc::Receiver<PushFrame>, Option<WaiterChangeFn>) {
    let sub_id = g.next_sub_id;
    g.next_sub_id = g.next_sub_id.saturating_add(1);
    let (tx, rx) = mpsc::channel(SUBSCRIBER_CHANNEL_CAPACITY);
    let waiter = ActiveWaiter {
        id: sub_id,
        agent: req.agent.clone(),
        label: req.label.clone(),
        kind_filter: req.kind.clone(),
        connected_at_ms,
    };
    g.subscribers.insert(
        sub_id,
        SubscriberEntry {
            tx,
            filter: req.clone(),
            waiter,
        },
    );
    let on_change = if req.internal {
        None
    } else {
        g.on_waiter_change.clone()
    };
    (sub_id, rx, on_change)
}

enum RegisterPlan {
    Lagged {
        earliest_seq: i64,
        boot_epoch: u64,
    },
    NeedDurable {
        boot_epoch: u64,
        current_seq: i64,
        rx: oneshot::Receiver<ReplayResult>,
    },
    Ready {
        sub_id: u64,
        rx: mpsc::Receiver<PushFrame>,
        current_seq: i64,
        boot_epoch: u64,
        replayed: Vec<PushEvent>,
        on_change: Option<WaiterChangeFn>,
    },
}

struct SubSlotGuard {
    counter: Arc<AtomicUsize>,
    broadcaster: EventBroadcaster,
    sub_id: Option<u64>,
}

impl Drop for SubSlotGuard {
    fn drop(&mut self) {
        if let Some(id) = self.sub_id.take() {
            self.broadcaster.unregister(id);
        }
        self.counter.fetch_sub(1, Ordering::AcqRel);
    }
}

fn try_acquire_sub_slot(counter: &AtomicUsize) -> bool {
    let mut cur = counter.load(Ordering::Acquire);
    loop {
        if cur >= MAX_SUBSCRIBERS {
            return false;
        }
        match counter.compare_exchange_weak(cur, cur + 1, Ordering::AcqRel, Ordering::Acquire) {
            Ok(_) => return true,
            Err(next) => cur = next,
        }
    }
}

#[expect(
    clippy::disallowed_methods,
    reason = "home(time): ActiveWaiter records real wall-clock connect time for elapsed display"
)]
fn unix_now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|d| u64::try_from(d.as_millis()).ok())
        .unwrap_or(0)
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

/// Outcome of a blocking [`subscribe_events`] session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SubscribeOutcome {
    /// Callback returned `false` to stop cleanly.
    Stopped,
    /// `max_wait` elapsed before stopping.
    TimedOut,
    /// No listener was running or it refused/did not speak push frames.
    Unavailable,
    /// Server disconnected mid-stream.
    Disconnected,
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

/// Connects to `<data_dir>/shelf.sock` as a push event subscriber and delivers each [`PushFrame`]
/// to `on_frame` until `on_frame` returns `false`, `max_wait` expires, or the server closes.
pub fn subscribe_events(
    data_dir: &Path,
    req: &SubscribeRequest,
    max_wait: Duration,
    on_frame: impl FnMut(PushFrame) -> bool,
) -> SubscribeOutcome {
    subscribe_events_cancellable(data_dir, req, max_wait, None, |_| {}, on_frame)
}

/// Like [`subscribe_events`], additionally polling `cancel_rx` and invoking `on_progress(elapsed)`
/// every ~15 seconds while keeping one persistent Unix socket subscription open.
#[expect(
    clippy::disallowed_methods,
    reason = "home(time): blocking UnixStream subscriber enforces real socket read deadline and progress ticks"
)]
pub fn subscribe_events_cancellable(
    data_dir: &Path,
    req: &SubscribeRequest,
    max_wait: Duration,
    cancel_rx: Option<&std::sync::mpsc::Receiver<()>>,
    mut on_progress: impl FnMut(u64),
    mut on_frame: impl FnMut(PushFrame) -> bool,
) -> SubscribeOutcome {
    let path = socket_path(data_dir);
    if !path.exists() {
        return SubscribeOutcome::Unavailable;
    }
    let Ok(mut line) = serde_json::to_string(&SubscribeEnvelope {
        subscribe: req.clone(),
    }) else {
        return SubscribeOutcome::Unavailable;
    };
    line.push('\n');
    let Ok(mut stream) = UnixStream::connect(&path) else {
        return SubscribeOutcome::Unavailable;
    };
    let started = std::time::Instant::now();
    let deadline = started + max_wait;
    let mut next_progress = started + Duration::from_secs(15);
    let poll_slice = Duration::from_millis(200);
    let max_slice = if cancel_rx.is_some() {
        poll_slice
    } else {
        Duration::from_secs(15)
    };
    let initial_slice = max_wait.min(max_slice).max(Duration::from_millis(1));
    let init_timeout = QUERY_WAIT.min(max_wait.max(Duration::from_millis(1)));
    if stream.set_write_timeout(Some(init_timeout)).is_err()
        || stream.set_read_timeout(Some(initial_slice)).is_err()
        || stream.write_all(line.as_bytes()).is_err()
    {
        return SubscribeOutcome::Unavailable;
    }
    let Ok(read_stream) = stream.try_clone() else {
        return SubscribeOutcome::Unavailable;
    };
    let mut reader = BufReader::new(read_stream);
    let mut saw_frame = false;
    let mut last_read_timeout = Some(initial_slice);
    loop {
        if let Some(rx) = cancel_rx {
            match rx.try_recv() {
                Ok(()) | Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    return SubscribeOutcome::Stopped;
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => {}
            }
        }
        let now = std::time::Instant::now();
        if now >= deadline {
            return SubscribeOutcome::TimedOut;
        }
        if now >= next_progress {
            on_progress(now.duration_since(started).as_secs());
            next_progress = now + Duration::from_secs(15);
        }
        let remaining = deadline.duration_since(now);
        let slice = remaining.min(max_slice).max(Duration::from_millis(1));
        if !reader.buffer().contains(&b'\n') && last_read_timeout != Some(slice) {
            match reader.get_ref().set_read_timeout(Some(slice)) {
                Ok(()) => last_read_timeout = Some(slice),
                // macOS XNU rejects `SO_RCVTIMEO` with `EINVAL` once the peer closes an `AF_UNIX`
                // socket even while unread frames remain in the kernel receive buffer; continue
                // draining until `read_until` observes EOF (protected by `initial_slice` above).
                Err(err) if err.kind() == ErrorKind::InvalidInput => {}
                Err(_) => return SubscribeOutcome::Disconnected,
            }
        }
        let mut buf = Vec::new();
        match reader.read_until(b'\n', &mut buf) {
            Ok(0) => {
                return if saw_frame {
                    SubscribeOutcome::Disconnected
                } else {
                    SubscribeOutcome::Unavailable
                };
            }
            Ok(_) => {
                let Some((&PUSH_FRAME, rest)) = buf.split_first() else {
                    return if saw_frame {
                        SubscribeOutcome::Disconnected
                    } else {
                        SubscribeOutcome::Unavailable
                    };
                };
                let Ok(text) = std::str::from_utf8(rest) else {
                    return SubscribeOutcome::Disconnected;
                };
                let Ok(frame) = serde_json::from_str::<PushFrame>(text.trim()) else {
                    return if saw_frame {
                        SubscribeOutcome::Disconnected
                    } else {
                        SubscribeOutcome::Unavailable
                    };
                };
                saw_frame = true;
                if !on_frame(frame) {
                    return SubscribeOutcome::Stopped;
                }
            }
            Err(err) if matches!(err.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {
                continue;
            }
            Err(err) if err.kind() == ErrorKind::Interrupted => continue,
            Err(_) => {
                return if saw_frame {
                    SubscribeOutcome::Disconnected
                } else {
                    SubscribeOutcome::Unavailable
                };
            }
        }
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
    pub fn spawn(
        self,
        on_event: impl FnMut(ShelfNotifyEvent) + Send + 'static,
    ) -> std::io::Result<IpcThread> {
        self.spawn_inner(on_event, None, EventBroadcaster::default())
    }

    /// Starts the listener like [`Self::spawn`] and also spawns a dedicated query thread for
    /// [`SocketQuery`] requests.
    pub fn spawn_with_queries(
        self,
        on_event: impl FnMut(ShelfNotifyEvent) + Send + 'static,
        on_query: impl FnMut(SocketQuery) -> SocketReply + Send + 'static,
    ) -> std::io::Result<IpcThread> {
        self.spawn_inner(
            on_event,
            Some(Box::new(on_query)),
            EventBroadcaster::default(),
        )
    }

    /// Starts the listener with query RPC and an explicit [`EventBroadcaster`] for push
    /// subscribers in the dedicated [`MAX_SUBSCRIBERS`] pool.
    pub fn spawn_with_broadcaster(
        self,
        on_event: impl FnMut(ShelfNotifyEvent) + Send + 'static,
        on_query: impl FnMut(SocketQuery) -> SocketReply + Send + 'static,
        broadcaster: EventBroadcaster,
    ) -> std::io::Result<IpcThread> {
        self.spawn_inner(on_event, Some(Box::new(on_query)), broadcaster)
    }

    #[expect(
        clippy::disallowed_methods,
        reason = "home(process): IpcThread owns these threads and joins them on drop"
    )]
    fn spawn_inner(
        self,
        mut on_event: impl FnMut(ShelfNotifyEvent) + Send + 'static,
        on_query: Option<Box<dyn FnMut(SocketQuery) -> SocketReply + Send + 'static>>,
        broadcaster: EventBroadcaster,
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
        let serve_broadcaster = broadcaster.clone();
        let listener = std::thread::Builder::new()
            .name("shelf-ipc".to_owned())
            .spawn(move || {
                runtime.block_on(self.serve(events, queries, serve_broadcaster, stopped));
            })?;
        threads.insert(0, listener);
        Ok(IpcThread {
            stop: Some(stop),
            threads,
            broadcaster,
        })
    }

    async fn serve(
        self,
        events: mpsc::Sender<ShelfNotifyEvent>,
        queries: Option<std_mpsc::SyncSender<QueryRequest>>,
        broadcaster: EventBroadcaster,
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
        let mut subscribers = JoinSet::new();
        let sub_active = Arc::new(AtomicUsize::new(0));
        let (sub_tx, mut sub_rx) =
            mpsc::channel::<(tokio::net::UnixStream, SubscribeRequest)>(MAX_SUBSCRIBERS);
        loop {
            tokio::select! {
                _ = &mut stopped => return,
                Some(_) = clients.join_next() => {}
                Some(_) = subscribers.join_next() => {}
                Some((stream, req)) = sub_rx.recv() => {
                    if try_acquire_sub_slot(&sub_active) {
                        let guard = SubSlotGuard {
                            counter: Arc::clone(&sub_active),
                            broadcaster: broadcaster.clone(),
                            sub_id: None,
                        };
                        let bc = broadcaster.clone();
                        subscribers.spawn(async move {
                            serve_subscriber(stream, req, bc, guard).await;
                        });
                    }
                }
                accepted = listener.accept(), if clients.len() < MAX_CLIENTS => match accepted {
                    Ok((client, _)) => {
                        if client.peer_cred().is_ok_and(|peer| peer.uid() == user) {
                            let events = events.clone();
                            let queries = queries.clone();
                            let sub_tx = sub_tx.clone();
                            clients.spawn(async move {
                                drop(timeout(
                                    CLIENT_DEADLINE,
                                    read_client(client, events, queries, sub_tx),
                                ).await);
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

/// Writes one `b'>'` + JSON + `'\n'` push frame with [`SUBSCRIBER_WRITE_TIMEOUT`].
async fn write_push_frame(to: &mut tokio::net::unix::WriteHalf<'_>, frame: &PushFrame) -> bool {
    let Ok(mut line) = serde_json::to_string(frame) else {
        return false;
    };
    line.push('\n');
    let mut payload = Vec::with_capacity(line.len() + 1);
    payload.push(PUSH_FRAME);
    payload.extend_from_slice(line.as_bytes());
    matches!(
        timeout(SUBSCRIBER_WRITE_TIMEOUT, to.write_all(&payload)).await,
        Ok(Ok(()))
    )
}

async fn serve_subscriber(
    mut client: tokio::net::UnixStream,
    req: SubscribeRequest,
    broadcaster: EventBroadcaster,
    mut guard: SubSlotGuard,
) {
    let (mut from, mut to) = client.split();
    if let Some(auth_rx) = broadcaster.check_subscribe_auth(req.agent.as_deref()) {
        match timeout(Duration::from_millis(500), auth_rx).await {
            Ok(Ok(Ok(()))) => {}
            _ => return,
        }
    }
    let now_ms = unix_now_ms();
    let (sub_id, mut rx, current_seq, boot_epoch, replayed, on_change) =
        match broadcaster.prepare_register(&req, now_ms) {
            RegisterPlan::Lagged {
                earliest_seq,
                boot_epoch,
            } => {
                let _ = write_push_frame(
                    &mut to,
                    &PushFrame::Lagged {
                        earliest_seq,
                        boot_epoch,
                    },
                )
                .await;
                return;
            }
            RegisterPlan::NeedDurable {
                boot_epoch,
                current_seq,
                rx,
                ..
            } => match timeout(Duration::from_millis(500), rx).await {
                Ok(Ok(ReplayResult::Events(events))) => {
                    match broadcaster.finish_register(&req, now_ms, events) {
                        FinishRegisterOutcome::Ready {
                            sub_id,
                            rx,
                            current_seq,
                            boot_epoch,
                            replayed,
                            on_change,
                        } => (sub_id, rx, current_seq, boot_epoch, replayed, on_change),
                        FinishRegisterOutcome::Lagged {
                            earliest_seq,
                            boot_epoch,
                        } => {
                            let _ = write_push_frame(
                                &mut to,
                                &PushFrame::Lagged {
                                    earliest_seq,
                                    boot_epoch,
                                },
                            )
                            .await;
                            return;
                        }
                    }
                }
                Ok(Ok(ReplayResult::Lagged { earliest_seq })) => {
                    let _ = write_push_frame(
                        &mut to,
                        &PushFrame::Lagged {
                            earliest_seq,
                            boot_epoch,
                        },
                    )
                    .await;
                    return;
                }
                _ => {
                    let _ = write_push_frame(
                        &mut to,
                        &PushFrame::Lagged {
                            earliest_seq: current_seq,
                            boot_epoch,
                        },
                    )
                    .await;
                    return;
                }
            },
            RegisterPlan::Ready {
                sub_id,
                rx,
                current_seq,
                boot_epoch,
                replayed,
                on_change,
            } => (sub_id, rx, current_seq, boot_epoch, replayed, on_change),
        };
    guard.sub_id = Some(sub_id);
    if let Some(cb) = on_change {
        cb();
    }
    if !write_push_frame(
        &mut to,
        &PushFrame::Ready {
            current_seq,
            boot_epoch,
        },
    )
    .await
    {
        return;
    }
    for event in replayed {
        if !write_push_frame(&mut to, &PushFrame::Item(event)).await {
            return;
        }
    }
    let mut eof_buf = [0u8; 16];
    loop {
        tokio::select! {
            frame = rx.recv() => match frame {
                Some(frame) => {
                    if !write_push_frame(&mut to, &frame).await {
                        return;
                    }
                }
                None => return,
            },
            read = from.read(&mut eof_buf) => match read {
                Ok(0) | Err(_) => return,
                Ok(_) => {}
            },
        }
    }
}

/// Takes one client's events, queries, or push subscription handshake.
async fn read_client(
    mut client: tokio::net::UnixStream,
    events: mpsc::Sender<ShelfNotifyEvent>,
    queries: Option<std_mpsc::SyncSender<QueryRequest>>,
    sub_tx: mpsc::Sender<(tokio::net::UnixStream, SubscribeRequest)>,
) {
    let mut first_line = Vec::new();
    {
        let mut reader = tokio::io::BufReader::new((&mut client).take(MAX_IPC_CONNECTION_BYTES));
        if !matches!(reader.read_until(b'\n', &mut first_line).await, Ok(n) if n > 0) {
            return;
        }
    }
    let Ok(first_str) = std::str::from_utf8(&first_line) else {
        return;
    };
    let trimmed = first_str.trim();
    if let Ok(env) = serde_json::from_str::<SubscribeEnvelope>(trimmed) {
        // Hand off out of the `CLIENT_DEADLINE` client task into the dedicated subscriber pool.
        drop(sub_tx.try_send((client, env.subscribe)));
        return;
    }
    let (from, mut to) = client.split();
    if !handle_line(trimmed, &events, &queries, &mut to).await {
        return;
    }
    let mut lines = tokio::io::BufReader::new(from.take(MAX_IPC_CONNECTION_BYTES)).lines();
    while let Ok(Some(line)) = lines.next_line().await {
        if !handle_line(line.trim(), &events, &queries, &mut to).await {
            return;
        }
    }
}

async fn handle_line(
    trimmed: &str,
    events: &mpsc::Sender<ShelfNotifyEvent>,
    queries: &Option<std_mpsc::SyncSender<QueryRequest>>,
    to: &mut tokio::net::unix::WriteHalf<'_>,
) -> bool {
    if let Ok(query) = serde_json::from_str::<SocketQuery>(trimmed) {
        let Some(tx) = queries else {
            // Event-only listener: ignore query lines so `query_listener` falls back cleanly.
            return true;
        };
        let (reply_tx, reply_rx) = oneshot::channel();
        match tx.try_send(QueryRequest {
            query,
            reply: reply_tx,
        }) {
            Ok(()) => match reply_rx.await {
                Ok(reply) => return write_reply(to, &reply).await,
                Err(_) => return false,
            },
            Err(TrySendError::Full(_)) => {
                let busy = SocketReply::Err {
                    message: "query queue full".to_owned(),
                    code: 1,
                };
                return write_reply(to, &busy).await;
            }
            Err(TrySendError::Disconnected(_)) => return false,
        }
    }
    if let Ok(event) = serde_json::from_str(trimmed) {
        return events.send(event).await.is_ok() && to.write_all(&[TAKEN]).await.is_ok();
    }
    true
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
    broadcaster: EventBroadcaster,
}

impl IpcThread {
    /// Returns a cloneable [`EventBroadcaster`] bound to this listener's subscriber pool.
    #[must_use]
    pub fn broadcaster(&self) -> EventBroadcaster {
        self.broadcaster.clone()
    }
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
    fn sense_updated_roundtrips_json_and_socket() {
        let json = serde_json::to_string(&ShelfNotifyEvent::SenseUpdated).unwrap();
        assert_eq!(json, r#"{"event":"sense_updated"}"#);
        let parsed: ShelfNotifyEvent = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed, ShelfNotifyEvent::SenseUpdated);
        assert_eq!(
            serde_json::to_string(&ShelfNotifyEvent::SyncUpdated).unwrap(),
            r#"{"event":"sync_updated"}"#
        );

        let dir = tempfile::tempdir().unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        let _thread = IpcListener::bind(dir.path())
            .unwrap()
            .spawn(move |event| tx.send(event).unwrap())
            .unwrap();
        assert!(notify_listener(dir.path(), &ShelfNotifyEvent::SenseUpdated));
        assert_eq!(
            rx.recv_timeout(Duration::from_secs(5)).unwrap(),
            ShelfNotifyEvent::SenseUpdated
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
            let _client = UnixStream::connect(socket_path(dir.path())).unwrap();
            assert!(bound[0].listener.accept().is_ok());
        }
    }

    #[test]
    fn a_listener_leaves_a_socket_that_is_no_longer_its_own() {
        let dir = tempfile::tempdir().unwrap();
        let first = IpcListener::bind(dir.path()).unwrap();
        fs::remove_file(socket_path(dir.path())).unwrap();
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
        let mut flood = UnixStream::connect(socket_path(dir.path())).unwrap();
        flood
            .set_write_timeout(Some(Duration::from_millis(200)))
            .unwrap();
        drop(flood.write_all(&vec![b'x'; 1024 * 1024]));

        for _ in 0..5 {
            assert!(notify_listener(dir.path(), &ShelfNotifyEvent::SyncUpdated));
            let event = rx.recv_timeout(Duration::from_millis(300)).unwrap();
            assert_eq!(event, ShelfNotifyEvent::SyncUpdated);
        }

        drop(thread);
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
                    SocketQuery::Find {
                        text,
                        limit,
                        cursor,
                        agent,
                        all_history,
                    } => SocketReply::Ok {
                        payload_json: serde_json::json!({
                            "op": "find",
                            "text": text,
                            "limit": limit,
                            "cursor": cursor,
                            "agent": agent,
                            "all_history": all_history,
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

        let find = query_listener(
            dir.path(),
            &SocketQuery::Find {
                text: "from:me hello".to_owned(),
                limit: 10,
                cursor: Some("off:20".to_owned()),
                agent: Some("codex".to_owned()),
                all_history: true,
            },
        )
        .unwrap();
        if let SocketReply::Ok { payload_json } = find {
            let v: serde_json::Value = serde_json::from_str(&payload_json).unwrap();
            assert_eq!(v["op"], "find");
            assert_eq!(v["text"], "from:me hello");
            assert_eq!(v["cursor"], "off:20");
            assert_eq!(v["all_history"], true);
        } else {
            panic!("expected Ok reply for Find");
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
        let _thread = IpcListener::bind(dir.path())
            .unwrap()
            .spawn_with_queries(
                |_| {},
                |query| match query {
                    SocketQuery::Put {
                        reps,
                        title,
                        save,
                        copy,
                        agent,
                        ..
                    } => SocketReply::Ok {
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
                    SocketQuery::Copy {
                        target,
                        plain_only,
                        agent,
                        max_bytes,
                    } => {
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

    #[test]
    fn push_subscriber_receives_ready_replay_live_and_lagged_frames() {
        let dir = tempfile::tempdir().unwrap();
        let bc = EventBroadcaster::new(77, 0);
        let thread = IpcListener::bind(dir.path())
            .unwrap()
            .spawn_with_broadcaster(
                |_| {},
                |_| SocketReply::Err {
                    message: "unused".into(),
                    code: 1,
                },
                bc.clone(),
            )
            .unwrap();

        for seq in 1..=3 {
            bc.broadcast(PushEvent {
                seq,
                boot_epoch: 77,
                event_id: format!("ev-{seq}"),
                kind: "stored".to_owned(),
                item_id: None,
                source: Some("cli".to_owned()),
                device: Some("local:test".to_owned()),
                actor_name: None,
                app_name: Some("cli".to_owned()),
                detail: None,
                at_ms: 1000 + seq as u64,
            });
        }

        // Replay from after_seq=1 delivers Ready + seq 2 + seq 3.
        let mut frames = Vec::new();
        let outcome = subscribe_events(
            dir.path(),
            &SubscribeRequest {
                after_seq: Some(1),
                boot_epoch: Some(77),
                agent: Some("Codex".to_owned()),
                label: Some("claimed".to_owned()),
                ..Default::default()
            },
            Duration::from_secs(2),
            |frame| {
                frames.push(frame);
                frames.len() < 3
            },
        );
        assert_eq!(outcome, SubscribeOutcome::Stopped);
        assert_eq!(
            frames[0],
            PushFrame::Ready {
                current_seq: 3,
                boot_epoch: 77
            }
        );
        assert!(matches!(&frames[1], PushFrame::Item(e) if e.seq == 2));
        assert!(matches!(&frames[2], PushFrame::Item(e) if e.seq == 3));

        // Boot epoch mismatch returns Lagged without advancing cursor.
        let mut lagged = Vec::new();
        let lag_out = subscribe_events(
            dir.path(),
            &SubscribeRequest {
                after_seq: Some(2),
                boot_epoch: Some(999),
                ..Default::default()
            },
            Duration::from_secs(1),
            |frame| {
                lagged.push(frame);
                false
            },
        );
        assert_eq!(lag_out, SubscribeOutcome::Stopped);
        assert!(matches!(
            lagged.first(),
            Some(PushFrame::Lagged {
                earliest_seq: 1,
                boot_epoch: 77
            })
        ));

        // Live push wakes subscriber quickly and tracks active_waiters until disconnect.
        let dir_path = dir.path().to_path_buf();
        let (ready_tx, ready_rx) = std::sync::mpsc::channel();
        #[expect(
            clippy::disallowed_methods,
            reason = "home(process): test joins subscriber thread before returning"
        )]
        let sub_thread = std::thread::spawn(move || {
            let mut got = None;
            let out = subscribe_events(
                &dir_path,
                &SubscribeRequest {
                    agent: Some("Claude".to_owned()),
                    ..Default::default()
                },
                Duration::from_secs(2),
                |frame| match frame {
                    PushFrame::Ready { .. } => {
                        ready_tx.send(()).unwrap();
                        true
                    }
                    PushFrame::Item(ev) => {
                        got = Some(ev);
                        false
                    }
                    PushFrame::Lagged { .. } => false,
                },
            );
            (out, got)
        });
        ready_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        assert_eq!(bc.active_waiters().len(), 1);
        assert_eq!(bc.active_waiters()[0].agent.as_deref(), Some("Claude"));

        #[expect(
            clippy::disallowed_methods,
            reason = "home(time): test measures live push wake latency"
        )]
        let sent_at = std::time::Instant::now();
        bc.broadcast(PushEvent {
            seq: 4,
            boot_epoch: 77,
            event_id: "ev-4".to_owned(),
            kind: "trigger".to_owned(),
            item_id: None,
            source: Some("popclip".to_owned()),
            device: Some("local:test".to_owned()),
            actor_name: None,
            app_name: Some("popclip".to_owned()),
            detail: Some("note".to_owned()),
            at_ms: 2000,
        });
        let (out, got) = sub_thread.join().unwrap();
        let wake_ms = sent_at.elapsed().as_millis();
        assert_eq!(out, SubscribeOutcome::Stopped);
        assert_eq!(got.unwrap().seq, 4);
        assert!(wake_ms < 50, "push wake took {wake_ms} ms");

        // Waiter clears promptly on disconnect.
        let mut cleared = false;
        for _ in 0..50 {
            if bc.active_waiters().is_empty() {
                cleared = true;
                break;
            }
            let (_tx, rx) = std::sync::mpsc::channel::<()>();
            if rx.recv_timeout(Duration::from_millis(10)).is_ok() {}
        }
        assert!(cleared, "active_waiters must clear after disconnect");
        drop(thread);
    }

    #[test]
    fn stalled_subscriber_drops_without_blocking_broadcast_or_other_subscribers() {
        let dir = tempfile::tempdir().unwrap();
        let bc = EventBroadcaster::new(5, 0);
        let thread = IpcListener::bind(dir.path())
            .unwrap()
            .spawn_with_broadcaster(
                |_| {},
                |_| SocketReply::Err {
                    message: "unused".into(),
                    code: 1,
                },
                bc.clone(),
            )
            .unwrap();

        // Connect a stalled subscriber that sends {"subscribe":{}} and never reads.
        let mut stalled = UnixStream::connect(socket_path(dir.path())).unwrap();
        stalled.write_all(b"{\"subscribe\":{}}\n").unwrap();
        let mut registered = false;
        for _ in 0..50 {
            if bc.subscriber_count() == 1 {
                registered = true;
                break;
            }
            let (_tx, rx) = std::sync::mpsc::channel::<()>();
            if rx.recv_timeout(Duration::from_millis(5)).is_ok() {}
        }
        assert!(registered);

        // Connect a healthy subscriber.
        let dir_path = dir.path().to_path_buf();
        let (ready_tx, ready_rx) = std::sync::mpsc::channel();
        #[expect(
            clippy::disallowed_methods,
            reason = "home(process): test joins healthy subscriber thread"
        )]
        let healthy = std::thread::spawn(move || {
            let mut seen = Vec::new();
            let out = subscribe_events(
                &dir_path,
                &SubscribeRequest::default(),
                Duration::from_secs(2),
                |frame| match frame {
                    PushFrame::Ready { .. } => {
                        ready_tx.send(()).unwrap();
                        true
                    }
                    PushFrame::Item(ev) => {
                        seen.push(ev.seq);
                        seen.len() < 10
                    }
                    PushFrame::Lagged { .. } => false,
                },
            );
            (out, seen)
        });
        ready_rx.recv_timeout(Duration::from_secs(2)).unwrap();

        // Broadcast 100 events quickly — broadcast itself must stay sub-millisecond.
        #[expect(
            clippy::disallowed_methods,
            reason = "home(time): test verifies broadcast is non-blocking"
        )]
        let start = std::time::Instant::now();
        for seq in 1..=100 {
            bc.broadcast(PushEvent {
                seq,
                boot_epoch: 5,
                event_id: format!("ev-{seq}"),
                kind: "stored".to_owned(),
                item_id: None,
                source: Some("test".to_owned()),
                device: None,
                actor_name: None,
                app_name: Some("test".to_owned()),
                detail: None,
                at_ms: seq as u64,
            });
        }
        assert!(
            start.elapsed() < Duration::from_millis(25),
            "broadcast stalled: {:?}",
            start.elapsed()
        );
        let (out, seen) = healthy.join().unwrap();
        assert_eq!(out, SubscribeOutcome::Stopped);
        assert_eq!(seen.len(), 10);

        // Stalled subscriber is dropped by full channel or 50 ms write timeout.
        drop(stalled);
        drop(thread);
    }

    #[test]
    fn subscribe_drains_buffered_frames_after_peer_closes_socket() {
        let dir = tempfile::tempdir().unwrap();
        let listener = UnixListener::bind(socket_path(dir.path())).unwrap();
        let (ready_tx, ready_rx) = std::sync::mpsc::channel();
        let (closed_tx, closed_rx) = std::sync::mpsc::channel();

        #[expect(
            clippy::disallowed_methods,
            reason = "home(process): test joins peer-close mock server thread"
        )]
        let server = std::thread::spawn(move || {
            let (mut conn, _) = listener.accept().unwrap();
            let mut sub_line = String::new();
            BufReader::new(conn.try_clone().unwrap())
                .read_line(&mut sub_line)
                .unwrap();
            let ready = serde_json::to_string(&PushFrame::Ready {
                current_seq: 0,
                boot_epoch: 1,
            })
            .unwrap();
            conn.write_all(format!(">{ready}\n").as_bytes()).unwrap();
            ready_rx.recv_timeout(Duration::from_secs(2)).unwrap();

            // Write 5 frames then close the server socket immediately while the client's
            // BufReader is empty; on macOS XNU this triggers `EINVAL` from `SO_RCVTIMEO`
            // even while unread frames sit in the kernel receive buffer.
            for seq in 1..=5 {
                let frame = serde_json::to_string(&PushFrame::Item(PushEvent {
                    seq,
                    boot_epoch: 1,
                    event_id: format!("ev-{seq}"),
                    kind: "stored".to_owned(),
                    item_id: None,
                    source: Some("test".to_owned()),
                    device: None,
                    actor_name: None,
                    app_name: Some("test".to_owned()),
                    detail: None,
                    at_ms: seq as u64,
                }))
                .unwrap();
                conn.write_all(format!(">{frame}\n").as_bytes()).unwrap();
            }
            drop(conn);
            closed_tx.send(()).unwrap();
        });

        let mut seen = Vec::new();
        let out = subscribe_events(
            dir.path(),
            &SubscribeRequest::default(),
            Duration::from_secs(2),
            |frame| match frame {
                PushFrame::Ready { .. } => {
                    ready_tx.send(()).unwrap();
                    closed_rx.recv_timeout(Duration::from_secs(2)).unwrap();
                    true
                }
                PushFrame::Item(ev) => {
                    seen.push(ev.seq);
                    true
                }
                PushFrame::Lagged { .. } => false,
            },
        );
        server.join().unwrap();
        assert_eq!(out, SubscribeOutcome::Disconnected);
        assert_eq!(seen, vec![1, 2, 3, 4, 5]);
    }

    #[test]
    fn replay_ring_overflow_emits_lagged_without_advancing_cursor() {
        let dir = tempfile::tempdir().unwrap();
        let bc = EventBroadcaster::new(9, 0);
        let thread = IpcListener::bind(dir.path())
            .unwrap()
            .spawn_with_broadcaster(
                |_| {},
                |_| SocketReply::Err {
                    message: "unused".into(),
                    code: 1,
                },
                bc.clone(),
            )
            .unwrap();
        for seq in 1..=(REPLAY_CAPACITY as i64 + 20) {
            bc.broadcast(PushEvent {
                seq,
                boot_epoch: 9,
                event_id: format!("ev-{seq}"),
                kind: "stored".to_owned(),
                item_id: None,
                source: None,
                device: None,
                actor_name: None,
                app_name: None,
                detail: None,
                at_ms: seq as u64,
            });
        }
        let mut got = None;
        let out = subscribe_events(
            dir.path(),
            &SubscribeRequest {
                after_seq: Some(1),
                boot_epoch: Some(9),
                ..Default::default()
            },
            Duration::from_secs(1),
            |frame| {
                got = Some(frame);
                false
            },
        );
        assert_eq!(out, SubscribeOutcome::Stopped);
        assert_eq!(
            got,
            Some(PushFrame::Lagged {
                earliest_seq: 21,
                boot_epoch: 9,
            })
        );
        drop(thread);
    }

    #[test]
    fn active_waiters_and_callbacks_exclude_internal_subscribers() {
        let dir = tempfile::tempdir().unwrap();
        let bc = EventBroadcaster::new(11, 0);
        let changes = Arc::new(AtomicUsize::new(0));
        let changes_cb = Arc::clone(&changes);
        bc.set_on_waiter_change(move || {
            changes_cb.fetch_add(1, Ordering::Relaxed);
        });
        let thread = IpcListener::bind(dir.path())
            .unwrap()
            .spawn_with_broadcaster(
                |_| {},
                |_| SocketReply::Err {
                    message: "unused".into(),
                    code: 1,
                },
                bc.clone(),
            )
            .unwrap();

        let (ready_tx, ready_rx) = std::sync::mpsc::channel();
        let (stop_tx, stop_rx) = std::sync::mpsc::channel();
        let dir_path = dir.path().to_path_buf();
        #[expect(
            clippy::disallowed_methods,
            reason = "home(process): test joins internal subscriber thread"
        )]
        let sub_thread = std::thread::spawn(move || {
            subscribe_events_cancellable(
                &dir_path,
                &SubscribeRequest {
                    agent: Some("inbox-bridge".to_owned()),
                    internal: true,
                    ..Default::default()
                },
                Duration::from_secs(2),
                Some(&stop_rx),
                |_| {},
                |frame| {
                    if matches!(frame, PushFrame::Ready { .. }) {
                        ready_tx.send(()).unwrap();
                    }
                    true
                },
            )
        });
        ready_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        assert_eq!(bc.subscriber_count(), 1);
        assert!(bc.active_waiters().is_empty());
        assert_eq!(changes.load(Ordering::Relaxed), 0);

        stop_tx.send(()).unwrap();
        assert_eq!(sub_thread.join().unwrap(), SubscribeOutcome::Stopped);
        let mut drained = false;
        for _ in 0..50 {
            if bc.subscriber_count() == 0 {
                drained = true;
                break;
            }
            let (_tx, rx) = std::sync::mpsc::channel::<()>();
            if rx.recv_timeout(Duration::from_millis(10)).is_ok() {}
        }
        assert!(drained);
        assert_eq!(changes.load(Ordering::Relaxed), 0);
        drop(thread);
    }
}
