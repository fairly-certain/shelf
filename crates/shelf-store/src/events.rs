//! Transaction-sequenced durable event log, neutral trigger ingress, local-only before-image
//! handback storage, and aggregated agent-read counts built over `clip_events` and `agent_audit`.
//!
//! `clip_events` remains a standard rowid table (never `WITHOUT ROWID`) and stays strictly local
//! (never synced, never holding clip bodies or private `item_context`).

use std::collections::BTreeMap;
use std::str::FromStr;
use std::sync::atomic::Ordering;

use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use shelf_core::Clock;
use shelf_protocol::{ClipEvent, ItemId};

use crate::StoreError;
use crate::db::{ShelfStore, lossy_text, to_i64};

/// Stored capture event recorded inside `insert_capture`'s commit transaction.
pub const EVENT_KIND_STORED: &str = "stored";
/// Neutral write-side trigger event (`shelf trigger`); executes nothing inside Shelf.
pub const EVENT_KIND_TRIGGER: &str = "trigger";
/// Local-only before-image record written ahead of a Shelf clipboard copy (`shelf undo-copy`).
pub const EVENT_KIND_BEFORE_IMAGE: &str = "before_image";
/// Local-only search-miss pair recorded when a user finds a clip after an unsuccessful search.
/// Never exposed to push/external event streams or `where` lifecycle lists.
pub const EVENT_KIND_SEARCH_MISS: &str = "search_miss";
/// Clip pasted into a target app.
pub const EVENT_KIND_PASTED: &str = "pasted";
/// Clip copied out to the live clipboard.
pub const EVENT_KIND_COPIED_OUT: &str = "copied_out";
/// Clip copied fresh (legacy/desktop lifecycle kind).
pub const EVENT_KIND_COPIED: &str = "copied";
/// Clip copied again (legacy/desktop lifecycle kind).
pub const EVENT_KIND_COPIED_AGAIN: &str = "copied_again";
/// Clip erased locally or via remote sync tombstone.
pub const EVENT_KIND_ERASED: &str = "erased";
/// Metadata-only target-owned handoff offer recorded when a device offers a clip to another.
pub const EVENT_KIND_HANDOFF: &str = "handoff_offered";

/// Metadata-only durable event row exposed to push subscribers and `shelf wait` / `shelf events`.
///
/// Never carries clip body text or private `item_context`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DurableEvent {
    pub seq: i64,
    pub event_id: String,
    pub at_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub item_id: Option<ItemId>,
    pub kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub actor_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    pub device_id: String,
}

/// Local-only before-image record enabling safe `shelf undo-copy`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BeforeImageRecord {
    pub seq: i64,
    pub before_item_id: ItemId,
    pub after_item_id: ItemId,
    pub os_generation: u64,
    pub recorded_at_ms: u64,
}

/// Aggregated agent read counts within a time window (for non-nagging Settings visibility).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentReadsSummary {
    pub since_ms: u64,
    pub total_reads: u64,
    pub per_agent: Vec<(String, u64)>,
}

/// Maximum JS-safe 53-bit integer (`Number.MAX_SAFE_INTEGER = 2^53 - 1`) so `boot_epoch`
/// survives `JSON.parse` in Node/TypeScript without silent rounding.
pub const MAX_SAFE_BOOT_EPOCH: u64 = (1u64 << 53) - 1;

/// Settings key persisting the store's event stream boot epoch across process restarts.
const SETTING_EVENT_BOOT_EPOCH: &str = "event_boot_epoch";
/// Settings key tracking the highest event `seq` purged by `clear_events` (zero when never cleared).
const SETTING_EVENT_PURGED_SEQ: &str = "event_purged_before_seq";

#[derive(Debug, Serialize, Deserialize)]
struct TriggerDetail {
    event_id: String,
    source: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    detail: Option<String>,
}

#[derive(Debug, Serialize, Deserialize)]
struct BeforeImageDetail {
    before_item_id: String,
    after_item_id: String,
    os_generation: u64,
}

/// Lifecycle/capture event row returned for `shelf where` with its commit `seq`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ItemWhereEvent {
    pub seq: i64,
    pub at_ms: u64,
    pub kind: String,
    pub app_name: Option<String>,
    pub app_bundle_id: Option<String>,
    pub detail: Option<String>,
}

/// Folds any 64-bit integer deterministically into the JS-safe range `1..=MAX_SAFE_BOOT_EPOCH`.
const fn clamp_boot_epoch(val: u64) -> u64 {
    let masked = val & MAX_SAFE_BOOT_EPOCH;
    if masked == 0 { 1 } else { masked }
}

/// Classifies a persisted `event_boot_epoch` JSON value:
/// - `Some((val, false))`: already valid JS-safe non-zero epoch.
/// - `Some((folded, true))`: legacy epoch `> MAX_SAFE_BOOT_EPOCH` needing CAS fold to `folded`.
/// - `None`: corrupted value (e.g. `"0"` or non-integer) needing CAS repair.
fn classify_boot_epoch(raw: &str) -> Option<(u64, bool)> {
    let val = serde_json::from_str::<u64>(raw).ok()?;
    if val == 0 {
        None
    } else if val > MAX_SAFE_BOOT_EPOCH {
        Some((clamp_boot_epoch(val), true))
    } else {
        Some((val, false))
    }
}

/// Conditionally updates `event_boot_epoch` only when the persisted value still matches
/// `expected_raw`, avoiding clobbering a concurrent `clear_events()` rotation.
fn cas_update_boot_epoch(
    conn: &Connection,
    expected_raw: &str,
    new_val: u64,
) -> Result<bool, StoreError> {
    let changed = conn.execute(
        "UPDATE settings SET value_json = ?2 WHERE key = ?1 AND value_json = ?3",
        params![
            SETTING_EVENT_BOOT_EPOCH,
            serde_json::to_string(&new_val)?,
            expected_raw
        ],
    )?;
    Ok(changed > 0)
}

fn read_boot_epoch_raw(conn: &Connection) -> Result<Option<String>, StoreError> {
    Ok(conn
        .prepare_cached("SELECT value_json FROM settings WHERE key = ?1")?
        .query_row(params![SETTING_EVENT_BOOT_EPOCH], |r| r.get(0))
        .optional()?)
}

/// Generates a non-zero random JS-safe 53-bit boot epoch using SQLite's `randomblob(8)`.
pub(crate) fn next_boot_epoch(conn: &Connection) -> Result<u64, StoreError> {
    let bytes: Vec<u8> = conn.query_row("SELECT randomblob(8)", [], |r| r.get(0))?;
    let mut raw = [0u8; 8];
    if bytes.len() == 8 {
        raw.copy_from_slice(&bytes);
    }
    Ok(clamp_boot_epoch(u64::from_le_bytes(raw)))
}

/// Loads the persisted boot epoch from `settings`, initialising and storing one if absent so
/// separate short-lived CLI processes and `Shelf.app` agree on the same epoch. Legacy 64-bit
/// epochs above [`MAX_SAFE_BOOT_EPOCH`] and corrupted `"0"`/invalid rows are updated via CAS so
/// a concurrent `clear_events()` rotation is never overwritten.
pub(crate) fn load_or_init_boot_epoch(conn: &Connection) -> Result<u64, StoreError> {
    let mut stored = read_boot_epoch_raw(conn)?;
    if stored.is_none() {
        let fresh = next_boot_epoch(conn)?;
        drop(conn.execute(
            "INSERT OR IGNORE INTO settings (key, value_json) VALUES (?1, ?2)",
            params![SETTING_EVENT_BOOT_EPOCH, serde_json::to_string(&fresh)?],
        ));
        stored = read_boot_epoch_raw(conn)?;
        if stored.is_none() {
            return Ok(fresh);
        }
    }

    for _ in 0..3 {
        let Some(raw) = stored else {
            let fresh = next_boot_epoch(conn)?;
            drop(conn.execute(
                "INSERT OR IGNORE INTO settings (key, value_json) VALUES (?1, ?2)",
                params![SETTING_EVENT_BOOT_EPOCH, serde_json::to_string(&fresh)?],
            ));
            stored = read_boot_epoch_raw(conn)?;
            continue;
        };
        match classify_boot_epoch(&raw) {
            Some((val, false)) => return Ok(val),
            Some((folded, true)) => {
                if cas_update_boot_epoch(conn, &raw, folded)? {
                    return Ok(folded);
                }
                stored = read_boot_epoch_raw(conn)?;
            }
            None => {
                let fresh = next_boot_epoch(conn)?;
                if cas_update_boot_epoch(conn, &raw, fresh)? {
                    return Ok(fresh);
                }
                stored = read_boot_epoch_raw(conn)?;
            }
        }
    }

    match stored.as_deref().and_then(classify_boot_epoch) {
        Some((val, _)) => Ok(val),
        None => next_boot_epoch(conn),
    }
}

/// Persists a rotated boot epoch and purged-seq watermark (called inside `clear_events`).
pub(crate) fn persist_cleared_epoch(
    conn: &Connection,
    prev_epoch: u64,
    purged_seq: i64,
) -> Result<u64, StoreError> {
    let candidate = next_boot_epoch(conn)?;
    let next = if candidate == prev_epoch {
        clamp_boot_epoch(candidate.wrapping_add(1))
    } else {
        candidate
    };
    conn.execute(
        "INSERT OR REPLACE INTO settings (key, value_json) VALUES (?1, ?2)",
        params![SETTING_EVENT_BOOT_EPOCH, serde_json::to_string(&next)?],
    )?;
    conn.execute(
        "INSERT OR REPLACE INTO settings (key, value_json) VALUES (?1, ?2)",
        params![
            SETTING_EVENT_PURGED_SEQ,
            serde_json::to_string(&purged_seq)?
        ],
    )?;
    Ok(next)
}

/// Generates a compact random event identifier (`ev-<16 hex chars>`) using SQLite `randomblob(8)`.
fn next_event_id(conn: &Connection) -> Result<String, StoreError> {
    let bytes: Vec<u8> = conn.query_row("SELECT randomblob(8)", [], |r| r.get(0))?;
    let mut out = String::with_capacity(19);
    out.push_str("ev-");
    const HEX: &[u8; 16] = b"0123456789abcdef";
    for b in bytes {
        out.push(HEX[usize::from(b >> 4)] as char);
        out.push(HEX[usize::from(b & 0x0f)] as char);
    }
    Ok(out)
}

/// Appends one neutral trigger row inside an existing connection or active transaction.
pub(crate) fn record_trigger_event_in_tx(
    conn: &Connection,
    device_id: &str,
    source: &str,
    item_id: Option<ItemId>,
    actor: Option<&str>,
    detail_note: Option<&str>,
    at_ms: u64,
) -> Result<DurableEvent, StoreError> {
    let event_id = next_event_id(conn)?;
    let clean_detail = detail_note
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| s.chars().filter(|c| !c.is_control()).take(160).collect());
    let detail = serde_json::to_string(&TriggerDetail {
        event_id: event_id.clone(),
        source: source.to_owned(),
        detail: clean_detail.clone(),
    })?;
    let id_str = item_id.map(|id| id.to_string());
    let seq = record_event_in_tx(
        conn,
        at_ms,
        id_str.as_deref(),
        EVENT_KIND_TRIGGER,
        actor,
        Some(source),
        Some(&detail),
    )?;
    Ok(DurableEvent {
        seq,
        event_id,
        at_ms,
        item_id,
        kind: EVENT_KIND_TRIGGER.to_owned(),
        source: Some(source.to_owned()),
        actor_name: actor.map(ToOwned::to_owned),
        detail: clean_detail,
        device_id: device_id.to_owned(),
    })
}

/// Appends one row to `clip_events` inside an active transaction or connection and returns its
/// transaction-assigned monotonic `seq`.
pub(crate) fn record_event_in_tx(
    conn: &Connection,
    at_ms: u64,
    item_id_str: Option<&str>,
    kind: &str,
    app_bundle_id: Option<&str>,
    app_name: Option<&str>,
    detail: Option<&str>,
) -> Result<i64, StoreError> {
    conn.prepare_cached(
        "INSERT INTO clip_events (at_ms, item_id, kind, app_bundle_id, app_name, detail)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
    )?
    .execute(params![
        to_i64(at_ms),
        item_id_str,
        kind,
        app_bundle_id,
        app_name,
        detail,
    ])?;
    Ok(conn.last_insert_rowid())
}

fn row_to_durable_event(
    row: &rusqlite::Row<'_>,
    device_id: &str,
) -> rusqlite::Result<DurableEvent> {
    let seq: i64 = row.get(0)?;
    let at_ms = u64::try_from(row.get::<_, i64>(1)?).unwrap_or(0);
    let item_str: Option<String> = row.get(2)?;
    let item_id = item_str.as_deref().and_then(|s| ItemId::from_str(s).ok());
    let kind = lossy_text(row, 3)?;
    let app_bundle_id: Option<String> = row.get(4)?;
    let app_name: Option<String> = row.get(5)?;
    let detail: Option<String> = row.get(6)?;

    let (event_id, source, actor_name, clean_detail) = if kind == EVENT_KIND_TRIGGER {
        let parsed = detail
            .as_deref()
            .and_then(|s| serde_json::from_str::<TriggerDetail>(s).ok());
        match parsed {
            Some(td) => (td.event_id, Some(td.source), app_bundle_id, td.detail),
            None => (format!("ev-{seq}"), app_name, app_bundle_id, detail),
        }
    } else {
        let actor = if kind == EVENT_KIND_STORED
            || kind == EVENT_KIND_COPIED_OUT
            || kind == EVENT_KIND_HANDOFF
        {
            app_bundle_id
        } else {
            None
        };
        (format!("ev-{seq}"), app_name, actor, detail)
    };

    Ok(DurableEvent {
        seq,
        event_id,
        at_ms,
        item_id,
        kind,
        source,
        actor_name,
        detail: clean_detail,
        device_id: device_id.to_owned(),
    })
}

impl ShelfStore {
    /// Returns the random non-zero boot epoch for this store handle (regenerated on reopen or
    /// [`Self::clear_events`]).
    #[must_use]
    pub fn boot_epoch(&self) -> u64 {
        self.boot_epoch.load(Ordering::Relaxed)
    }

    /// Enables or disables recording transaction-sequenced `stored` rows inside
    /// `insert_capture`. Live daemons (`shelf-desktop`) enable this so commit order and push
    /// event sequence numbers can never diverge.
    pub const fn set_emit_stored_events(&mut self, enabled: bool) {
        self.emit_stored_events = enabled;
    }

    /// Returns the monotonic `seq` assigned inside the most recent [`Self::insert_capture`] call
    /// on this handle, if any.
    #[must_use]
    pub const fn last_capture_seq(&self) -> Option<i64> {
        self.last_capture_seq
    }

    /// Reads SQLite's `PRAGMA data_version`, which changes whenever another connection commits.
    pub fn data_version(&self) -> Result<i64, StoreError> {
        Ok(self
            .conn
            .prepare_cached("PRAGMA data_version")?
            .query_row([], |r| r.get(0))?)
    }

    /// Appends a [`ClipEvent`] to `clip_events` and returns its transaction-assigned monotonic
    /// `seq`.
    pub fn record_event_returning_seq(&self, event: &ClipEvent) -> Result<i64, StoreError> {
        let id_str = event.item_id.map(|id| id.to_string());
        record_event_in_tx(
            &self.conn,
            event.at_ms,
            id_str.as_deref(),
            event.kind.as_str(),
            event.app_bundle_id.as_deref(),
            event.app_name.as_deref(),
            event.detail.as_deref(),
        )
    }

    /// Appends a typed metadata event (such as `"erased"` or `"copied_out"`) and returns its
    /// transaction-assigned monotonic `seq`.
    pub fn record_kind_event(
        &self,
        at_ms: u64,
        item_id: Option<ItemId>,
        kind: &str,
        source: Option<&str>,
        actor_name: Option<&str>,
    ) -> Result<i64, StoreError> {
        let id_str = item_id.map(|id| id.to_string());
        record_event_in_tx(
            &self.conn,
            at_ms,
            id_str.as_deref(),
            kind,
            actor_name,
            source,
            None,
        )
    }

    /// Returns the highest `seq` currently in `clip_events` (excluding nothing), or `0` if empty.
    pub fn latest_event_seq(&self) -> Result<i64, StoreError> {
        Ok(self
            .conn
            .prepare_cached("SELECT coalesce(max(seq), 0) FROM clip_events")?
            .query_row([], |r| r.get(0))?)
    }

    /// Returns the lowest `seq` of subscriber-visible events in `clip_events`, or `None` if empty.
    pub fn earliest_event_seq(&self) -> Result<Option<i64>, StoreError> {
        Ok(self
            .conn
            .prepare_cached("SELECT min(seq) FROM clip_events WHERE kind NOT IN (?1, ?2)")?
            .query_row(
                params![EVENT_KIND_BEFORE_IMAGE, EVENT_KIND_SEARCH_MISS],
                |r| r.get(0),
            )?)
    }

    /// Returns the highest event `seq` explicitly purged by [`Self::clear_events`] (`0` if never
    /// purged). Used to distinguish true event-log truncation from harmless per-item deletions or
    /// internal `before_image` rows.
    pub fn purged_before_seq(&self) -> Result<i64, StoreError> {
        Ok(self
            .get_setting::<i64>(SETTING_EVENT_PURGED_SEQ)?
            .unwrap_or(0))
    }

    /// Returns up to `limit` newest metadata-only durable events (descending `seq`), excluding
    /// internal `before_image` and local-only `search_miss` rows.
    pub fn recent_durable_events(&self, limit: usize) -> Result<Vec<DurableEvent>, StoreError> {
        let device = self.device_id.as_str();
        let mut stmt = self.conn.prepare_cached(
            "SELECT seq, at_ms, item_id, kind, app_bundle_id, app_name, detail
             FROM clip_events
             WHERE kind NOT IN (?1, ?2)
             ORDER BY seq DESC
             LIMIT ?3",
        )?;
        let rows = stmt.query_map(
            params![
                EVENT_KIND_BEFORE_IMAGE,
                EVENT_KIND_SEARCH_MISS,
                i64::try_from(limit).unwrap_or(50),
            ],
            |r| row_to_durable_event(r, device),
        )?;
        rows.collect::<Result<Vec<_>, _>>()
            .map_err(StoreError::from)
    }

    /// Returns up to `limit` newest metadata-only durable events matching optional `kind` and
    /// `source` filters (case-insensitive), applying both filters before reaching `limit`.
    /// Excludes internal `before_image` and local-only `search_miss` rows.
    pub fn recent_durable_events_filtered(
        &self,
        kind: Option<&str>,
        source: Option<&str>,
        limit: usize,
    ) -> Result<Vec<DurableEvent>, StoreError> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        let device = self.device_id.as_str();
        let batch_size = limit.clamp(64, 512);
        let batch_sql = i64::try_from(batch_size).unwrap_or(512);
        let mut cursor_seq: Option<i64> = None;
        let mut out = Vec::with_capacity(limit.min(batch_size));
        let mut stmt = self.conn.prepare_cached(
            "SELECT seq, at_ms, item_id, kind, app_bundle_id, app_name, detail
             FROM clip_events
             WHERE kind NOT IN (?1, ?2)
               AND (?3 IS NULL OR lower(kind) = lower(?3))
               AND (?4 IS NULL OR seq < ?4)
             ORDER BY seq DESC
             LIMIT ?5",
        )?;
        loop {
            let rows = stmt.query_map(
                params![
                    EVENT_KIND_BEFORE_IMAGE,
                    EVENT_KIND_SEARCH_MISS,
                    kind,
                    cursor_seq,
                    batch_sql,
                ],
                |r| row_to_durable_event(r, device),
            )?;
            let mut fetched = 0usize;
            for row in rows {
                let ev = row?;
                fetched += 1;
                cursor_seq = Some(ev.seq);
                if source.is_some_and(|want| {
                    ev.source
                        .as_deref()
                        .is_none_or(|ev_src| !ev_src.eq_ignore_ascii_case(want))
                }) {
                    continue;
                }
                out.push(ev);
                if out.len() >= limit {
                    return Ok(out);
                }
            }
            if fetched < batch_size {
                break;
            }
        }
        Ok(out)
    }

    /// Returns up to `limit` metadata-only durable events with `seq > after_seq` matching
    /// optional `kind` and `source` filters (case-insensitive), in ascending commit order,
    /// applying both filters before reaching `limit`.
    pub fn events_after_filtered(
        &self,
        after_seq: i64,
        kind: Option<&str>,
        source: Option<&str>,
        limit: usize,
    ) -> Result<Vec<DurableEvent>, StoreError> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        let device = self.device_id.as_str();
        let batch_size = limit.clamp(64, 512);
        let batch_sql = i64::try_from(batch_size).unwrap_or(512);
        let mut cursor_seq = after_seq;
        let mut out = Vec::with_capacity(limit.min(batch_size));
        let mut stmt = self.conn.prepare_cached(
            "SELECT seq, at_ms, item_id, kind, app_bundle_id, app_name, detail
             FROM clip_events
             WHERE seq > ?1
               AND kind NOT IN (?2, ?3)
               AND (?4 IS NULL OR lower(kind) = lower(?4))
             ORDER BY seq ASC
             LIMIT ?5",
        )?;
        loop {
            let rows = stmt.query_map(
                params![
                    cursor_seq,
                    EVENT_KIND_BEFORE_IMAGE,
                    EVENT_KIND_SEARCH_MISS,
                    kind,
                    batch_sql,
                ],
                |r| row_to_durable_event(r, device),
            )?;
            let mut fetched = 0usize;
            for row in rows {
                let ev = row?;
                fetched += 1;
                cursor_seq = ev.seq;
                if source.is_some_and(|want| {
                    ev.source
                        .as_deref()
                        .is_none_or(|ev_src| !ev_src.eq_ignore_ascii_case(want))
                }) {
                    continue;
                }
                out.push(ev);
                if out.len() >= limit {
                    return Ok(out);
                }
            }
            if fetched < batch_size {
                break;
            }
        }
        Ok(out)
    }

    /// Returns up to `limit` metadata-only durable events with `seq > after_seq`, in ascending
    /// transaction commit order. Excludes internal `before_image` and local-only `search_miss`
    /// rows and never returns clip bodies or private `item_context`.
    pub fn events_after(
        &self,
        after_seq: i64,
        limit: usize,
    ) -> Result<Vec<DurableEvent>, StoreError> {
        let device = self.device_id.as_str();
        let mut stmt = self.conn.prepare_cached(
            "SELECT seq, at_ms, item_id, kind, app_bundle_id, app_name, detail
             FROM clip_events
             WHERE seq > ?1 AND kind NOT IN (?2, ?3)
             ORDER BY seq ASC
             LIMIT ?4",
        )?;
        let rows = stmt.query_map(
            params![
                after_seq,
                EVENT_KIND_BEFORE_IMAGE,
                EVENT_KIND_SEARCH_MISS,
                i64::try_from(limit).unwrap_or(256),
            ],
            |r| row_to_durable_event(r, device),
        )?;
        rows.collect::<Result<Vec<_>, _>>()
            .map_err(StoreError::from)
    }

    /// Returns up to `limit` lifecycle events recorded for `item_id`, newest first. Filters to
    /// public [`shelf_protocol::ClipEventKind`] values in SQL before applying `LIMIT` so
    /// high-volume `stored` / `trigger` / `before_image` rows cannot hide `pasted` or `copied_out`
    /// events. Excludes local-only `search_miss` rows.
    pub fn events_for_item(
        &self,
        item_id: ItemId,
        limit: usize,
    ) -> Result<Vec<ClipEvent>, StoreError> {
        let id_str = item_id.to_string();
        let mut stmt = self.conn.prepare_cached(
            "SELECT at_ms, item_id, kind, app_bundle_id, app_name, detail
             FROM clip_events
             WHERE item_id = ?1
               AND kind IN ('copied', 'copied_again', 'pasted', 'copied_out', 'agent_read')
             ORDER BY at_ms DESC, seq DESC
             LIMIT ?2",
        )?;
        let rows = stmt.query_map(
            params![id_str, i64::try_from(limit).unwrap_or(i64::MAX)],
            |r| {
                let at_ms = u64::try_from(r.get::<_, i64>(0)?).unwrap_or(0);
                let item_raw: Option<String> = r.get(1)?;
                let parsed_id = item_raw.as_deref().and_then(|s| ItemId::from_str(s).ok());
                let kind_str = lossy_text(r, 2)?;
                let kind = match kind_str.as_str() {
                    EVENT_KIND_COPIED => Some(shelf_protocol::ClipEventKind::Copied),
                    EVENT_KIND_COPIED_AGAIN => Some(shelf_protocol::ClipEventKind::CopiedAgain),
                    EVENT_KIND_PASTED => Some(shelf_protocol::ClipEventKind::Pasted),
                    EVENT_KIND_COPIED_OUT => Some(shelf_protocol::ClipEventKind::CopiedOut),
                    "agent_read" => Some(shelf_protocol::ClipEventKind::AgentRead),
                    _ => None,
                };
                let app_bundle_id: Option<String> = r.get(3)?;
                let app_name: Option<String> = r.get(4)?;
                let detail: Option<String> = r.get(5)?;
                Ok(kind.map(|kind| ClipEvent {
                    at_ms,
                    item_id: parsed_id,
                    kind,
                    app_bundle_id,
                    app_name,
                    detail,
                }))
            },
        )?;
        let mut out = Vec::new();
        for row in rows {
            if let Some(ev) = row? {
                out.push(ev);
            }
        }
        Ok(out)
    }

    /// Returns up to `limit` metadata-only durable rows for `item_id`, newest first, excluding
    /// internal `before_image` and local-only `search_miss` rows. Includes kinds outside
    /// [`shelf_protocol::ClipEventKind`] such as `"stored"` and `"trigger"`.
    pub fn durable_events_for_item(
        &self,
        item_id: ItemId,
        limit: usize,
    ) -> Result<Vec<DurableEvent>, StoreError> {
        let device = self.device_id.as_str();
        let id_str = item_id.to_string();
        let mut stmt = self.conn.prepare_cached(
            "SELECT seq, at_ms, item_id, kind, app_bundle_id, app_name, detail
             FROM clip_events
             WHERE item_id = ?1 AND kind NOT IN (?2, ?3)
             ORDER BY at_ms DESC, seq DESC
             LIMIT ?4",
        )?;
        let rows = stmt.query_map(
            params![
                id_str,
                EVENT_KIND_BEFORE_IMAGE,
                EVENT_KIND_SEARCH_MISS,
                i64::try_from(limit).unwrap_or(i64::MAX),
            ],
            |r| row_to_durable_event(r, device),
        )?;
        rows.collect::<Result<Vec<_>, _>>()
            .map_err(StoreError::from)
    }

    /// Returns up to `limit` lifecycle and `stored` events for `item_id` ordered by
    /// `(at_ms DESC, seq DESC)` with SQL filtering before `LIMIT`. Excludes local-only
    /// `search_miss` rows and does not map `actor_name` into `app_bundle_id` for `"stored"` rows.
    pub fn where_events_for_item(
        &self,
        item_id: ItemId,
        limit: usize,
    ) -> Result<Vec<ItemWhereEvent>, StoreError> {
        let id_str = item_id.to_string();
        let mut stmt = self.conn.prepare_cached(
            "SELECT seq, at_ms, kind, app_bundle_id, app_name, detail
             FROM clip_events
             WHERE item_id = ?1
               AND kind IN ('copied', 'copied_again', 'pasted', 'copied_out', 'agent_read', 'stored')
             ORDER BY at_ms DESC, seq DESC
             LIMIT ?2",
        )?;
        let rows = stmt.query_map(
            params![id_str, i64::try_from(limit).unwrap_or(i64::MAX)],
            |r| {
                let seq: i64 = r.get(0)?;
                let at_ms = u64::try_from(r.get::<_, i64>(1)?).unwrap_or(0);
                let kind = lossy_text(r, 2)?;
                let app_bundle_id: Option<String> = r.get(3)?;
                let app_name: Option<String> = r.get(4)?;
                let detail: Option<String> = r.get(5)?;
                let bundle = if kind == EVENT_KIND_STORED {
                    None
                } else {
                    app_bundle_id
                };
                Ok(ItemWhereEvent {
                    seq,
                    at_ms,
                    kind,
                    app_name,
                    app_bundle_id: bundle,
                    detail,
                })
            },
        )?;
        rows.collect::<Result<Vec<_>, _>>()
            .map_err(StoreError::from)
    }

    /// Appends one neutral trigger event (`kind = "trigger"`) with a unique `event_id`.
    /// Shelf executes nothing for triggers.
    pub fn record_trigger_event(
        &self,
        source: &str,
        item_id: Option<ItemId>,
        actor: Option<&str>,
        clock: &dyn Clock,
    ) -> Result<DurableEvent, StoreError> {
        self.record_trigger_event_with_detail(source, item_id, actor, None, clock)
    }

    /// Like [`Self::record_trigger_event`], preserving an optional short operator `detail` note.
    pub fn record_trigger_event_with_detail(
        &self,
        source: &str,
        item_id: Option<ItemId>,
        actor: Option<&str>,
        detail_note: Option<&str>,
        clock: &dyn Clock,
    ) -> Result<DurableEvent, StoreError> {
        record_trigger_event_in_tx(
            &self.conn,
            self.device_id.as_str(),
            source,
            item_id,
            actor,
            detail_note,
            clock.now_unix_ms(),
        )
    }

    /// Stores a local-only before-image record in `clip_events` ahead of a Shelf live clipboard
    /// write. Callers must never pass concealed or transient before-images.
    pub fn record_copy_before_image(
        &self,
        before_item_id: ItemId,
        after_item_id: ItemId,
        os_generation: u64,
        clock: &dyn Clock,
    ) -> Result<i64, StoreError> {
        let at_ms = clock.now_unix_ms();
        let after_str = after_item_id.to_string();
        let detail = serde_json::to_string(&BeforeImageDetail {
            before_item_id: before_item_id.to_string(),
            after_item_id: after_str.clone(),
            os_generation,
        })?;
        record_event_in_tx(
            &self.conn,
            at_ms,
            Some(&after_str),
            EVENT_KIND_BEFORE_IMAGE,
            None,
            None,
            Some(&detail),
        )
    }

    /// Returns the most recent un-cleared before-image record, if one exists.
    pub fn latest_copy_before_image(&self) -> Result<Option<BeforeImageRecord>, StoreError> {
        let row: Option<(i64, i64, Option<String>)> = self
            .conn
            .prepare_cached(
                "SELECT seq, at_ms, detail
                 FROM clip_events
                 WHERE kind = ?1
                 ORDER BY seq DESC
                 LIMIT 1",
            )?
            .query_row(params![EVENT_KIND_BEFORE_IMAGE], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?))
            })
            .optional()?;
        let Some((seq, at_ms_raw, Some(detail_json))) = row else {
            return Ok(None);
        };
        let Ok(detail) = serde_json::from_str::<BeforeImageDetail>(&detail_json) else {
            return Ok(None);
        };
        let (Ok(before_item_id), Ok(after_item_id)) = (
            ItemId::from_str(&detail.before_item_id),
            ItemId::from_str(&detail.after_item_id),
        ) else {
            return Ok(None);
        };
        Ok(Some(BeforeImageRecord {
            seq,
            before_item_id,
            after_item_id,
            os_generation: detail.os_generation,
            recorded_at_ms: u64::try_from(at_ms_raw).unwrap_or(0),
        }))
    }

    /// Clears the before-image record matching `(after_item_id, os_generation)`.
    pub fn clear_copy_before_image(
        &self,
        after_item_id: ItemId,
        os_generation: u64,
    ) -> Result<(), StoreError> {
        let after_str = after_item_id.to_string();
        let rows: Vec<(i64, Option<String>)> = self
            .conn
            .prepare_cached("SELECT seq, detail FROM clip_events WHERE kind = ?1 AND item_id = ?2")?
            .query_map(params![EVENT_KIND_BEFORE_IMAGE, after_str], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })?
            .collect::<Result<_, _>>()?;
        let mut del = self
            .conn
            .prepare_cached("DELETE FROM clip_events WHERE seq = ?1")?;
        for (seq, detail_opt) in rows {
            if let Some(detail_json) = detail_opt
                && let Ok(detail) = serde_json::from_str::<BeforeImageDetail>(&detail_json)
                && detail.os_generation == os_generation
            {
                del.execute(params![seq])?;
            }
        }
        Ok(())
    }

    /// Aggregates routine agent read operations from `agent_audit` at or after `since_ms`.
    pub fn agent_reads_summary(&self, since_ms: u64) -> Result<AgentReadsSummary, StoreError> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT agent_name, count(*)
             FROM agent_audit
             WHERE timestamp_ms >= ?1
               AND action IN ('read_latest', 'list', 'search', 'get')
             GROUP BY agent_name",
        )?;
        let rows = stmt.query_map(params![to_i64(since_ms)], |r| {
            Ok((
                lossy_text(r, 0)?,
                u64::try_from(r.get::<_, i64>(1)?).unwrap_or(0),
            ))
        })?;
        let mut counts: BTreeMap<String, u64> = BTreeMap::new();
        let mut total_reads = 0u64;
        for row in rows {
            let (agent, count) = row?;
            total_reads = total_reads.saturating_add(count);
            *counts.entry(agent).or_insert(0) += count;
        }
        let mut per_agent: Vec<(String, u64)> = counts.into_iter().collect();
        per_agent.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        Ok(AgentReadsSummary {
            since_ms,
            total_reads,
            per_agent,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::StoreConfig;
    use shelf_core::FakeClock;
    use shelf_protocol::{ClipEventKind, DeviceId};

    fn open_store(dir: &std::path::Path) -> ShelfStore {
        ShelfStore::open(
            &StoreConfig::new(dir.to_path_buf()),
            DeviceId::new("local:test"),
        )
        .unwrap()
    }

    #[test]
    fn durable_events_assign_monotonic_seq_and_exclude_before_images() {
        let dir = tempfile::tempdir().unwrap();
        let clock = FakeClock::new(1_766_586_000_000);
        let store = open_store(dir.path());
        assert_ne!(store.boot_epoch(), 0);
        assert_eq!(store.latest_event_seq().unwrap(), 0);
        assert_eq!(store.earliest_event_seq().unwrap(), None);

        let id_a = ItemId::from_unix_ms(1_766_586_000_001, [1; 10]);
        let id_b = ItemId::from_unix_ms(1_766_586_000_002, [2; 10]);

        let s1 = store
            .record_event_returning_seq(&ClipEvent {
                at_ms: clock.now_unix_ms(),
                item_id: Some(id_a),
                kind: ClipEventKind::Copied,
                app_bundle_id: Some("dev.zed.Zed".to_owned()),
                app_name: Some("Zed".to_owned()),
                detail: None,
            })
            .unwrap();
        let trig = store
            .record_trigger_event("popclip", Some(id_a), Some("codex"), &clock)
            .unwrap();
        let _bi = store
            .record_copy_before_image(id_a, id_b, 42, &clock)
            .unwrap();
        let s3 = store
            .record_kind_event(
                clock.advance(10),
                Some(id_b),
                EVENT_KIND_COPIED_OUT,
                Some("agent"),
                Some("codex"),
            )
            .unwrap();

        assert!(s1 < trig.seq && trig.seq < s3);
        let events = store.events_after(0, 10).unwrap();
        assert_eq!(events.len(), 3);
        assert_eq!(events[0].seq, s1);
        assert_eq!(events[1].kind, EVENT_KIND_TRIGGER);
        assert_eq!(events[1].source.as_deref(), Some("popclip"));
        assert_eq!(events[1].actor_name.as_deref(), Some("codex"));
        assert_eq!(events[1].event_id, trig.event_id);
        assert_eq!(events[2].seq, s3);

        // Before-image is stored and cleared cleanly.
        let rec = store.latest_copy_before_image().unwrap().unwrap();
        assert_eq!(rec.before_item_id, id_a);
        assert_eq!(rec.after_item_id, id_b);
        assert_eq!(rec.os_generation, 42);
        store.clear_copy_before_image(id_b, 41).unwrap();
        assert!(store.latest_copy_before_image().unwrap().is_some());
        store.clear_copy_before_image(id_b, 42).unwrap();
        assert!(store.latest_copy_before_image().unwrap().is_none());
    }

    #[test]
    fn agent_reads_summary_counts_only_read_actions_in_window() {
        let dir = tempfile::tempdir().unwrap();
        let clock = FakeClock::new(10_000);
        let store = open_store(dir.path());
        store
            .record_agent_audit("codex", shelf_core::AgentAction::Search, None, None, &clock)
            .unwrap();
        clock.advance(1_000);
        store
            .record_agent_audit("codex", shelf_core::AgentAction::Get, None, None, &clock)
            .unwrap();
        store
            .record_agent_audit("claude", shelf_core::AgentAction::List, None, None, &clock)
            .unwrap();
        // Put is a write, not a read.
        store
            .record_agent_audit("claude", shelf_core::AgentAction::Put, None, None, &clock)
            .unwrap();
        let summary = store.agent_reads_summary(10_500).unwrap();
        assert_eq!(summary.total_reads, 2);
        assert_eq!(
            summary.per_agent,
            vec![("claude".to_owned(), 1), ("codex".to_owned(), 1)]
        );
        let all = store.agent_reads_summary(0).unwrap();
        assert_eq!(all.total_reads, 3);
        assert_eq!(all.per_agent[0], ("codex".to_owned(), 2));
    }

    #[test]
    fn clear_events_rotates_boot_epoch() {
        let dir = tempfile::tempdir().unwrap();
        let clock = FakeClock::new(10_000);
        let store = open_store(dir.path());
        let before = store.boot_epoch();
        store
            .record_trigger_event("shortcut", None, None, &clock)
            .unwrap();
        store.clear_events().unwrap();
        assert_ne!(store.boot_epoch(), before);
        assert_eq!(store.earliest_event_seq().unwrap(), None);
    }

    #[test]
    fn insert_capture_assigns_monotonic_stored_event_seq_when_enabled() {
        let dir = tempfile::tempdir().unwrap();
        let clock = FakeClock::new(1_766_586_000_000);
        let mut store = open_store(dir.path());
        store.set_emit_stored_events(true);

        let items1 = [vec![crate::RawRepresentation {
            uti: "public.utf8-plain-text".to_owned(),
            bytes: b"atomic event one".to_vec(),
        }]];
        let crate::IngestOutcome::Stored { item: item1, .. } = crate::ingest_clipboard_items(
            &mut store,
            &items1,
            None,
            &shelf_core::PrivacyPolicy::default(),
            &DeviceId::new("local:test"),
            &clock,
            &crate::IngestOptions::default(),
        )
        .unwrap() else {
            panic!("expected Stored");
        };
        let s1 = store.last_capture_seq().unwrap();

        clock.advance(100);
        let items2 = [vec![crate::RawRepresentation {
            uti: "public.utf8-plain-text".to_owned(),
            bytes: b"atomic event two".to_vec(),
        }]];
        let crate::IngestOutcome::Stored { item: item2, .. } = crate::ingest_clipboard_items(
            &mut store,
            &items2,
            None,
            &shelf_core::PrivacyPolicy::default(),
            &DeviceId::new("local:test"),
            &clock,
            &crate::IngestOptions::default(),
        )
        .unwrap() else {
            panic!("expected Stored");
        };
        let s2 = store.last_capture_seq().unwrap();
        assert!(s1 < s2);

        let events = store.events_after(0, 10).unwrap();
        assert_eq!(events.len(), 2);
        assert_eq!(events[0].seq, s1);
        assert_eq!(events[0].kind, EVENT_KIND_STORED);
        assert_eq!(events[0].item_id, Some(item1.id));
        assert_eq!(events[1].seq, s2);
        assert_eq!(events[1].item_id, Some(item2.id));
    }

    #[test]
    fn boot_epoch_persists_across_reopen_and_erase_clears_before_image_ref() {
        let dir = tempfile::tempdir().unwrap();
        let clock = FakeClock::new(1_766_586_000_000);
        let mut store = open_store(dir.path());
        let epoch1 = store.boot_epoch();

        // Store two clips and record clip1 as before-image for clip2.
        let mut ingest = |text: &[u8]| {
            clock.advance(100);
            let crate::IngestOutcome::Stored { item, .. } = crate::ingest_clipboard_items(
                &mut store,
                &[vec![crate::RawRepresentation {
                    uti: "public.utf8-plain-text".to_owned(),
                    bytes: text.to_vec(),
                }]],
                None,
                &shelf_core::PrivacyPolicy::default(),
                &DeviceId::new("local:test"),
                &clock,
                &crate::IngestOptions::default(),
            )
            .unwrap() else {
                panic!("expected Stored");
            };
            *item
        };
        let clip1 = ingest(b"secret-before-clip");
        let clip2 = ingest(b"after-clip");
        store
            .record_copy_before_image(clip1.id, clip2.id, 77, &clock)
            .unwrap();
        assert!(store.latest_copy_before_image().unwrap().is_some());

        // Reopening must preserve the persisted boot_epoch.
        drop(store);
        let mut reopened = open_store(dir.path());
        assert_eq!(reopened.boot_epoch(), epoch1);

        // Erasing clip1 must remove the before_image row referencing clip1 in detail JSON.
        let report = reopened.erase_item(clip1.id, &clock).unwrap();
        assert_eq!(report.erased, 1);
        assert_eq!(reopened.latest_copy_before_image().unwrap(), None);
    }

    #[test]
    fn boot_epoch_is_js_safe_for_init_rotation_and_legacy_migration() {
        let dir = tempfile::tempdir().unwrap();
        let store = open_store(dir.path());
        let initial = store.boot_epoch();
        assert!((1..=MAX_SAFE_BOOT_EPOCH).contains(&initial));

        // Rotating via clear_events keeps epoch in 1..=MAX_SAFE_BOOT_EPOCH and changes it.
        store.clear_events().unwrap();
        let rotated = store.boot_epoch();
        assert!((1..=MAX_SAFE_BOOT_EPOCH).contains(&rotated));
        assert_ne!(rotated, initial);

        // Persisted collision at MAX_SAFE_BOOT_EPOCH wraps safely into 1..=MAX_SAFE_BOOT_EPOCH.
        let wrapped = persist_cleared_epoch(&store.conn, MAX_SAFE_BOOT_EPOCH, 0).unwrap();
        assert!((1..=MAX_SAFE_BOOT_EPOCH).contains(&wrapped));
        assert_ne!(wrapped, MAX_SAFE_BOOT_EPOCH);

        // Legacy 64-bit epoch (> 2^53 - 1) migrates deterministically on reopen.
        let legacy: u64 = 14_604_667_854_627_079_126;
        assert!(legacy > MAX_SAFE_BOOT_EPOCH);
        let expected = (legacy & MAX_SAFE_BOOT_EPOCH).max(1);
        store
            .conn
            .execute(
                "INSERT OR REPLACE INTO settings (key, value_json) VALUES (?1, ?2)",
                params![
                    SETTING_EVENT_BOOT_EPOCH,
                    serde_json::to_string(&legacy).unwrap()
                ],
            )
            .unwrap();
        drop(store);

        let migrated = open_store(dir.path());
        assert_eq!(migrated.boot_epoch(), expected);
        assert!((1..=MAX_SAFE_BOOT_EPOCH).contains(&migrated.boot_epoch()));
        let persisted: String = migrated
            .conn
            .query_row(
                "SELECT value_json FROM settings WHERE key = ?1",
                params![SETTING_EVENT_BOOT_EPOCH],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(serde_json::from_str::<u64>(&persisted).unwrap(), expected);
        drop(migrated);

        let reopened = open_store(dir.path());
        assert_eq!(reopened.boot_epoch(), expected);
    }

    #[test]
    fn events_for_item_orders_newest_first_and_excludes_before_images() {
        let dir = tempfile::tempdir().unwrap();
        let clock = FakeClock::new(100_000);
        let store = open_store(dir.path());
        let id_a = ItemId::from_unix_ms(100_001, [1; 10]);
        let id_b = ItemId::from_unix_ms(100_002, [2; 10]);

        store
            .record_event_returning_seq(&ClipEvent {
                at_ms: 1_000,
                item_id: Some(id_a),
                kind: ClipEventKind::Copied,
                app_bundle_id: Some("com.apple.Safari".to_owned()),
                app_name: Some("Safari".to_owned()),
                detail: None,
            })
            .unwrap();
        store
            .record_copy_before_image(id_b, id_a, 9, &clock)
            .unwrap();
        store
            .record_event_returning_seq(&ClipEvent {
                at_ms: 2_000,
                item_id: Some(id_b),
                kind: ClipEventKind::Pasted,
                app_bundle_id: Some("dev.zed.Zed".to_owned()),
                app_name: Some("Zed".to_owned()),
                detail: Some("other".to_owned()),
            })
            .unwrap();
        store
            .record_event_returning_seq(&ClipEvent {
                at_ms: 3_000,
                item_id: Some(id_a),
                kind: ClipEventKind::Pasted,
                app_bundle_id: Some("com.apple.Terminal".to_owned()),
                app_name: Some("Terminal".to_owned()),
                detail: Some("pasted".to_owned()),
            })
            .unwrap();
        store
            .record_kind_event(4_000, Some(id_a), EVENT_KIND_STORED, Some("Safari"), None)
            .unwrap();

        let rows = store.events_for_item(id_a, 10).unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].kind, ClipEventKind::Pasted);
        assert_eq!(rows[0].app_name.as_deref(), Some("Terminal"));
        assert_eq!(rows[0].detail.as_deref(), Some("pasted"));
        assert_eq!(rows[1].kind, ClipEventKind::Copied);
        assert_eq!(rows[1].app_name.as_deref(), Some("Safari"));

        let durable = store.durable_events_for_item(id_a, 10).unwrap();
        assert_eq!(durable.len(), 3);
        assert_eq!(durable[0].kind, EVENT_KIND_STORED);
        assert_eq!(durable[1].kind, EVENT_KIND_PASTED);
        assert_eq!(durable[2].kind, EVENT_KIND_COPIED);
    }

    #[test]
    fn events_for_item_filters_non_lifecycle_kinds_before_limit() {
        let dir = tempfile::tempdir().unwrap();
        let clock = FakeClock::new(100_000);
        let store = open_store(dir.path());
        let id = ItemId::from_unix_ms(100_001, [7; 10]);

        store
            .record_event_returning_seq(&ClipEvent {
                at_ms: 1_000,
                item_id: Some(id),
                kind: ClipEventKind::Pasted,
                app_bundle_id: Some("dev.zed.Zed".to_owned()),
                app_name: Some("Zed".to_owned()),
                detail: Some("first".to_owned()),
            })
            .unwrap();
        store
            .record_event_returning_seq(&ClipEvent {
                at_ms: 2_000,
                item_id: Some(id),
                kind: ClipEventKind::Pasted,
                app_bundle_id: Some("com.apple.Terminal".to_owned()),
                app_name: Some("Terminal".to_owned()),
                detail: Some("second".to_owned()),
            })
            .unwrap();

        // Insert 5 newer trigger/stored rows that must not shadow the 2 pasted events.
        for i in 0..3 {
            clock.set(3_000 + i * 100);
            store
                .record_trigger_event("popclip", Some(id), Some("codex"), &clock)
                .unwrap();
        }
        for i in 0..2 {
            store
                .record_kind_event(
                    4_000 + i * 100,
                    Some(id),
                    EVENT_KIND_STORED,
                    Some("Safari"),
                    Some("com.apple.Safari"),
                )
                .unwrap();
        }

        let rows = store.events_for_item(id, 2).unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].kind, ClipEventKind::Pasted);
        assert_eq!(rows[0].detail.as_deref(), Some("second"));
        assert_eq!(rows[1].kind, ClipEventKind::Pasted);
        assert_eq!(rows[1].detail.as_deref(), Some("first"));

        // `where_events_for_item` keeps `stored` without leaking `actor_name` into `app_bundle_id`.
        let where_rows = store.where_events_for_item(id, 4).unwrap();
        assert_eq!(where_rows.len(), 4);
        assert_eq!(where_rows[0].kind, EVENT_KIND_STORED);
        assert_eq!(where_rows[0].app_bundle_id, None);
        assert_eq!(where_rows[1].kind, EVENT_KIND_STORED);
        assert_eq!(where_rows[1].app_bundle_id, None);
        assert_eq!(where_rows[2].kind, EVENT_KIND_PASTED);
        assert_eq!(
            where_rows[2].app_bundle_id.as_deref(),
            Some("com.apple.Terminal")
        );
        assert_eq!(where_rows[3].kind, EVENT_KIND_PASTED);
        assert!(where_rows[0].seq > where_rows[1].seq);
    }

    #[test]
    fn boot_epoch_cas_migration_and_zero_repair() {
        let dir = tempfile::tempdir().unwrap();
        let store = open_store(dir.path());

        // Simulate a concurrent clear_events() winning before a legacy CAS migration writes.
        let legacy: u64 = 14_604_667_854_627_079_126;
        let legacy_raw = serde_json::to_string(&legacy).unwrap();
        let winner: u64 = 42_424_242;
        store
            .conn
            .execute(
                "INSERT OR REPLACE INTO settings (key, value_json) VALUES (?1, ?2)",
                params![
                    SETTING_EVENT_BOOT_EPOCH,
                    serde_json::to_string(&winner).unwrap()
                ],
            )
            .unwrap();
        assert!(
            !cas_update_boot_epoch(&store.conn, &legacy_raw, clamp_boot_epoch(legacy)).unwrap(),
            "stale CAS migration must not overwrite winning epoch"
        );
        assert_eq!(load_or_init_boot_epoch(&store.conn).unwrap(), winner);

        // Corrupted "0" row is repaired once via CAS and persists identically across reopens.
        store
            .conn
            .execute(
                "INSERT OR REPLACE INTO settings (key, value_json) VALUES (?1, ?2)",
                params![SETTING_EVENT_BOOT_EPOCH, "0"],
            )
            .unwrap();
        drop(store);

        let repaired = open_store(dir.path());
        let epoch1 = repaired.boot_epoch();
        assert!((1..=MAX_SAFE_BOOT_EPOCH).contains(&epoch1));
        let raw_after: String = repaired
            .conn
            .query_row(
                "SELECT value_json FROM settings WHERE key = ?1",
                params![SETTING_EVENT_BOOT_EPOCH],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(serde_json::from_str::<u64>(&raw_after).unwrap(), epoch1);
        drop(repaired);

        let reopened = open_store(dir.path());
        assert_eq!(reopened.boot_epoch(), epoch1);
    }

    #[test]
    fn search_miss_never_leaks_into_durable_or_push_events() {
        const SECRET_QUERY: &str = "PRIVATE_MISS_QUERY_999";
        let dir = tempfile::tempdir().unwrap();
        let clock = FakeClock::new(1_766_586_000_000);
        let mut store = open_store(dir.path());

        let crate::IngestOutcome::Stored { item, .. } = crate::ingest_clipboard_items(
            &mut store,
            &[vec![crate::RawRepresentation {
                uti: "public.utf8-plain-text".to_owned(),
                bytes: b"invoice receipt clip".to_vec(),
            }]],
            None,
            &shelf_core::PrivacyPolicy::default(),
            &DeviceId::new("local:test"),
            &clock,
            &crate::IngestOptions::default(),
        )
        .unwrap() else {
            panic!("expected Stored");
        };

        assert!(
            store
                .record_search_miss(SECRET_QUERY, item.id, clock.now_unix_ms())
                .unwrap()
        );

        // No subscriber-visible events exist yet.
        assert_eq!(store.earliest_event_seq().unwrap(), None);
        assert!(store.events_after(0, 50).unwrap().is_empty());
        assert!(store.recent_durable_events(50).unwrap().is_empty());
        assert!(
            store
                .durable_events_for_item(item.id, 50)
                .unwrap()
                .is_empty()
        );
        assert!(store.events_for_item(item.id, 50).unwrap().is_empty());
        assert!(store.where_events_for_item(item.id, 50).unwrap().is_empty());

        // Add a normal public event and confirm the secret search_miss is still excluded.
        let public_seq = store
            .record_kind_event(
                clock.advance(100),
                Some(item.id),
                EVENT_KIND_COPIED_OUT,
                Some("app"),
                None,
            )
            .unwrap();
        assert_eq!(store.earliest_event_seq().unwrap(), Some(public_seq));
        let after = store.events_after(0, 50).unwrap();
        assert_eq!(after.len(), 1);
        assert_eq!(after[0].seq, public_seq);
        assert!(!format!("{after:?}").contains(SECRET_QUERY));

        let recent = store.recent_durable_events(50).unwrap();
        assert_eq!(recent.len(), 1);
        assert!(!format!("{recent:?}").contains(SECRET_QUERY));

        let durable_item = store.durable_events_for_item(item.id, 50).unwrap();
        assert_eq!(durable_item.len(), 1);
        assert!(!format!("{durable_item:?}").contains(SECRET_QUERY));

        let ev_item = store.events_for_item(item.id, 50).unwrap();
        assert_eq!(ev_item.len(), 1);
        assert!(!format!("{ev_item:?}").contains(SECRET_QUERY));

        let where_item = store.where_events_for_item(item.id, 50).unwrap();
        assert_eq!(where_item.len(), 1);
        assert!(!format!("{where_item:?}").contains(SECRET_QUERY));

        // Local search-miss reader still returns the pair.
        let misses = store.list_search_misses(10).unwrap();
        assert_eq!(misses.len(), 1);
        assert_eq!(misses[0].query, SECRET_QUERY);
        assert_eq!(misses[0].item_id, item.id);
    }

    #[test]
    fn remote_sync_insert_recency_bump_and_tombstone_emit_durable_events() {
        use shelf_protocol::{
            ClipItem, ContentHash, ContentKind, Hlc, ItemDetails, SourceAppMeta, SyncOp,
            SyncOpKind, TextMeta,
        };

        let dir = tempfile::tempdir().unwrap();
        let mut store = open_store(dir.path());
        let clock = FakeClock::new(1_766_800_000_000);
        let peer = DeviceId::new("mac:remote");
        let item_id = ItemId::from_unix_ms(1_766_799_990_000, [1; 10]);
        let mut item = ClipItem {
            id: item_id,
            content_hash: ContentHash([0x42; 32]),
            kind: ContentKind::Text,
            created_at_ms: 1_766_799_990_000,
            updated_at_ms: 1_766_799_990_000,
            deleted_at_ms: None,
            is_saved: false,
            is_local_only: false,
            title: Some("Remote clip".to_owned()),
            preview_text: "hello from remote".to_owned(),
            search_text: "hello from remote".to_owned(),
            source_app: Some(SourceAppMeta {
                bundle_id: "com.apple.Safari".to_owned(),
                name: "Safari".to_owned(),
                accent_argb: None,
                icon_hash: None,
            }),
            source_url: None,
            origin_device: peer.clone(),
            representations: Vec::new(),
            details: ItemDetails::Text(TextMeta {
                char_count: 17,
                word_count: 3,
                line_count: 1,
                token_hint: None,
            }),
        };

        let insert_op = SyncOp {
            op_id: ItemId::from_unix_ms(1_766_799_990_000, [2; 10]),
            hlc: Hlc::new(1_766_799_990_000, 1, peer.clone()),
            item_id,
            kind: SyncOpKind::InsertItem {
                item: Box::new(item.clone()),
            },
        };
        let outcome = store
            .apply_remote_sync_ops_batch(&[(1, insert_op.clone())], &[], &clock)
            .unwrap();
        assert_eq!(outcome.applied, 1);

        let after_insert = store.events_after(0, 20).unwrap();
        assert_eq!(after_insert.len(), 1);
        assert_eq!(after_insert[0].kind, EVENT_KIND_STORED);
        assert_eq!(after_insert[0].item_id, Some(item_id));
        assert_eq!(after_insert[0].source.as_deref(), Some("Safari"));
        assert_eq!(after_insert[0].actor_name, None);
        assert_eq!(after_insert[0].detail.as_deref(), Some("remote_sync"));
        let seq1 = after_insert[0].seq;

        // Replaying the exact same InsertItem without recency bump emits no duplicate event.
        store
            .apply_remote_sync_ops_batch(&[(2, insert_op)], &[], &clock)
            .unwrap();
        assert!(store.events_after(seq1, 20).unwrap().is_empty());

        // Bumping recency on an existing item via InsertItem emits another stored event.
        item.updated_at_ms = 1_766_800_005_000;
        let bump_op = SyncOp {
            op_id: ItemId::from_unix_ms(1_766_800_005_000, [3; 10]),
            hlc: Hlc::new(1_766_800_005_000, 1, peer.clone()),
            item_id,
            kind: SyncOpKind::InsertItem {
                item: Box::new(item),
            },
        };
        store
            .apply_remote_sync_ops_batch(&[(3, bump_op)], &[], &clock)
            .unwrap();
        let after_bump = store.events_after(seq1, 20).unwrap();
        assert_eq!(after_bump.len(), 1);
        assert_eq!(after_bump[0].kind, EVENT_KIND_STORED);
        assert_eq!(after_bump[0].item_id, Some(item_id));
        assert_eq!(after_bump[0].detail.as_deref(), Some("remote_sync"));
        let seq2 = after_bump[0].seq;

        // Remote tombstone erasing a live item emits an erased event that survives cleanup.
        clock.advance(10_000);
        let tombstone_op = SyncOp {
            op_id: ItemId::from_unix_ms(1_766_800_010_000, [4; 10]),
            hlc: Hlc::new(1_766_800_010_000, 1, peer),
            item_id,
            kind: SyncOpKind::TombstoneItem {
                deleted_at_ms: 1_766_800_010_000,
            },
        };
        let del_outcome = store
            .apply_remote_sync_ops_batch(&[(4, tombstone_op)], &[], &clock)
            .unwrap();
        assert_eq!(del_outcome.applied, 1);

        let after_del = store.events_after(seq2, 20).unwrap();
        assert_eq!(after_del.len(), 1);
        assert_eq!(after_del[0].kind, EVENT_KIND_ERASED);
        assert_eq!(after_del[0].item_id, Some(item_id));
        assert_eq!(after_del[0].detail.as_deref(), Some("remote_sync"));
    }

    #[test]
    fn remote_sync_used_emits_stored_and_bulk_batches_skip_event_flood() {
        use shelf_protocol::{
            ClipItem, ContentHash, ContentKind, Hlc, ItemDetails, SourceAppMeta, SyncOp,
            SyncOpKind, TextMeta,
        };

        let dir = tempfile::tempdir().unwrap();
        let mut store = open_store(dir.path());
        let clock = FakeClock::new(1_766_800_000_000);
        let peer = DeviceId::new("mac:remote");
        let item_id = ItemId::from_unix_ms(1_766_799_990_000, [11; 10]);
        let item = ClipItem {
            id: item_id,
            content_hash: ContentHash([0x55; 32]),
            kind: ContentKind::Text,
            created_at_ms: 1_766_799_990_000,
            updated_at_ms: 1_766_799_990_000,
            deleted_at_ms: None,
            is_saved: false,
            is_local_only: false,
            title: Some("Used remote clip".to_owned()),
            preview_text: "hello used".to_owned(),
            search_text: "hello used".to_owned(),
            source_app: Some(SourceAppMeta {
                bundle_id: "com.apple.Notes".to_owned(),
                name: "Notes".to_owned(),
                accent_argb: None,
                icon_hash: None,
            }),
            source_url: None,
            origin_device: peer.clone(),
            representations: Vec::new(),
            details: ItemDetails::Text(TextMeta {
                char_count: 10,
                word_count: 2,
                line_count: 1,
                token_hint: None,
            }),
        };

        let insert_op = SyncOp {
            op_id: ItemId::from_unix_ms(1_766_799_990_000, [12; 10]),
            hlc: Hlc::new(1_766_799_990_000, 1, peer.clone()),
            item_id,
            kind: SyncOpKind::InsertItem {
                item: Box::new(item),
            },
        };
        store
            .apply_remote_sync_ops_batch(&[(1, insert_op)], &[], &clock)
            .unwrap();
        let after_insert = store.events_after(0, 20).unwrap();
        assert_eq!(after_insert.len(), 1);
        let seq1 = after_insert[0].seq;

        let used_op = SyncOp {
            op_id: ItemId::from_unix_ms(1_766_800_020_000, [13; 10]),
            hlc: Hlc::new(1_766_800_020_000, 1, peer.clone()),
            item_id,
            kind: SyncOpKind::Used {
                at_ms: 1_766_800_020_000,
            },
        };
        store
            .apply_remote_sync_ops_batch(&[(2, used_op)], &[], &clock)
            .unwrap();
        let after_used = store.events_after(seq1, 20).unwrap();
        assert_eq!(after_used.len(), 1);
        assert_eq!(after_used[0].kind, EVENT_KIND_STORED);
        assert_eq!(after_used[0].item_id, Some(item_id));
        assert_eq!(after_used[0].source.as_deref(), Some("Notes"));
        assert_eq!(after_used[0].actor_name, None);
        assert_eq!(after_used[0].detail.as_deref(), Some("remote_sync"));
        let seq2 = after_used[0].seq;

        // A bulk batch > 32 ops applies items without flooding clip_events.
        let mut bulk_ops = Vec::new();
        for i in 0u8..33 {
            let id =
                ItemId::from_unix_ms(1_766_800_030_000 + u64::from(i), [i.wrapping_add(30); 10]);
            let bulk_item = ClipItem {
                id,
                content_hash: ContentHash([i.wrapping_add(100); 32]),
                kind: ContentKind::Text,
                created_at_ms: 1_766_800_030_000,
                updated_at_ms: 1_766_800_030_000,
                deleted_at_ms: None,
                is_saved: false,
                is_local_only: false,
                title: None,
                preview_text: format!("bulk {i}"),
                search_text: format!("bulk {i}"),
                source_app: None,
                source_url: None,
                origin_device: peer.clone(),
                representations: Vec::new(),
                details: ItemDetails::Text(TextMeta {
                    char_count: 6,
                    word_count: 2,
                    line_count: 1,
                    token_hint: None,
                }),
            };
            bulk_ops.push((
                100 + i64::from(i),
                SyncOp {
                    op_id: ItemId::from_unix_ms(
                        1_766_800_030_000 + u64::from(i),
                        [i.wrapping_add(80); 10],
                    ),
                    hlc: Hlc::new(1_766_800_030_000, u16::from(i), peer.clone()),
                    item_id: id,
                    kind: SyncOpKind::InsertItem {
                        item: Box::new(bulk_item),
                    },
                },
            ));
        }
        let bulk_outcome = store
            .apply_remote_sync_ops_batch(&bulk_ops, &[], &clock)
            .unwrap();
        assert_eq!(bulk_outcome.applied, 33);
        assert!(store.events_after(seq2, 50).unwrap().is_empty());
    }

    #[test]
    fn filtered_event_queries_apply_kind_and_source_before_limit() {
        let dir = tempfile::tempdir().unwrap();
        let clock = FakeClock::new(1_766_800_000_000);
        let store = open_store(dir.path());

        let first = store
            .record_trigger_event("ask_agent", None, Some("phone"), &clock)
            .unwrap();
        clock.advance(10);
        store
            .record_trigger_event("translate", None, Some("phone"), &clock)
            .unwrap();
        clock.advance(10);
        let second = store
            .record_trigger_event("ask_agent", None, Some("phone"), &clock)
            .unwrap();
        // Add >64 unrelated events after `second` to exercise multi-page backward scan.
        for i in 0..70u64 {
            clock.advance(1);
            store
                .record_kind_event(
                    clock.now_unix_ms() + i,
                    None,
                    EVENT_KIND_PASTED,
                    Some("notes"),
                    None,
                )
                .unwrap();
        }

        let latest_ask = store
            .recent_durable_events_filtered(Some("trigger"), Some("ASK_AGENT"), 1)
            .unwrap();
        assert_eq!(latest_ask.len(), 1);
        assert_eq!(latest_ask[0].seq, second.seq);

        let after_ask = store
            .events_after_filtered(first.seq, Some("trigger"), Some("ask_agent"), 1)
            .unwrap();
        assert_eq!(after_ask.len(), 1);
        assert_eq!(after_ask[0].seq, second.seq);

        // Source-only filter also scans past non-matching triggers.
        let latest_translate = store
            .recent_durable_events_filtered(None, Some("translate"), 1)
            .unwrap();
        assert_eq!(latest_translate.len(), 1);
        assert_eq!(latest_translate[0].source.as_deref(), Some("translate"));
    }
}
