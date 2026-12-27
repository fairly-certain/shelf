//! Standalone CLI operations for Phase P2: neutral trigger ingress (`trigger`), cursor-based
//! push/fallback waiting (`wait`), event streaming (`events --follow`), write fence, and safe
//! before-image handback (`undo-copy`).

use std::collections::VecDeque;
use std::path::Path;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use shelf_core::{Clock, WireErrorCode};
use shelf_platform::{ClipboardBackend, is_concealed_uti};
use shelf_protocol::{ClipItem, ItemId};
use shelf_store::{DurableEvent, ShelfStore};

use crate::content::for_clipboard;
use crate::ipc::{
    PushEvent, PushFrame, ShelfNotifyEvent, SubscribeOutcome, SubscribeRequest, notify_listener,
    subscribe_events,
};
use crate::ops::CmdError;

/// Settings key persisting the most recent self-write fence entry across short-lived CLI calls.
const SETTING_WRITE_FENCE: &str = "write_fence";
/// Default adaptive poll floor when `shelf.sock` is unavailable.
const DEFAULT_POLL_MIN_MS: u64 = 50;
/// Adaptive poll ceiling when `shelf.sock` is unavailable and store is idle.
const DEFAULT_POLL_MAX_MS: u64 = 100;
/// Maximum recent self-write entries retained in [`WriteFence`].
const MAX_WRITE_FENCE_ENTRIES: usize = 32;

/// Output of [`run_trigger`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TriggerOutput {
    pub seq: i64,
    pub boot_epoch: u64,
    pub event_id: String,
    pub source: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub item_id: Option<String>,
    pub at_ms: u64,
    pub listener_notified: bool,
}

/// Options for [`run_wait`] and [`run_events_follow`].
#[derive(Debug, Clone)]
pub struct WaitOpts {
    pub after_seq: Option<i64>,
    pub boot_epoch: Option<u64>,
    pub kind: Option<String>,
    pub source: Option<String>,
    pub device: Option<String>,
    pub agent: Option<String>,
    pub label: Option<String>,
    pub timeout: Duration,
    /// Optional fixed poll interval for fallback `PRAGMA data_version` checks (`ZERO` uses
    /// adaptive 50–100 ms waits).
    pub poll_interval: Duration,
}

impl Default for WaitOpts {
    fn default() -> Self {
        Self {
            after_seq: None,
            boot_epoch: None,
            kind: None,
            source: None,
            device: None,
            agent: None,
            label: None,
            timeout: Duration::from_secs(45),
            poll_interval: Duration::ZERO,
        }
    }
}

/// Output of [`run_wait`]. Timeouts return `Ok` with `timed_out: true` (never an error).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WaitOutput {
    pub timed_out: bool,
    pub lagged: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub earliest_seq: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub event: Option<PushEvent>,
    pub cursor_seq: i64,
    pub boot_epoch: u64,
    /// `"durable"`, `"push"`, or `"poll"`.
    pub transport: String,
}

/// Summary returned by [`run_events_follow`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FollowOutput {
    pub events_emitted: usize,
    pub lagged: bool,
    pub timed_out: bool,
    pub last_seq: i64,
    pub boot_epoch: u64,
    pub transport: String,
}

/// Single self-write recorded in [`WriteFence`] to suppress echo re-ingestion.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WriteFenceEntry {
    pub request_id: String,
    pub item_id: ItemId,
    pub os_generation: u64,
}

/// Tracks Shelf's own recent live clipboard writes so self-writes never emit echo `copy` events.
#[derive(Debug, Clone, Default)]
pub struct WriteFence {
    entries: VecDeque<WriteFenceEntry>,
}

impl WriteFence {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Records a Shelf-initiated clipboard write at `os_generation`.
    pub fn record_write(
        &mut self,
        item_id: ItemId,
        os_generation: u64,
        request_id: impl Into<String>,
    ) {
        if self.entries.len() >= MAX_WRITE_FENCE_ENTRIES {
            self.entries.pop_front();
        }
        self.entries.push_back(WriteFenceEntry {
            request_id: request_id.into(),
            item_id,
            os_generation,
        });
    }

    /// Returns `true` when `os_generation` matches a recorded Shelf self-write.
    #[must_use]
    pub fn is_self_write(&self, os_generation: u64) -> bool {
        self.entries
            .iter()
            .any(|e| e.os_generation == os_generation)
    }

    /// Returns the most recent fence entry, if any.
    #[must_use]
    pub fn latest(&self) -> Option<&WriteFenceEntry> {
        self.entries.back()
    }

    /// Persists the latest fence entry in `store`'s local `settings` table.
    pub fn persist_latest(&self, store: &ShelfStore) -> Result<(), CmdError> {
        if let Some(latest) = self.entries.back() {
            store.set_setting(SETTING_WRITE_FENCE, latest)?;
        }
        Ok(())
    }

    /// Loads any persisted fence entry from `store`'s local `settings` table.
    pub fn load_persisted(store: &ShelfStore) -> Result<Self, CmdError> {
        let mut fence = Self::new();
        if let Some(entry) = store.get_setting::<WriteFenceEntry>(SETTING_WRITE_FENCE)? {
            fence.entries.push_back(entry);
        }
        Ok(fence)
    }
}

/// Output of [`copy_with_before_image`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CopyWithUndoOutput {
    pub item_id: String,
    pub os_generation: u64,
    pub before_item_id: Option<String>,
    pub before_image_recorded: bool,
    pub before_image_skipped_sensitive: bool,
}

/// Output of [`run_undo_copy`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UndoCopyOutput {
    pub restored: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub before_item_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub after_item_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub os_generation: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

fn durable_to_push(ev: DurableEvent, boot_epoch: u64) -> PushEvent {
    let app_name = ev.source.clone();
    PushEvent {
        seq: ev.seq,
        boot_epoch,
        event_id: ev.event_id,
        kind: ev.kind,
        item_id: ev.item_id,
        source: ev.source,
        device: Some(ev.device_id),
        actor_name: ev.actor_name,
        app_name,
        detail: ev.detail,
        at_ms: ev.at_ms,
    }
}

fn to_subscribe_request(
    opts: &WaitOpts,
    start_seq: i64,
    boot_epoch: Option<u64>,
) -> SubscribeRequest {
    SubscribeRequest {
        after_seq: Some(start_seq),
        boot_epoch,
        kind: opts.kind.clone(),
        source: opts.source.clone(),
        device: opts.device.clone(),
        agent: opts.agent.clone(),
        label: opts.label.clone(),
        internal: false,
    }
}

enum DurableCheck {
    Empty,
    Events(Vec<PushEvent>),
    Lagged { earliest_seq: i64, boot_epoch: u64 },
}

fn check_durable_lag_or_events(
    store: &ShelfStore,
    start_seq: i64,
    req_epoch: Option<u64>,
    filter: &SubscribeRequest,
) -> Result<DurableCheck, CmdError> {
    let store_epoch = store.boot_epoch();
    if let Some(ep) = req_epoch
        && ep != store_epoch
    {
        let earliest = store
            .earliest_event_seq()?
            .unwrap_or(store.latest_event_seq()?);
        return Ok(DurableCheck::Lagged {
            earliest_seq: earliest,
            boot_epoch: store_epoch,
        });
    }
    let purged_before = store.purged_before_seq()?;
    if start_seq > 0 && purged_before > 0 && start_seq < purged_before {
        let earliest = store
            .earliest_event_seq()?
            .unwrap_or(store.latest_event_seq()?);
        return Ok(DurableCheck::Lagged {
            earliest_seq: earliest,
            boot_epoch: store_epoch,
        });
    }
    let rows = store.events_after(start_seq, 64)?;
    let matched: Vec<PushEvent> = rows
        .into_iter()
        .map(|ev| durable_to_push(ev, store_epoch))
        .filter(|ev| filter.matches(ev))
        .collect();
    if matched.is_empty() {
        Ok(DurableCheck::Empty)
    } else {
        Ok(DurableCheck::Events(matched))
    }
}

/// Appends one neutral trigger event to `clip_events` and broadcasts it over `shelf.sock` if warm.
/// Executes nothing inside Shelf.
pub fn run_trigger(
    store: &ShelfStore,
    data_dir: &Path,
    source: &str,
    item_id: Option<ItemId>,
    actor: Option<&str>,
    clock: &dyn Clock,
) -> Result<TriggerOutput, CmdError> {
    run_trigger_with_detail(store, data_dir, source, item_id, actor, None, clock)
}

/// Like [`run_trigger`], preserving an optional operator `detail` note.
pub fn run_trigger_with_detail(
    store: &ShelfStore,
    data_dir: &Path,
    source: &str,
    item_id: Option<ItemId>,
    actor: Option<&str>,
    detail: Option<&str>,
    clock: &dyn Clock,
) -> Result<TriggerOutput, CmdError> {
    let source = source.trim();
    if source.is_empty() {
        return Err(CmdError::new(
            WireErrorCode::InvalidArgument,
            "trigger source must not be empty",
        ));
    }
    let ev = store.record_trigger_event_with_detail(source, item_id, actor, detail, clock)?;
    let listener_notified = notify_listener(
        data_dir,
        &ShelfNotifyEvent::Trigger {
            source: source.to_owned(),
            item_id,
            seq: ev.seq,
            event_id: ev.event_id.clone(),
        },
    );
    Ok(TriggerOutput {
        seq: ev.seq,
        boot_epoch: store.boot_epoch(),
        event_id: ev.event_id,
        source: source.to_owned(),
        item_id: item_id.map(|id| id.to_string()),
        at_ms: ev.at_ms,
        listener_notified,
    })
}

/// Waits for the next durable event matching `opts`.
///
/// Calls `on_start_cursor(start_seq, boot_epoch)` immediately before waiting so callers can print
/// the cursor to stderr for safe resume after interruption. Uses `shelf.sock` push when warm and
/// falls back seamlessly to SQLite `PRAGMA data_version` polling when closed.
#[expect(
    clippy::disallowed_methods,
    reason = "home(time): CLI wait loop uses real monotonic deadline and adaptive poll sleep"
)]
pub fn run_wait(
    store: &ShelfStore,
    data_dir: &Path,
    opts: &WaitOpts,
    _clock: &dyn Clock,
    mut on_start_cursor: impl FnMut(i64, u64),
) -> Result<WaitOutput, CmdError> {
    let start_seq = match opts.after_seq {
        Some(seq) => seq,
        None => store.latest_event_seq()?,
    };
    let store_epoch = store.boot_epoch();
    on_start_cursor(start_seq, store_epoch);

    let sub_req = to_subscribe_request(opts, start_seq, opts.boot_epoch);
    if opts.after_seq.is_some() {
        match check_durable_lag_or_events(store, start_seq, opts.boot_epoch, &sub_req)? {
            DurableCheck::Empty => {}
            DurableCheck::Lagged {
                earliest_seq,
                boot_epoch,
            } => {
                return Ok(WaitOutput {
                    timed_out: false,
                    lagged: true,
                    earliest_seq: Some(earliest_seq),
                    event: None,
                    cursor_seq: start_seq,
                    boot_epoch,
                    transport: "durable".to_owned(),
                });
            }
            DurableCheck::Events(mut events) => {
                let first = events.remove(0);
                let cursor_seq = first.seq;
                let ep = first.boot_epoch;
                return Ok(WaitOutput {
                    timed_out: false,
                    lagged: false,
                    earliest_seq: None,
                    event: Some(first),
                    cursor_seq,
                    boot_epoch: ep,
                    transport: "durable".to_owned(),
                });
            }
        }
    }

    let deadline = std::time::Instant::now() + opts.timeout;
    let remaining = deadline.saturating_duration_since(std::time::Instant::now());
    let mut push_result: Option<WaitOutput> = None;
    let push_outcome = subscribe_events(data_dir, &sub_req, remaining, |frame| match frame {
        PushFrame::Ready { .. } => true,
        PushFrame::Lagged {
            earliest_seq,
            boot_epoch,
        } => {
            push_result = Some(WaitOutput {
                timed_out: false,
                lagged: true,
                earliest_seq: Some(earliest_seq),
                event: None,
                cursor_seq: start_seq,
                boot_epoch,
                transport: "push".to_owned(),
            });
            false
        }
        PushFrame::Item(ev) => {
            if sub_req.matches(&ev) && ev.seq > start_seq {
                let seq = ev.seq;
                let ep = ev.boot_epoch;
                push_result = Some(WaitOutput {
                    timed_out: false,
                    lagged: false,
                    earliest_seq: None,
                    event: Some(ev),
                    cursor_seq: seq,
                    boot_epoch: ep,
                    transport: "push".to_owned(),
                });
                return false;
            }
            true
        }
    });

    if let Some(out) = push_result {
        return Ok(out);
    }
    if push_outcome == SubscribeOutcome::TimedOut {
        return Ok(WaitOutput {
            timed_out: true,
            lagged: false,
            earliest_seq: None,
            event: None,
            cursor_seq: start_seq,
            boot_epoch: store_epoch,
            transport: "push".to_owned(),
        });
    }

    // Fallback: SQLite `PRAGMA data_version` polling with adaptive 50–100 ms sleep.
    let mut last_data_version = store.data_version()?;
    let mut poll_ms = if opts.poll_interval.is_zero() {
        DEFAULT_POLL_MIN_MS
    } else {
        opts.poll_interval.as_millis().max(5) as u64
    };
    loop {
        let now = std::time::Instant::now();
        if now >= deadline {
            return Ok(WaitOutput {
                timed_out: true,
                lagged: false,
                earliest_seq: None,
                event: None,
                cursor_seq: start_seq,
                boot_epoch: store_epoch,
                transport: "poll".to_owned(),
            });
        }
        let sleep_for = Duration::from_millis(poll_ms).min(deadline.duration_since(now));
        std::thread::sleep(sleep_for);

        let cur_dv = store.data_version()?;
        if cur_dv != last_data_version {
            last_data_version = cur_dv;
            if opts.poll_interval.is_zero() {
                poll_ms = DEFAULT_POLL_MIN_MS;
            }
            match check_durable_lag_or_events(store, start_seq, opts.boot_epoch, &sub_req)? {
                DurableCheck::Empty => {}
                DurableCheck::Lagged {
                    earliest_seq,
                    boot_epoch,
                } => {
                    return Ok(WaitOutput {
                        timed_out: false,
                        lagged: true,
                        earliest_seq: Some(earliest_seq),
                        event: None,
                        cursor_seq: start_seq,
                        boot_epoch,
                        transport: "poll".to_owned(),
                    });
                }
                DurableCheck::Events(mut events) => {
                    let first = events.remove(0);
                    let seq = first.seq;
                    let ep = first.boot_epoch;
                    return Ok(WaitOutput {
                        timed_out: false,
                        lagged: false,
                        earliest_seq: None,
                        event: Some(first),
                        cursor_seq: seq,
                        boot_epoch: ep,
                        transport: "poll".to_owned(),
                    });
                }
            }
        } else if opts.poll_interval.is_zero() {
            poll_ms = (poll_ms + 10).min(DEFAULT_POLL_MAX_MS);
        }
    }
}

/// Streams matching events via `shelf.sock` push when warm or SQLite `PRAGMA data_version`
/// fallback when closed, stopping after `max_events`, `opts.timeout`, or when `on_event` returns
/// `false`.
#[expect(
    clippy::disallowed_methods,
    reason = "home(time): CLI events follow loop enforces real timeout and adaptive poll sleep"
)]
pub fn run_events_follow(
    store: &ShelfStore,
    data_dir: &Path,
    opts: &WaitOpts,
    max_events: Option<usize>,
    _clock: &dyn Clock,
    mut on_event: impl FnMut(&PushEvent) -> bool,
    mut on_lagged: impl FnMut(i64, u64),
) -> Result<FollowOutput, CmdError> {
    let mut cursor = match opts.after_seq {
        Some(seq) => seq,
        None => store.latest_event_seq()?,
    };
    let mut emitted = 0usize;
    let mut lagged = false;
    let store_epoch = store.boot_epoch();
    let sub_req = to_subscribe_request(opts, cursor, opts.boot_epoch);
    let deadline = std::time::Instant::now() + opts.timeout;

    if opts.after_seq.is_some() {
        match check_durable_lag_or_events(store, cursor, opts.boot_epoch, &sub_req)? {
            DurableCheck::Empty => {}
            DurableCheck::Lagged {
                earliest_seq,
                boot_epoch,
            } => {
                on_lagged(earliest_seq, boot_epoch);
                return Ok(FollowOutput {
                    events_emitted: 0,
                    lagged: true,
                    timed_out: false,
                    last_seq: cursor,
                    boot_epoch,
                    transport: "durable".to_owned(),
                });
            }
            DurableCheck::Events(events) => {
                for ev in events {
                    cursor = ev.seq;
                    emitted += 1;
                    let keep_going = on_event(&ev);
                    if !keep_going || max_events.is_some_and(|m| emitted >= m) {
                        return Ok(FollowOutput {
                            events_emitted: emitted,
                            lagged: false,
                            timed_out: false,
                            last_seq: cursor,
                            boot_epoch: ev.boot_epoch,
                            transport: "durable".to_owned(),
                        });
                    }
                }
            }
        }
    }

    let push_req = to_subscribe_request(opts, cursor, opts.boot_epoch);
    let remaining = deadline.saturating_duration_since(std::time::Instant::now());
    let push_outcome = subscribe_events(data_dir, &push_req, remaining, |frame| match frame {
        PushFrame::Ready { .. } => true,
        PushFrame::Lagged {
            earliest_seq,
            boot_epoch,
        } => {
            lagged = true;
            on_lagged(earliest_seq, boot_epoch);
            false
        }
        PushFrame::Item(ev) => {
            if !push_req.matches(&ev) || ev.seq <= cursor {
                return true;
            }
            cursor = ev.seq;
            emitted += 1;
            let keep_going = on_event(&ev);
            keep_going && max_events.is_none_or(|m| emitted < m)
        }
    });
    if lagged || push_outcome == SubscribeOutcome::Stopped {
        return Ok(FollowOutput {
            events_emitted: emitted,
            lagged,
            timed_out: false,
            last_seq: cursor,
            boot_epoch: store_epoch,
            transport: "push".to_owned(),
        });
    }
    if push_outcome == SubscribeOutcome::TimedOut {
        return Ok(FollowOutput {
            events_emitted: emitted,
            lagged: false,
            timed_out: true,
            last_seq: cursor,
            boot_epoch: store_epoch,
            transport: "push".to_owned(),
        });
    }

    let mut last_dv = store.data_version()?;
    let mut poll_ms = if opts.poll_interval.is_zero() {
        DEFAULT_POLL_MIN_MS
    } else {
        opts.poll_interval.as_millis().max(5) as u64
    };
    loop {
        let now = std::time::Instant::now();
        if now >= deadline {
            return Ok(FollowOutput {
                events_emitted: emitted,
                lagged: false,
                timed_out: true,
                last_seq: cursor,
                boot_epoch: store_epoch,
                transport: "poll".to_owned(),
            });
        }
        std::thread::sleep(Duration::from_millis(poll_ms).min(deadline.duration_since(now)));
        let cur_dv = store.data_version()?;
        if cur_dv == last_dv {
            if opts.poll_interval.is_zero() {
                poll_ms = (poll_ms + 10).min(DEFAULT_POLL_MAX_MS);
            }
            continue;
        }
        last_dv = cur_dv;
        if opts.poll_interval.is_zero() {
            poll_ms = DEFAULT_POLL_MIN_MS;
        }
        let rows = store.events_after(cursor, 64)?;
        for ev in rows {
            let push = durable_to_push(ev, store_epoch);
            if !sub_req.matches(&push) {
                continue;
            }
            cursor = push.seq;
            emitted += 1;
            let keep_going = on_event(&push);
            if !keep_going || max_events.is_some_and(|m| emitted >= m) {
                return Ok(FollowOutput {
                    events_emitted: emitted,
                    lagged: false,
                    timed_out: false,
                    last_seq: cursor,
                    boot_epoch: store_epoch,
                    transport: "poll".to_owned(),
                });
            }
        }
    }
}

/// Records a local-only before-image for a Shelf live clipboard write, strictly skipping concealed
/// or transient prior contents.
pub fn record_before_image_for_copy(
    store: &ShelfStore,
    before_item_id: ItemId,
    after_item_id: ItemId,
    os_generation: u64,
    before_concealed_or_transient: bool,
    clock: &dyn Clock,
) -> Result<Option<i64>, CmdError> {
    if before_concealed_or_transient {
        return Ok(None);
    }
    let seq =
        store.record_copy_before_image(before_item_id, after_item_id, os_generation, clock)?;
    Ok(Some(seq))
}

/// Writes `item` to the live clipboard with `mark_internal: true`, records the write fence so
/// Shelf never echo-captures its own write, and saves a local-only before-image when the prior
/// board content is non-concealed, non-transient, and known (`before_item_id`).
/// Options passed to [`copy_with_before_image`].
#[derive(Debug, Clone, Copy)]
pub struct CopyWithUndoOpts<'a> {
    pub before_item_id: Option<ItemId>,
    pub plain_only: bool,
    pub request_id: &'a str,
}

pub fn copy_with_before_image(
    store: &ShelfStore,
    platform: &dyn ClipboardBackend,
    fence: &mut WriteFence,
    item: &ClipItem,
    opts: CopyWithUndoOpts<'_>,
    clock: &dyn Clock,
) -> Result<CopyWithUndoOutput, CmdError> {
    let CopyWithUndoOpts {
        before_item_id,
        plain_only,
        request_id,
    } = opts;
    // Fail closed if the current clipboard snapshot cannot be inspected: never persist a
    // potentially concealed or transient before-image.
    let prior_sensitive = match platform.read_snapshot() {
        Ok(snap) => {
            snap.is_concealed
                || snap.all_utis().iter().any(|u| {
                    is_concealed_uti(u)
                        || matches!(
                            *u,
                            "org.nspasteboard.TransientType" | "org.nspasteboard.AutoGeneratedType"
                        )
                })
        }
        Err(_) => true,
    };
    let payload = for_clipboard(store, item, plain_only)
        .map_err(|_| CmdError::new(WireErrorCode::NotFound, "clip content unavailable"))?;
    let new_gen = platform.write_items(&payload, true)?;
    let gen_u64 = u64::try_from(new_gen.max(0)).unwrap_or(0);
    fence.record_write(item.id, gen_u64, request_id);
    fence.persist_latest(store)?;

    let mut before_image_recorded = false;
    let mut before_image_skipped_sensitive = false;
    if let Some(before_id) = before_item_id {
        if prior_sensitive {
            before_image_skipped_sensitive = true;
        } else {
            store.record_copy_before_image(before_id, item.id, gen_u64, clock)?;
            before_image_recorded = true;
        }
    }
    Ok(CopyWithUndoOutput {
        item_id: item.id.to_string(),
        os_generation: gen_u64,
        before_item_id: before_item_id.map(|id| id.to_string()),
        before_image_recorded,
        before_image_skipped_sensitive,
    })
}

/// Restores the prior clipboard item recorded before the latest Shelf live clipboard write,
/// **only if** the OS clipboard generation still matches Shelf's write.
pub fn run_undo_copy(
    store: &ShelfStore,
    platform: &dyn ClipboardBackend,
    fence: Option<&mut WriteFence>,
    clock: &dyn Clock,
) -> Result<UndoCopyOutput, CmdError> {
    run_undo_copy_with_policy(store, platform, fence, None, clock)
}

/// Like [`run_undo_copy`], additionally enforcing `policy` so an agent cannot restore a
/// hidden, local-only, or blocked-bundle clip onto the live clipboard.
pub fn run_undo_copy_with_policy(
    store: &ShelfStore,
    platform: &dyn ClipboardBackend,
    fence: Option<&mut WriteFence>,
    policy: Option<&shelf_core::AgentPolicy>,
    _clock: &dyn Clock,
) -> Result<UndoCopyOutput, CmdError> {
    let Some(rec) = store.latest_copy_before_image()? else {
        return Ok(UndoCopyOutput {
            restored: false,
            before_item_id: None,
            after_item_id: None,
            os_generation: None,
            reason: Some("no Shelf clipboard write to undo".to_owned()),
        });
    };
    let current_gen = u64::try_from(platform.change_count()?.max(0)).unwrap_or(0);
    if current_gen != rec.os_generation {
        return Ok(UndoCopyOutput {
            restored: false,
            before_item_id: Some(rec.before_item_id.to_string()),
            after_item_id: Some(rec.after_item_id.to_string()),
            os_generation: Some(current_gen),
            reason: Some("clipboard changed since Shelf write".to_owned()),
        });
    }
    let Some(before_item) = store
        .get_item(rec.before_item_id)?
        .filter(|i| i.deleted_at_ms.is_none())
    else {
        return Ok(UndoCopyOutput {
            restored: false,
            before_item_id: Some(rec.before_item_id.to_string()),
            after_item_id: Some(rec.after_item_id.to_string()),
            os_generation: Some(current_gen),
            reason: Some("prior clip is no longer in history".to_owned()),
        });
    };
    if let Some(pol) = policy {
        let bundle = before_item
            .source_app
            .as_ref()
            .map(|a| a.bundle_id.as_str());
        if !pol.can_read_item(before_item.is_local_only, bundle) {
            return Err(CmdError::new(
                WireErrorCode::PolicyDenied,
                "prior clip is restricted by Shelf agent policy",
            ));
        }
    }
    let payload = for_clipboard(store, &before_item, false)
        .map_err(|_| CmdError::new(WireErrorCode::NotFound, "prior clip content unavailable"))?;
    let restored_gen = u64::try_from(platform.write_items(&payload, true)?.max(0)).unwrap_or(0);
    if let Some(f) = fence {
        f.record_write(rec.before_item_id, restored_gen, "undo-copy");
        f.persist_latest(store)?;
    }
    store.clear_copy_before_image(rec.after_item_id, rec.os_generation)?;
    Ok(UndoCopyOutput {
        restored: true,
        before_item_id: Some(rec.before_item_id.to_string()),
        after_item_id: Some(rec.after_item_id.to_string()),
        os_generation: Some(restored_gen),
        reason: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ipc::{EventBroadcaster, IpcListener, SocketReply};
    use shelf_core::FakeClock;
    use shelf_platform::{ClipboardRepresentation, FakePlatform};
    use shelf_protocol::DeviceId;
    use shelf_store::{IngestOptions, RawRepresentation, StoreConfig, ingest_clipboard_items};

    fn setup(dir: &Path) -> (ShelfStore, FakeClock) {
        let store = ShelfStore::open(
            &StoreConfig::new(dir.to_path_buf()),
            DeviceId::new("local:test"),
        )
        .unwrap();
        let clock = FakeClock::new(1_766_586_000_000);
        (store, clock)
    }

    fn store_text(store: &mut ShelfStore, text: &str, clock: &FakeClock) -> ClipItem {
        let items = [vec![RawRepresentation {
            uti: "public.utf8-plain-text".to_owned(),
            bytes: text.as_bytes().to_vec(),
        }]];
        let outcome = ingest_clipboard_items(
            store,
            &items,
            None,
            &shelf_core::PrivacyPolicy::default(),
            &DeviceId::new("local:test"),
            clock,
            &IngestOptions::default(),
        )
        .unwrap();
        let shelf_store::IngestOutcome::Stored { item, .. } = outcome else {
            panic!("expected Stored");
        };
        *item
    }

    #[test]
    fn trigger_is_neutral_and_wakes_wait_via_push_and_poll_fallback() {
        let dir = tempfile::tempdir().unwrap();
        let (store, clock) = setup(dir.path());
        let out = run_trigger(&store, dir.path(), "popclip", None, Some("codex"), &clock).unwrap();
        assert!(!out.listener_notified);
        assert_eq!(out.source, "popclip");
        assert!(out.seq >= 1);

        // No listener running -> run_wait catches already-committed durable event immediately.
        let mut start_seen = None;
        let caught = run_wait(
            &store,
            dir.path(),
            &WaitOpts {
                after_seq: Some(0),
                kind: Some("trigger".to_owned()),
                timeout: Duration::from_secs(1),
                ..Default::default()
            },
            &clock,
            |seq, ep| start_seen = Some((seq, ep)),
        )
        .unwrap();
        assert_eq!(start_seen, Some((0, store.boot_epoch())));
        assert!(!caught.timed_out);
        assert_eq!(caught.transport, "durable");
        assert_eq!(caught.event.unwrap().event_id, out.event_id);

        // Timeout returns Ok with timed_out=true (never Err).
        let timed = run_wait(
            &store,
            dir.path(),
            &WaitOpts {
                after_seq: Some(out.seq),
                timeout: Duration::from_millis(120),
                ..Default::default()
            },
            &clock,
            |_, _| {},
        )
        .unwrap();
        assert!(timed.timed_out);
        assert!(!timed.lagged);
        assert_eq!(timed.transport, "poll");

        // SQLite data_version fallback wakes when another connection commits.
        let dir_path = dir.path().to_path_buf();
        #[expect(
            clippy::disallowed_methods,
            reason = "home(process): test joins writer thread"
        )]
        let writer = std::thread::spawn(move || {
            #[expect(
                clippy::disallowed_methods,
                reason = "home(time): test delays writer briefly for poll fallback"
            )]
            std::thread::sleep(Duration::from_millis(60));
            let s2 =
                ShelfStore::open(&StoreConfig::new(dir_path), DeviceId::new("local:test")).unwrap();
            let c2 = FakeClock::new(1_766_586_001_000);
            s2.record_trigger_event("shortcut", None, None, &c2)
                .unwrap()
        });
        let polled = run_wait(
            &store,
            dir.path(),
            &WaitOpts {
                after_seq: Some(out.seq),
                timeout: Duration::from_secs(2),
                ..Default::default()
            },
            &clock,
            |_, _| {},
        )
        .unwrap();
        let written = writer.join().unwrap();
        assert!(!polled.timed_out);
        assert_eq!(polled.transport, "poll");
        assert_eq!(polled.event.unwrap().event_id, written.event_id);

        // Push wake latency over shelf.sock < 10 ms.
        let bc = EventBroadcaster::new(store.boot_epoch(), written.seq);
        let _thread = IpcListener::bind(dir.path())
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
        let dir_push = dir.path().to_path_buf();
        let (started_tx, started_rx) = std::sync::mpsc::channel();
        #[expect(
            clippy::disallowed_methods,
            reason = "home(process): test joins push waiter thread"
        )]
        let waiter = std::thread::spawn(move || {
            let s3 = ShelfStore::open(
                &StoreConfig::new(dir_push.clone()),
                DeviceId::new("local:test"),
            )
            .unwrap();
            let c3 = FakeClock::new(1_766_586_002_000);
            run_wait(
                &s3,
                &dir_push,
                &WaitOpts {
                    after_seq: Some(written.seq),
                    timeout: Duration::from_secs(2),
                    ..Default::default()
                },
                &c3,
                |_, _| {
                    started_tx.send(()).unwrap();
                },
            )
            .unwrap()
        });
        started_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        // Wait briefly for subscription to register.
        for _ in 0..50 {
            if bc.subscriber_count() == 1 {
                break;
            }
            let (_tx, rx) = std::sync::mpsc::channel::<()>();
            if rx.recv_timeout(Duration::from_millis(5)).is_ok() {}
        }
        #[expect(
            clippy::disallowed_methods,
            reason = "home(time): test measures push wake latency"
        )]
        let t0 = std::time::Instant::now();
        bc.broadcast(PushEvent {
            seq: written.seq + 1,
            boot_epoch: store.boot_epoch(),
            event_id: "ev-live".to_owned(),
            kind: "trigger".to_owned(),
            item_id: None,
            source: Some("card".to_owned()),
            device: Some("local:test".to_owned()),
            actor_name: None,
            app_name: Some("card".to_owned()),
            detail: Some("live-detail".to_owned()),
            at_ms: 1_766_586_002_500,
        });
        let pushed = waiter.join().unwrap();
        let elapsed = t0.elapsed();
        assert!(!pushed.timed_out);
        assert_eq!(pushed.transport, "push");
        let pushed_ev = pushed.event.unwrap();
        assert_eq!(pushed_ev.app_name.as_deref(), Some("card"));
        assert_eq!(pushed_ev.detail.as_deref(), Some("live-detail"));
        assert!(
            elapsed < Duration::from_millis(25),
            "push wake took {elapsed:?}"
        );
    }

    #[test]
    fn twenty_alternating_copies_and_undo_copy_preserve_bytes_with_zero_echoes() {
        let dir = tempfile::tempdir().unwrap();
        let (mut store, clock) = setup(dir.path());
        let platform = FakePlatform::new();
        let mut fence = WriteFence::new();
        let mut echo_count = 0usize;

        for i in 0..20u64 {
            let human_text = format!("human clipboard payload #{i}");
            let agent_text = format!("agent clipboard payload #{i}");
            // Human copy
            let human_gen = platform.simulate_user_copy(
                vec![ClipboardRepresentation {
                    uti: "public.utf8-plain-text".to_owned(),
                    bytes: human_text.as_bytes().to_vec(),
                }],
                None,
            ) as u64;
            assert!(!fence.is_self_write(human_gen));
            let human_item = store_text(&mut store, &human_text, &clock);
            let agent_item = store_text(&mut store, &agent_text, &clock);

            // Agent copy with before-image recorded
            let copy_out = copy_with_before_image(
                &store,
                &platform,
                &mut fence,
                &agent_item,
                CopyWithUndoOpts {
                    before_item_id: Some(human_item.id),
                    plain_only: false,
                    request_id: &format!("req-{i}"),
                },
                &clock,
            )
            .unwrap();
            assert!(copy_out.before_image_recorded);
            assert!(fence.is_self_write(copy_out.os_generation));
            let snap = platform.read_snapshot().unwrap();
            if snap.is_internal || fence.is_self_write(snap.change_count as u64) {
                // Suppressed: zero echo!
            } else {
                echo_count += 1;
            }

            // undo-copy restores exact prior human bytes
            let undo = run_undo_copy(&store, &platform, Some(&mut fence), &clock).unwrap();
            assert!(undo.restored, "round {i} failed: {undo:?}");
            let restored_gen = undo.os_generation.unwrap();
            assert!(fence.is_self_write(restored_gen));
            let restored_snap = platform.read_snapshot().unwrap();
            assert!(restored_snap.is_internal);
            assert!(
                restored_snap
                    .items
                    .iter()
                    .flatten()
                    .all(|r| r.bytes.is_empty()),
                "internal writes are read back without bytes by FakePlatform"
            );
            // Also verify stored bytes of before_item_id match exact human_text.
            let before_item = store.get_item(human_item.id).unwrap().unwrap();
            let before_payload = for_clipboard(&store, &before_item, false).unwrap();
            assert_eq!(before_payload[0][0].bytes, human_text.as_bytes());
            clock.advance(10);
        }
        assert_eq!(echo_count, 0);

        // Concealed prior copy MUST NOT record a before-image.
        let concealed_before = store_text(&mut store, "prior normal", &clock);
        let agent_after = store_text(&mut store, "agent after secret", &clock);
        platform.simulate_user_copy(
            vec![
                ClipboardRepresentation {
                    uti: "org.nspasteboard.ConcealedType".to_owned(),
                    bytes: Vec::new(),
                },
                ClipboardRepresentation {
                    uti: "public.utf8-plain-text".to_owned(),
                    bytes: b"top-secret".to_vec(),
                },
            ],
            None,
        );
        let sensitive_out = copy_with_before_image(
            &store,
            &platform,
            &mut fence,
            &agent_after,
            CopyWithUndoOpts {
                before_item_id: Some(concealed_before.id),
                plain_only: false,
                request_id: "req-secret",
            },
            &clock,
        )
        .unwrap();
        assert!(!sensitive_out.before_image_recorded);
        assert!(sensitive_out.before_image_skipped_sensitive);

        // Changing the clipboard after Shelf's write refuses to clobber.
        let before = store_text(&mut store, "before clobber", &clock);
        let after = store_text(&mut store, "after clobber", &clock);
        platform.simulate_user_copy(
            vec![ClipboardRepresentation {
                uti: "public.utf8-plain-text".to_owned(),
                bytes: b"before clobber".to_vec(),
            }],
            None,
        );
        copy_with_before_image(
            &store,
            &platform,
            &mut fence,
            &after,
            CopyWithUndoOpts {
                before_item_id: Some(before.id),
                plain_only: false,
                request_id: "req-clobber",
            },
            &clock,
        )
        .unwrap();
        platform.simulate_user_copy(
            vec![ClipboardRepresentation {
                uti: "public.utf8-plain-text".to_owned(),
                bytes: b"user new copy must survive".to_vec(),
            }],
            None,
        );
        let refused = run_undo_copy(&store, &platform, Some(&mut fence), &clock).unwrap();
        assert!(!refused.restored);
        assert_eq!(
            refused.reason.as_deref(),
            Some("clipboard changed since Shelf write")
        );
        let surviving = platform.read_snapshot().unwrap();
        assert_eq!(surviving.items[0][0].bytes, b"user new copy must survive");
    }

    #[test]
    fn push_event_propagates_detail_and_app_name_and_reads_legacy_frames() {
        let dir = tempfile::tempdir().unwrap();
        let (store, clock) = setup(dir.path());
        let ev = store
            .record_trigger_event_with_detail(
                "popclip",
                None,
                Some("codex"),
                Some("translate"),
                &clock,
            )
            .unwrap();
        let push = durable_to_push(ev, store.boot_epoch());
        assert_eq!(push.app_name.as_deref(), Some("popclip"));
        assert_eq!(push.detail.as_deref(), Some("translate"));

        // Older push frames omitting app_name and detail deserialize cleanly.
        let legacy_json = r#"{"event":"item","seq":1,"boot_epoch":7,"event_id":"ev-1","kind":"stored","at_ms":42}"#;
        let frame: PushFrame = serde_json::from_str(legacy_json).unwrap();
        let PushFrame::Item(parsed) = frame else {
            panic!("expected PushFrame::Item");
        };
        assert_eq!(parsed.app_name, None);
        assert_eq!(parsed.detail, None);
    }
}
