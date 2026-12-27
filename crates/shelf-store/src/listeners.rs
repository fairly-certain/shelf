//! Cross-process trigger listener registry backed by the rowid `trigger_listeners` SQLite table.
//!
//! External agents, `shelf wait`, and `shelf events --follow` register short-lived leases here
//! so phone clients (`GET /me`, `POST /trigger`) see an honest picture of whether any listener
//! is actually waiting for triggers. Phone projections use [`PublicTriggerListener`] to avoid
//! exposing host PIDs, host IDs, or internal listener IDs.

use rusqlite::{Connection, OptionalExtension, Transaction, TransactionBehavior, params};
use serde::{Deserialize, Serialize};
use shelf_core::{AgentPolicy, Clock};
use shelf_protocol::ItemId;

use crate::StoreError;
use crate::db::{ShelfStore, lossy_text, to_i64};
use crate::events::{DurableEvent, record_trigger_event_in_tx};
use crate::inbox::{InboxCapability, verify_inbox_token_on_conn};
use crate::read_projection::ItemReadStatus;

/// Default TTL in seconds when callers pass `0`.
pub const DEFAULT_LISTENER_TTL_SECS: u64 = 300;
/// Minimum allowed TTL in seconds for registered listeners.
pub const MIN_LISTENER_TTL_SECS: u64 = 15;
/// Maximum allowed TTL in seconds for registered listeners.
pub const MAX_LISTENER_TTL_SECS: u64 = 3_600;
/// Lease TTL in seconds used automatically by `wait` and `events --follow`.
pub const AUTO_WAIT_LISTENER_TTL_SECS: u64 = 75;
/// Maximum character length of a listener's human-readable name.
pub const MAX_LISTENER_NAME_CHARS: usize = 64;
/// Maximum character length of an explicit listener ID.
pub const MAX_LISTENER_ID_CHARS: usize = 64;
/// Maximum number of action tokens stored on one listener.
pub const MAX_LISTENER_ACTIONS: usize = 16;
/// Maximum character length of one action token.
pub const MAX_LISTENER_ACTION_CHARS: usize = 48;
/// Maximum number of active (non-expired) listeners retained in SQLite.
pub const MAX_ACTIVE_LISTENERS: usize = 64;

/// Persisted trigger listener lease row.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TriggerListenerRecord {
    /// Internal SQLite rowid sequence for ownership-checked renewal and cleanup.
    #[serde(skip_serializing, default)]
    pub seq: i64,
    pub listener_id: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub actions: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pid: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host: Option<String>,
    pub registered_at_ms: u64,
    pub heartbeat_at_ms: u64,
    pub expires_at_ms: u64,
}

/// Minimal, privacy-safe projection exposed to authenticated phone inbox clients.
///
/// Intentionally omits `listener_id`, `pid`, and `host`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PublicTriggerListener {
    pub name: String,
    pub actions: Vec<String>,
}

impl From<&TriggerListenerRecord> for PublicTriggerListener {
    fn from(rec: &TriggerListenerRecord) -> Self {
        Self {
            name: rec.name.clone(),
            actions: rec.actions.clone(),
        }
    }
}

/// Outcome of [`ShelfStore::register_trigger_listener`] and
/// [`ShelfStore::register_auto_trigger_listener`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RegisterListenerOutcome {
    Registered(TriggerListenerRecord),
    CapacityFull,
    InvalidInput(String),
}

/// Outcome of [`ShelfStore::unregister_trigger_listener_unambiguous`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UnregisterListenerOutcome {
    Removed(usize),
    NotFound,
    Ambiguous(Vec<TriggerListenerRecord>),
}

/// Outcome of [`ShelfStore::record_inbox_trigger`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AtomicInboxTriggerOutcome {
    TokenRevoked,
    ItemNotFound,
    NoListener,
    Recorded {
        event: Box<DurableEvent>,
        active_listeners: Vec<PublicTriggerListener>,
    },
}

/// Validates and trims a listener's human-readable name.
pub fn validate_listener_name(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("listener name must not be empty".to_owned());
    }
    if trimmed.chars().any(char::is_control) {
        return Err("listener name must not contain control characters".to_owned());
    }
    if trimmed.chars().count() > MAX_LISTENER_NAME_CHARS {
        return Err(format!(
            "listener name must be at most {MAX_LISTENER_NAME_CHARS} characters"
        ));
    }
    Ok(trimmed.to_owned())
}

/// Validates and trims an explicit listener ID (`[A-Za-z0-9_-]`, `<= 64` chars).
pub fn validate_listener_id(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("listener id must not be empty".to_owned());
    }
    if trimmed.chars().count() > MAX_LISTENER_ID_CHARS {
        return Err(format!(
            "listener id must be at most {MAX_LISTENER_ID_CHARS} characters"
        ));
    }
    if !trimmed
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    {
        return Err("listener id must contain only ASCII letters, digits, '_', or '-'".to_owned());
    }
    if trimmed.len() >= 5 && trimmed[..5].eq_ignore_ascii_case("auto_") {
        return Err("listener id prefix 'auto_' is reserved for automatic leases".to_owned());
    }
    Ok(trimmed.to_owned())
}

/// Validates, normalises (trim + lowercase), sorts, and deduplicates listener action tokens.
pub fn validate_listener_actions(raw: &[String]) -> Result<Vec<String>, String> {
    let mut actions = Vec::with_capacity(raw.len());
    for entry in raw {
        let norm = entry.trim().to_ascii_lowercase();
        if norm.is_empty() {
            return Err("listener action must not be empty".to_owned());
        }
        if norm.len() > MAX_LISTENER_ACTION_CHARS {
            return Err(format!(
                "listener action must be at most {MAX_LISTENER_ACTION_CHARS} characters"
            ));
        }
        if !norm
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'-')
        {
            return Err(format!(
                "listener action {norm:?} must contain only ASCII lowercase letters, digits, '_', or '-'"
            ));
        }
        actions.push(norm);
    }
    actions.sort();
    actions.dedup();
    if actions.len() > MAX_LISTENER_ACTIONS {
        return Err(format!(
            "listener may specify at most {MAX_LISTENER_ACTIONS} actions"
        ));
    }
    Ok(actions)
}

const fn clamp_ttl_secs(ttl_secs: u64) -> u64 {
    if ttl_secs == 0 {
        DEFAULT_LISTENER_TTL_SECS
    } else if ttl_secs < MIN_LISTENER_TTL_SECS {
        MIN_LISTENER_TTL_SECS
    } else if ttl_secs > MAX_LISTENER_TTL_SECS {
        MAX_LISTENER_TTL_SECS
    } else {
        ttl_secs
    }
}

fn next_prefixed_listener_id(conn: &Connection, prefix: &str) -> Result<String, StoreError> {
    let bytes: Vec<u8> = conn.query_row("SELECT randomblob(8)", [], |r| r.get(0))?;
    let mut out = String::with_capacity(prefix.len() + 16);
    out.push_str(prefix);
    const HEX: &[u8; 16] = b"0123456789abcdef";
    for b in bytes {
        out.push(HEX[usize::from(b >> 4)] as char);
        out.push(HEX[usize::from(b & 0x0f)] as char);
    }
    Ok(out)
}

fn next_listener_id(conn: &Connection) -> Result<String, StoreError> {
    next_prefixed_listener_id(conn, "lst_")
}

fn next_auto_listener_id(conn: &Connection) -> Result<String, StoreError> {
    next_prefixed_listener_id(conn, "auto_")
}

enum ListenerIdMode<'a> {
    Explicit(&'a str),
    Generated,
    Auto,
}

fn row_to_listener(row: &rusqlite::Row<'_>) -> rusqlite::Result<TriggerListenerRecord> {
    let listener_id = lossy_text(row, 0)?;
    let name = lossy_text(row, 1)?;
    let actions_json: Option<String> = row.get(2)?;
    let actions = actions_json
        .as_deref()
        .and_then(|raw| serde_json::from_str::<Vec<String>>(raw).ok())
        .unwrap_or_default();
    let pid_raw: Option<i64> = row.get(3)?;
    let pid = pid_raw.and_then(|p| u32::try_from(p).ok());
    let host: Option<String> = row.get(4)?;
    let registered_at_ms = u64::try_from(row.get::<_, i64>(5)?).unwrap_or(0);
    let heartbeat_at_ms = u64::try_from(row.get::<_, i64>(6)?).unwrap_or(0);
    let expires_at_ms = u64::try_from(row.get::<_, i64>(7)?).unwrap_or(0);
    let seq: i64 = row.get(8)?;
    Ok(TriggerListenerRecord {
        seq,
        listener_id,
        name,
        actions,
        pid,
        host,
        registered_at_ms,
        heartbeat_at_ms,
        expires_at_ms,
    })
}

fn list_active_listeners_in_tx(
    conn: &Connection,
    action: Option<&str>,
    now_ms: u64,
) -> Result<Vec<TriggerListenerRecord>, StoreError> {
    let mut stmt = conn.prepare_cached(
        "SELECT listener_id, name, actions_json, pid, host,
                registered_at_ms, heartbeat_at_ms, expires_at_ms, seq
         FROM trigger_listeners
         WHERE expires_at_ms > ?1
         ORDER BY registered_at_ms ASC, seq ASC",
    )?;
    let rows = stmt.query_map(params![to_i64(now_ms)], row_to_listener)?;
    let mut out = Vec::new();
    for row in rows {
        let rec = row?;
        if let Some(act) = action
            && !rec.actions.is_empty()
            && !rec.actions.iter().any(|a| a.eq_ignore_ascii_case(act))
        {
            continue;
        }
        out.push(rec);
    }
    Ok(out)
}

impl ShelfStore {
    fn register_trigger_listener_inner(
        &self,
        id_mode: ListenerIdMode<'_>,
        name: &str,
        actions: &[String],
        ttl_secs: u64,
        pid: Option<u32>,
        clock: &dyn Clock,
    ) -> Result<RegisterListenerOutcome, StoreError> {
        let clean_name = match validate_listener_name(name) {
            Ok(v) => v,
            Err(msg) => return Ok(RegisterListenerOutcome::InvalidInput(msg)),
        };
        let clean_actions = match validate_listener_actions(actions) {
            Ok(v) => v,
            Err(msg) => return Ok(RegisterListenerOutcome::InvalidInput(msg)),
        };
        let explicit_id = match id_mode {
            ListenerIdMode::Explicit(raw) => match validate_listener_id(raw) {
                Ok(v) => Some(Ok(v)),
                Err(msg) => return Ok(RegisterListenerOutcome::InvalidInput(msg)),
            },
            ListenerIdMode::Generated => None,
            ListenerIdMode::Auto => Some(Err(())),
        };
        let clamped_ttl = clamp_ttl_secs(ttl_secs);
        let actions_json = if clean_actions.is_empty() {
            None
        } else {
            Some(serde_json::to_string(&clean_actions)?)
        };
        let host = self.device_id.as_str();

        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        // Sample wall clock after acquiring the write lock so expiry ordering is linearisable.
        let now_ms = clock.now_unix_ms();
        let expires_at_ms = now_ms.saturating_add(clamped_ttl.saturating_mul(1_000));
        tx.prepare_cached("DELETE FROM trigger_listeners WHERE expires_at_ms <= ?1")?
            .execute(params![to_i64(now_ms)])?;

        let id = match explicit_id {
            Some(Ok(v)) => v,
            Some(Err(())) => next_auto_listener_id(&tx)?,
            None => next_listener_id(&tx)?,
        };

        let existing: Option<i64> = tx
            .prepare_cached(
                "SELECT registered_at_ms FROM trigger_listeners WHERE listener_id = ?1",
            )?
            .query_row(params![id], |r| r.get(0))
            .optional()?;

        if existing.is_none() {
            let active_count: i64 = tx
                .prepare_cached("SELECT count(*) FROM trigger_listeners")?
                .query_row([], |r| r.get(0))?;
            if active_count >= MAX_ACTIVE_LISTENERS as i64 {
                tx.commit()?;
                return Ok(RegisterListenerOutcome::CapacityFull);
            }
        }

        let pid_sql = pid.map(i64::from);
        tx.prepare_cached(
            "INSERT INTO trigger_listeners (
                 listener_id, name, actions_json, pid, host,
                 registered_at_ms, heartbeat_at_ms, expires_at_ms
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?6, ?7)
             ON CONFLICT(listener_id) DO UPDATE SET
                 name            = excluded.name,
                 actions_json    = excluded.actions_json,
                 pid             = excluded.pid,
                 host            = excluded.host,
                 heartbeat_at_ms = max(trigger_listeners.heartbeat_at_ms, excluded.heartbeat_at_ms),
                 expires_at_ms   = excluded.expires_at_ms",
        )?
        .execute(params![
            id,
            clean_name,
            actions_json,
            pid_sql,
            host,
            to_i64(now_ms),
            to_i64(expires_at_ms),
        ])?;

        let (seq, committed_registered_ms, committed_heartbeat_ms, committed_expires_ms): (
            i64,
            i64,
            i64,
            i64,
        ) = tx
            .prepare_cached(
                "SELECT seq, registered_at_ms, heartbeat_at_ms, expires_at_ms
                 FROM trigger_listeners
                 WHERE listener_id = ?1",
            )?
            .query_row(params![id], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
            })?;
        tx.commit()?;

        Ok(RegisterListenerOutcome::Registered(TriggerListenerRecord {
            seq,
            listener_id: id,
            name: clean_name,
            actions: clean_actions,
            pid,
            host: Some(host.to_owned()),
            registered_at_ms: u64::try_from(committed_registered_ms).unwrap_or(now_ms),
            heartbeat_at_ms: u64::try_from(committed_heartbeat_ms).unwrap_or(now_ms),
            expires_at_ms: u64::try_from(committed_expires_ms).unwrap_or(expires_at_ms),
        }))
    }

    /// Registers or refreshes a trigger listener lease inside a single `BEGIN IMMEDIATE`
    /// transaction, pruning expired rows first and enforcing [`MAX_ACTIVE_LISTENERS`].
    pub fn register_trigger_listener(
        &self,
        listener_id: Option<&str>,
        name: &str,
        actions: &[String],
        ttl_secs: u64,
        pid: Option<u32>,
        clock: &dyn Clock,
    ) -> Result<RegisterListenerOutcome, StoreError> {
        let mode = match listener_id {
            Some(raw) => ListenerIdMode::Explicit(raw),
            None => ListenerIdMode::Generated,
        };
        self.register_trigger_listener_inner(mode, name, actions, ttl_secs, pid, clock)
    }

    /// Registers an automatic lease under the reserved `auto_` ID prefix so explicit CLI callers
    /// cannot hijack or overwrite an active automatic waiter lease.
    pub fn register_auto_trigger_listener(
        &self,
        name: &str,
        actions: &[String],
        ttl_secs: u64,
        pid: Option<u32>,
        clock: &dyn Clock,
    ) -> Result<RegisterListenerOutcome, StoreError> {
        self.register_trigger_listener_inner(
            ListenerIdMode::Auto,
            name,
            actions,
            ttl_secs,
            pid,
            clock,
        )
    }

    /// Renews an active (non-expired) listener's heartbeat and expiry timestamps inside a
    /// `BEGIN IMMEDIATE` transaction, keeping timestamps monotonic across clock jitter.
    pub fn heartbeat_trigger_listener(
        &self,
        listener_id: &str,
        ttl_secs: u64,
        clock: &dyn Clock,
    ) -> Result<bool, StoreError> {
        let clamped_ttl = clamp_ttl_secs(ttl_secs);
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        let now_ms = clock.now_unix_ms();
        let expires_at_ms = now_ms.saturating_add(clamped_ttl.saturating_mul(1_000));
        let changed = tx
            .prepare_cached(
                "UPDATE trigger_listeners
                 SET heartbeat_at_ms = max(heartbeat_at_ms, ?1),
                     expires_at_ms   = max(expires_at_ms, ?2)
                 WHERE listener_id = ?3 AND expires_at_ms > ?1",
            )?
            .execute(params![to_i64(now_ms), to_i64(expires_at_ms), listener_id])?;
        tx.commit()?;
        Ok(changed > 0)
    }

    /// Like [`Self::heartbeat_trigger_listener`], but updates only when the row still matches
    /// the original lease `expected_seq`.
    pub fn heartbeat_trigger_listener_owned(
        &self,
        listener_id: &str,
        expected_seq: i64,
        ttl_secs: u64,
        clock: &dyn Clock,
    ) -> Result<bool, StoreError> {
        let clamped_ttl = clamp_ttl_secs(ttl_secs);
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        let now_ms = clock.now_unix_ms();
        let expires_at_ms = now_ms.saturating_add(clamped_ttl.saturating_mul(1_000));
        let changed = tx
            .prepare_cached(
                "UPDATE trigger_listeners
                 SET heartbeat_at_ms = max(heartbeat_at_ms, ?1),
                     expires_at_ms   = max(expires_at_ms, ?2)
                 WHERE listener_id = ?3 AND seq = ?4 AND expires_at_ms > ?1",
            )?
            .execute(params![
                to_i64(now_ms),
                to_i64(expires_at_ms),
                listener_id,
                expected_seq,
            ])?;
        tx.commit()?;
        Ok(changed > 0)
    }

    /// Deletes a listener strictly by exact `listener_id`.
    pub fn unregister_trigger_listener_by_id(&self, listener_id: &str) -> Result<bool, StoreError> {
        let changed = self
            .conn
            .prepare_cached("DELETE FROM trigger_listeners WHERE listener_id = ?1")?
            .execute(params![listener_id])?;
        Ok(changed > 0)
    }

    /// Deletes a listener strictly when both `listener_id` and `expected_seq` match (used by RAII
    /// lease guards so an old lease can never delete a replacement row).
    pub fn unregister_trigger_listener_owned(
        &self,
        listener_id: &str,
        expected_seq: i64,
    ) -> Result<bool, StoreError> {
        let changed = self
            .conn
            .prepare_cached("DELETE FROM trigger_listeners WHERE listener_id = ?1 AND seq = ?2")?
            .execute(params![listener_id, expected_seq])?;
        Ok(changed > 0)
    }

    /// Deletes all listener rows whose `lower(name) = lower(name)`. Returns the deleted count.
    pub fn unregister_trigger_listener_by_name(&self, name: &str) -> Result<usize, StoreError> {
        let target = name.trim();
        if target.is_empty() {
            return Ok(0);
        }
        let removed = self
            .conn
            .prepare_cached("DELETE FROM trigger_listeners WHERE lower(name) = lower(?1)")?
            .execute(params![target])?;
        Ok(removed)
    }

    /// Deletes by exact `listener_id` or case-insensitive name only when strictly one row matches
    /// across both fields. If multiple rows match (including an ID colliding with another row's
    /// name), returns [`UnregisterListenerOutcome::Ambiguous`] without deleting anything.
    pub fn unregister_trigger_listener_unambiguous(
        &self,
        id_or_name: &str,
    ) -> Result<UnregisterListenerOutcome, StoreError> {
        let target = id_or_name.trim();
        if target.is_empty() {
            return Ok(UnregisterListenerOutcome::NotFound);
        }
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        let mut stmt = tx.prepare_cached(
            "SELECT listener_id, name, actions_json, pid, host,
                    registered_at_ms, heartbeat_at_ms, expires_at_ms, seq
             FROM trigger_listeners
             WHERE listener_id = ?1 OR lower(name) = lower(?1)
             ORDER BY registered_at_ms ASC, seq ASC",
        )?;
        let matches = stmt
            .query_map(params![target], row_to_listener)?
            .collect::<Result<Vec<_>, _>>()?;
        drop(stmt);

        match matches.as_slice() {
            [] => Ok(UnregisterListenerOutcome::NotFound),
            [single] => {
                let removed = tx
                    .prepare_cached("DELETE FROM trigger_listeners WHERE listener_id = ?1")?
                    .execute(params![single.listener_id])?;
                tx.commit()?;
                Ok(UnregisterListenerOutcome::Removed(removed))
            }
            _ => Ok(UnregisterListenerOutcome::Ambiguous(matches)),
        }
    }

    /// Deletes by exact `listener_id` first; if nothing matched, deletes all rows whose
    /// `lower(name) = lower(id_or_name)`. Returns the number of deleted rows.
    pub fn unregister_trigger_listener(&self, id_or_name: &str) -> Result<usize, StoreError> {
        let target = id_or_name.trim();
        if target.is_empty() {
            return Ok(0);
        }
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        let by_id = tx
            .prepare_cached("DELETE FROM trigger_listeners WHERE listener_id = ?1")?
            .execute(params![target])?;
        let removed = if by_id > 0 {
            by_id
        } else {
            tx.prepare_cached("DELETE FROM trigger_listeners WHERE lower(name) = lower(?1)")?
                .execute(params![target])?
        };
        tx.commit()?;
        Ok(removed)
    }

    /// Lists all active (non-expired) trigger listeners ordered by registration time, using a
    /// read-only `SELECT` without acquiring a write lock.
    pub fn list_active_trigger_listeners(
        &self,
        action: Option<&str>,
        clock: &dyn Clock,
    ) -> Result<Vec<TriggerListenerRecord>, StoreError> {
        list_active_listeners_in_tx(&self.conn, action, clock.now_unix_ms())
    }

    /// Atomically verifies the inbox bearer token, checks item visibility, checks active matching
    /// trigger listeners (honouring `require_listener`), and records the trigger event inside ONE
    /// `BEGIN IMMEDIATE` transaction so concurrent listener removal cannot race with recording.
    pub fn record_inbox_trigger(
        &self,
        raw_bearer: &str,
        action: &str,
        item_id: Option<ItemId>,
        detail: Option<&str>,
        require_listener: bool,
        clock: &dyn Clock,
    ) -> Result<AtomicInboxTriggerOutcome, StoreError> {
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        let now_ms = clock.now_unix_ms();

        let Some(fresh_tok) = verify_inbox_token_on_conn(&tx, raw_bearer)? else {
            return Ok(AtomicInboxTriggerOutcome::TokenRevoked);
        };
        if !fresh_tok.has_capability(InboxCapability::Trigger) {
            return Ok(AtomicInboxTriggerOutcome::TokenRevoked);
        }

        if let Some(id) = item_id {
            let cutoff = fresh_tok
                .effective_max_age_secs()
                .map(|secs| now_ms.saturating_sub(secs.saturating_mul(1_000)));
            let existing_policy = self.load_agent_policy()?;
            let policy = AgentPolicy {
                allow_read: true,
                allow_put: false,
                allow_live_clipboard_write: false,
                blocked_bundles: existing_policy.blocked_bundles,
                max_inline_bytes: existing_policy.max_inline_bytes,
            };
            if !matches!(
                self.project_item_for_policy(id, &policy, cutoff)?,
                ItemReadStatus::Visible(_)
            ) {
                return Ok(AtomicInboxTriggerOutcome::ItemNotFound);
            }
        }

        let active = list_active_listeners_in_tx(&tx, Some(action), now_ms)?;
        let public_listeners: Vec<PublicTriggerListener> =
            active.iter().map(PublicTriggerListener::from).collect();
        if require_listener && public_listeners.is_empty() {
            return Ok(AtomicInboxTriggerOutcome::NoListener);
        }

        let event = record_trigger_event_in_tx(
            &tx,
            self.device_id.as_str(),
            action,
            item_id,
            Some(&fresh_tok.name),
            detail,
            now_ms,
        )?;
        tx.commit()?;
        Ok(AtomicInboxTriggerOutcome::Recorded {
            event: Box::new(event),
            active_listeners: public_listeners,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use shelf_core::FakeClock;
    use shelf_protocol::DeviceId;

    use crate::StoreConfig;

    fn open_store(dir: &std::path::Path, device: &str) -> ShelfStore {
        ShelfStore::open(&StoreConfig::new(dir.to_path_buf()), DeviceId::new(device)).unwrap()
    }

    #[test]
    fn validation_enforces_name_id_and_action_rules() {
        assert!(validate_listener_name("").is_err());
        assert!(validate_listener_name("   ").is_err());
        assert!(validate_listener_name("bad\nname").is_err());
        assert!(validate_listener_name(&"a".repeat(MAX_LISTENER_NAME_CHARS + 1)).is_err());
        assert_eq!(
            validate_listener_name("  Codex Agent  ").unwrap(),
            "Codex Agent"
        );

        assert!(validate_listener_id("").is_err());
        assert!(validate_listener_id("bad id!").is_err());
        assert!(validate_listener_id(&"x".repeat(MAX_LISTENER_ID_CHARS + 1)).is_err());
        assert_eq!(
            validate_listener_id("  lst_abc-123  ").unwrap(),
            "lst_abc-123"
        );

        assert!(validate_listener_actions(&["".to_owned()]).is_err());
        assert!(validate_listener_actions(&["bad action".to_owned()]).is_err());
        assert!(validate_listener_actions(&["a".repeat(MAX_LISTENER_ACTION_CHARS + 1)]).is_err());
        let too_many: Vec<String> = (0..=MAX_LISTENER_ACTIONS)
            .map(|i| format!("act_{i}"))
            .collect();
        assert!(validate_listener_actions(&too_many).is_err());
        let normalised = validate_listener_actions(&[
            " Ask_Agent ".to_owned(),
            "summarise".to_owned(),
            "ask_agent".to_owned(),
        ])
        .unwrap();
        assert_eq!(normalised, vec!["ask_agent", "summarise"]);
    }

    #[test]
    fn two_handles_register_list_heartbeat_filter_and_unregister_safely() {
        let dir = tempfile::tempdir().unwrap();
        let clock = FakeClock::new(1_766_800_000_000);
        let store_a = open_store(dir.path(), "mac-a");
        let store_b = open_store(dir.path(), "mac-b");

        let rec_a = match store_a
            .register_trigger_listener(
                None,
                "Codex",
                &["ask_agent".to_owned()],
                60,
                Some(1234),
                &clock,
            )
            .unwrap()
        {
            RegisterListenerOutcome::Registered(r) => r,
            other => panic!("expected Registered, got {other:?}"),
        };
        assert!(rec_a.listener_id.starts_with("lst_"));
        assert_eq!(rec_a.host.as_deref(), Some("mac-a"));
        assert_eq!(rec_a.expires_at_ms, clock.now_unix_ms() + 60_000);

        // Register a second listener with the SAME name on handle B (wildcard actions).
        clock.advance(1_000);
        let rec_b = match store_b
            .register_trigger_listener(None, "Codex", &[], 60, Some(5678), &clock)
            .unwrap()
        {
            RegisterListenerOutcome::Registered(r) => r,
            other => panic!("expected Registered, got {other:?}"),
        };
        assert_ne!(rec_a.listener_id, rec_b.listener_id);

        // Handle B sees both listeners, ordered by registration time.
        let all = store_b.list_active_trigger_listeners(None, &clock).unwrap();
        assert_eq!(all.len(), 2);
        assert_eq!(all[0].listener_id, rec_a.listener_id);
        assert_eq!(all[1].listener_id, rec_b.listener_id);

        // Action filtering: "ask_agent" matches both; "translate" matches only wildcard B.
        let ask = store_b
            .list_active_trigger_listeners(Some("ASK_AGENT"), &clock)
            .unwrap();
        assert_eq!(ask.len(), 2);
        let tr = store_b
            .list_active_trigger_listeners(Some("translate"), &clock)
            .unwrap();
        assert_eq!(tr.len(), 1);
        assert_eq!(tr[0].listener_id, rec_b.listener_id);

        // Public projection omits listener_id, pid, and host.
        let pub_json = serde_json::to_value(PublicTriggerListener::from(&rec_a)).unwrap();
        assert_eq!(
            pub_json,
            serde_json::json!({ "name": "Codex", "actions": ["ask_agent"] })
        );

        // Unregister by ID on handle A must NOT remove same-name listener B.
        assert!(
            store_a
                .unregister_trigger_listener_by_id(&rec_a.listener_id)
                .unwrap()
        );
        let after = store_b.list_active_trigger_listeners(None, &clock).unwrap();
        assert_eq!(after.len(), 1);
        assert_eq!(after[0].listener_id, rec_b.listener_id);

        // Heartbeat renews active listener and rejects expired/unknown IDs.
        clock.advance(30_000);
        assert!(
            store_a
                .heartbeat_trigger_listener(&rec_b.listener_id, 120, &clock)
                .unwrap()
        );
        assert!(
            !store_a
                .heartbeat_trigger_listener("lst_missing", 60, &clock)
                .unwrap()
        );

        // Unregister by name removes remaining match (case-insensitive).
        assert_eq!(store_a.unregister_trigger_listener("codex").unwrap(), 1);
        assert!(
            store_b
                .list_active_trigger_listeners(None, &clock)
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn upsert_preserves_registered_at_and_enforces_expiry_and_capacity() {
        let dir = tempfile::tempdir().unwrap();
        let clock = FakeClock::new(1_766_800_000_000);
        let store = open_store(dir.path(), "box");

        let t0 = clock.now_unix_ms();
        let first = match store
            .register_trigger_listener(Some("fixed-1"), "Agent", &[], 20, Some(1), &clock)
            .unwrap()
        {
            RegisterListenerOutcome::Registered(r) => r,
            other => panic!("unexpected {other:?}"),
        };
        assert_eq!(first.registered_at_ms, t0);

        clock.advance(5_000);
        let refreshed = match store
            .register_trigger_listener(
                Some("fixed-1"),
                "Agent Renamed",
                &["summarise".to_owned()],
                0,
                Some(2),
                &clock,
            )
            .unwrap()
        {
            RegisterListenerOutcome::Registered(r) => r,
            other => panic!("unexpected {other:?}"),
        };
        assert_eq!(refreshed.registered_at_ms, t0);
        assert_eq!(refreshed.heartbeat_at_ms, t0 + 5_000);
        assert_eq!(
            refreshed.expires_at_ms,
            t0 + 5_000 + DEFAULT_LISTENER_TTL_SECS * 1_000
        );
        assert_eq!(refreshed.name, "Agent Renamed");
        assert_eq!(refreshed.actions, vec!["summarise"]);

        // Fill up to MAX_ACTIVE_LISTENERS.
        for i in 1..MAX_ACTIVE_LISTENERS {
            let outcome = store
                .register_trigger_listener(
                    Some(&format!("slot-{i}")),
                    &format!("A{i}"),
                    &[],
                    30,
                    None,
                    &clock,
                )
                .unwrap();
            assert!(matches!(outcome, RegisterListenerOutcome::Registered(_)));
        }

        // Next distinct ID hits capacity cap.
        let full = store
            .register_trigger_listener(Some("overflow"), "Overflow", &[], 30, None, &clock)
            .unwrap();
        assert_eq!(full, RegisterListenerOutcome::CapacityFull);

        // Updating an existing ID still succeeds at capacity.
        let update_existing = store
            .register_trigger_listener(Some("fixed-1"), "Agent Still Here", &[], 30, None, &clock)
            .unwrap();
        assert!(matches!(
            update_existing,
            RegisterListenerOutcome::Registered(_)
        ));

        // After TTL elapses, expired listeners are invisible and pruned on next register.
        clock.advance(31_000);
        assert!(
            store
                .list_active_trigger_listeners(None, &clock)
                .unwrap()
                .is_empty()
        );
        assert!(
            !store
                .heartbeat_trigger_listener("fixed-1", 60, &clock)
                .unwrap()
        );
        let reopened = store
            .register_trigger_listener(Some("after-expiry"), "Fresh", &[], 60, None, &clock)
            .unwrap();
        assert!(matches!(reopened, RegisterListenerOutcome::Registered(_)));
        assert_eq!(
            store
                .list_active_trigger_listeners(None, &clock)
                .unwrap()
                .len(),
            1
        );
    }

    #[test]
    fn reserved_auto_prefix_owned_leases_and_monotonic_heartbeat() {
        let dir = tempfile::tempdir().unwrap();
        let clock = FakeClock::new(1_766_800_000_000);
        let store = open_store(dir.path(), "box");

        // Explicit callers cannot register an auto_ ID.
        assert!(validate_listener_id("auto_abc").is_err());
        assert!(validate_listener_id("AUTO_123").is_err());
        let bad = store
            .register_trigger_listener(Some("auto_takeover"), "Evil", &[], 60, None, &clock)
            .unwrap();
        assert!(matches!(bad, RegisterListenerOutcome::InvalidInput(_)));

        // Auto registration gets an auto_ prefix and non-zero seq.
        let lease = match store
            .register_auto_trigger_listener(
                "Waiter",
                &["ask_agent".to_owned()],
                60,
                Some(9),
                &clock,
            )
            .unwrap()
        {
            RegisterListenerOutcome::Registered(r) => r,
            other => panic!("unexpected {other:?}"),
        };
        assert!(lease.listener_id.starts_with("auto_"));
        assert!(lease.seq > 0);
        // `seq` is omitted from serialized JSON.
        let json = serde_json::to_value(&lease).unwrap();
        assert!(json.get("seq").is_none());

        // Owned heartbeat updates monotonically even if clock moves slightly backwards.
        clock.advance(20_000);
        assert!(
            store
                .heartbeat_trigger_listener_owned(&lease.listener_id, lease.seq, 120, &clock)
                .unwrap()
        );
        let after_forward = store
            .list_active_trigger_listeners(None, &clock)
            .unwrap()
            .pop()
            .unwrap();
        let back_clock = FakeClock::new(clock.now_unix_ms() - 10_000);
        assert!(
            store
                .heartbeat_trigger_listener_owned(&lease.listener_id, lease.seq, 15, &back_clock)
                .unwrap()
        );
        let after_back = store
            .list_active_trigger_listeners(None, &back_clock)
            .unwrap()
            .pop()
            .unwrap();
        assert_eq!(after_back.heartbeat_at_ms, after_forward.heartbeat_at_ms);
        assert_eq!(after_back.expires_at_ms, after_forward.expires_at_ms);

        // Stale seq cannot heartbeat or delete the active row.
        assert!(
            !store
                .heartbeat_trigger_listener_owned(&lease.listener_id, lease.seq + 999, 60, &clock)
                .unwrap()
        );
        assert!(
            !store
                .unregister_trigger_listener_owned(&lease.listener_id, lease.seq + 999)
                .unwrap()
        );
        assert_eq!(
            store
                .list_active_trigger_listeners(None, &clock)
                .unwrap()
                .len(),
            1
        );

        // Matching seq deletes cleanly.
        assert!(
            store
                .unregister_trigger_listener_owned(&lease.listener_id, lease.seq)
                .unwrap()
        );
        assert!(
            store
                .list_active_trigger_listeners(None, &clock)
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn record_inbox_trigger_is_atomic_against_concurrent_listener_delete() {
        let dir = tempfile::tempdir().unwrap();
        let clock = FakeClock::new(1_766_800_000_000);
        let mut store_a = open_store(dir.path(), "box-a");
        let store_b = open_store(dir.path(), "box-b");

        let tok = store_a
            .create_inbox_token("Phone", crate::inbox::InboxTokenScope::ReadWrite, &clock)
            .unwrap();
        let rec = match store_a
            .register_trigger_listener(None, "Only Listener", &[], 300, None, &clock)
            .unwrap()
        {
            RegisterListenerOutcome::Registered(r) => r,
            other => panic!("unexpected {other:?}"),
        };
        let events_before = store_a.latest_event_seq().unwrap();

        // Handle B holds BEGIN IMMEDIATE and deletes the only listener before committing.
        let tx_b =
            Transaction::new_unchecked(&store_b.conn, TransactionBehavior::Immediate).unwrap();
        let deleted = tx_b
            .execute(
                "DELETE FROM trigger_listeners WHERE listener_id = ?1",
                params![rec.listener_id],
            )
            .unwrap();
        assert_eq!(deleted, 1);

        let dir_path = dir.path().to_path_buf();
        let raw_token = tok.token;
        let started_tx = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let started_flag = std::sync::Arc::clone(&started_tx);
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        #[expect(
            clippy::disallowed_methods,
            reason = "home(process): test joins SQLite concurrency worker thread"
        )]
        let worker = std::thread::spawn(move || {
            let worker_store = open_store(&dir_path, "worker");
            let worker_clock = FakeClock::new(1_766_800_000_500);
            started_flag.store(true, std::sync::atomic::Ordering::Release);
            let res = worker_store.record_inbox_trigger(
                &raw_token,
                "ask_agent",
                None,
                None,
                true,
                &worker_clock,
            );
            drop(done_tx.send(res));
        });

        while !started_tx.load(std::sync::atomic::Ordering::Acquire) {
            std::thread::yield_now();
        }
        // Give the worker thread a moment to block on BEGIN IMMEDIATE.
        std::thread::park_timeout(std::time::Duration::from_millis(60));
        assert!(
            done_rx.try_recv().is_err(),
            "record_inbox_trigger must wait for handle B's BEGIN IMMEDIATE lock"
        );

        // Commit handle B's listener deletion; worker MUST see 0 listeners and insert 0 events.
        tx_b.commit().unwrap();
        let outcome = done_rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .unwrap()
            .unwrap();
        worker.join().unwrap();

        assert_eq!(outcome, AtomicInboxTriggerOutcome::NoListener);
        assert_eq!(store_a.latest_event_seq().unwrap(), events_before);
    }

    #[test]
    fn unregister_unambiguous_rejects_duplicate_names() {
        let dir = tempfile::tempdir().unwrap();
        let clock = FakeClock::new(1_766_800_000_000);
        let store = open_store(dir.path(), "box");

        let r1 = match store
            .register_trigger_listener(None, "Shared", &[], 300, None, &clock)
            .unwrap()
        {
            RegisterListenerOutcome::Registered(r) => r,
            other => panic!("unexpected {other:?}"),
        };
        let r2 = match store
            .register_trigger_listener(None, "shared", &[], 300, None, &clock)
            .unwrap()
        {
            RegisterListenerOutcome::Registered(r) => r,
            other => panic!("unexpected {other:?}"),
        };

        // Positional unregister rejects duplicate name without deleting either row.
        match store
            .unregister_trigger_listener_unambiguous("Shared")
            .unwrap()
        {
            UnregisterListenerOutcome::Ambiguous(rows) => assert_eq!(rows.len(), 2),
            other => panic!("expected Ambiguous, got {other:?}"),
        }
        assert_eq!(
            store
                .list_active_trigger_listeners(None, &clock)
                .unwrap()
                .len(),
            2
        );

        // Exact ID removes only that row.
        assert_eq!(
            store
                .unregister_trigger_listener_unambiguous(&r1.listener_id)
                .unwrap(),
            UnregisterListenerOutcome::Removed(1)
        );
        // Remaining single row can now be removed by name.
        assert_eq!(
            store
                .unregister_trigger_listener_unambiguous("Shared")
                .unwrap(),
            UnregisterListenerOutcome::Removed(1)
        );
        assert_ne!(r1.listener_id, r2.listener_id);
        assert!(
            store
                .list_active_trigger_listeners(None, &clock)
                .unwrap()
                .is_empty()
        );

        // An exact ID colliding with another listener's name must also be reported Ambiguous.
        let _id_row = match store
            .register_trigger_listener(Some("alias"), "First", &[], 300, None, &clock)
            .unwrap()
        {
            RegisterListenerOutcome::Registered(r) => r,
            other => panic!("unexpected {other:?}"),
        };
        let _name_row = match store
            .register_trigger_listener(None, "alias", &[], 300, None, &clock)
            .unwrap()
        {
            RegisterListenerOutcome::Registered(r) => r,
            other => panic!("unexpected {other:?}"),
        };
        match store
            .unregister_trigger_listener_unambiguous("alias")
            .unwrap()
        {
            UnregisterListenerOutcome::Ambiguous(rows) => assert_eq!(rows.len(), 2),
            other => panic!("expected Ambiguous for ID/name collision, got {other:?}"),
        }
        assert_eq!(
            store
                .list_active_trigger_listeners(None, &clock)
                .unwrap()
                .len(),
            2
        );
    }
}
