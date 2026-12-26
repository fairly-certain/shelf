//! Paired remote sync peer records and approval lifecycle persistence in `sync_peers`.

use rusqlite::{OptionalExtension, Transaction, TransactionBehavior, params};
use serde::{Deserialize, Serialize};
use shelf_core::Clock;

use crate::StoreError;
use crate::db::{ShelfStore, sql_conv_err, to_i64};

/// Paired remote sync peer persisted in `sync_peers`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SyncPeerRecord {
    /// Iroh Ed25519 endpoint identifier (canonical peer authentication identity).
    pub endpoint_id: String,
    /// Human-friendly peer label (e.g. `"macbook"`, `"linux-workstation"`).
    pub name: String,
    /// Direct socket addresses (`ip:port`) advertised by the peer (LAN / Tailscale).
    pub addrs: Vec<String>,
    /// Optional operator-owned custom relay URL.
    pub relay_url: Option<String>,
    /// Highest remote `sync_ops.seq` pulled from this peer.
    pub last_pulled_seq: i64,
    /// Highest local `sync_ops.seq` pushed to this peer.
    pub last_pushed_seq: i64,
    /// Last successful contact timestamp (Unix ms).
    pub last_seen_ms: Option<u64>,
    /// Pairing creation timestamp (Unix ms).
    pub created_at_ms: u64,
    /// When `true`, all incoming/outgoing connections with this peer are refused.
    pub revoked: bool,
    /// When a person approved this pairing (Unix ms). `None` is a request still waiting for one,
    /// and nothing flows in either direction until then.
    pub approved_at_ms: Option<u64>,
    /// What a person should know about the last contact: why it failed when they have to do something
    /// about it (update Shelf, approve this device on the other machine, free some space), or that
    /// something was left behind. Cleared by the next contact with nothing to say.
    pub last_error: Option<String>,
}

impl SyncPeerRecord {
    /// Whether clips may flow to and from this peer.
    #[must_use]
    pub const fn is_active(&self) -> bool {
        self.approved_at_ms.is_some() && !self.revoked
    }
}

impl ShelfStore {
    /// Records a request to pair with `peer` and writes it to the audit log.
    ///
    /// A new or previously revoked peer waits for [`Self::approve_peer`]: until a person approves
    /// it, nothing is sent to it or accepted from it. For a peer that is already approved this only
    /// refreshes its name and addresses. Returns the stored record.
    pub fn request_peer(
        &self,
        peer: &SyncPeerRecord,
        actor: &str,
        clock: &dyn Clock,
    ) -> Result<SyncPeerRecord, StoreError> {
        let now = to_i64(clock.now_unix_ms());
        let addrs_json = serde_json::to_string(&peer.addrs)?;
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        tx.execute(
            "DELETE FROM sync_peers WHERE endpoint_id = ?1 AND revoked = 1",
            params![peer.endpoint_id],
        )?;
        tx.execute(
            "INSERT INTO sync_peers (endpoint_id, name, addrs_json, relay_url, created_at_ms)
             VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT(endpoint_id) DO UPDATE SET
                 name = excluded.name,
                 addrs_json = excluded.addrs_json,
                 relay_url = excluded.relay_url",
            params![peer.endpoint_id, peer.name, addrs_json, peer.relay_url, now],
        )?;
        audit_peer(
            &tx,
            now,
            actor,
            "pair_request",
            &peer.endpoint_id,
            &peer.name,
        )?;
        tx.commit()?;
        self.get_sync_peer(&peer.endpoint_id)?
            .ok_or_else(|| rusqlite::Error::QueryReturnedNoRows.into())
    }

    /// Approves a waiting pairing request on behalf of a person. Returns `false` when there is no
    /// such request (already approved, rejected, or revoked).
    pub fn approve_peer(
        &self,
        endpoint_id: &str,
        actor: &str,
        clock: &dyn Clock,
    ) -> Result<bool, StoreError> {
        self.decide_peer(
            "UPDATE sync_peers SET approved_at_ms = ?2
             WHERE endpoint_id = ?1 AND approved_at_ms IS NULL AND revoked = 0
             RETURNING name",
            endpoint_id,
            actor,
            "pair_approve",
            clock,
        )
    }

    /// Turns down a waiting pairing request and forgets it. Returns `false` when there is none.
    pub fn reject_peer(
        &self,
        endpoint_id: &str,
        actor: &str,
        clock: &dyn Clock,
    ) -> Result<bool, StoreError> {
        self.decide_peer(
            "DELETE FROM sync_peers
             WHERE endpoint_id = ?1 AND approved_at_ms IS NULL AND revoked = 0 AND ?2 IS NOT NULL
             RETURNING name",
            endpoint_id,
            actor,
            "pair_reject",
            clock,
        )
    }

    /// Revokes a peer so all future incoming and outgoing sync connections are rejected.
    pub fn revoke_sync_peer(
        &self,
        endpoint_id: &str,
        actor: &str,
        clock: &dyn Clock,
    ) -> Result<bool, StoreError> {
        self.decide_peer(
            "UPDATE sync_peers SET revoked = 1
             WHERE endpoint_id = ?1 AND revoked = 0 AND ?2 IS NOT NULL
             RETURNING name",
            endpoint_id,
            actor,
            "pair_revoke",
            clock,
        )
    }

    /// Runs one pairing decision and its audit row as a single transaction. `sql` takes the
    /// endpoint and the time, and returns the peer's name when it changed something.
    fn decide_peer(
        &self,
        sql: &str,
        endpoint_id: &str,
        actor: &str,
        action: &str,
        clock: &dyn Clock,
    ) -> Result<bool, StoreError> {
        let now = to_i64(clock.now_unix_ms());
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        let name: Option<String> = tx
            .query_row(sql, params![endpoint_id, now], |r| r.get(0))
            .optional()?;
        if let Some(name) = &name {
            audit_peer(&tx, now, actor, action, endpoint_id, name)?;
        }
        tx.commit()?;
        Ok(name.is_some())
    }

    /// Fetches a single peer record by `endpoint_id`, whatever its state.
    pub fn get_sync_peer(&self, endpoint_id: &str) -> Result<Option<SyncPeerRecord>, StoreError> {
        Ok(self
            .peers_where("endpoint_id = ?1", params![endpoint_id])?
            .pop())
    }

    /// Lists approved peers, or every peer including waiting and revoked ones.
    pub fn list_sync_peers(&self, include_all: bool) -> Result<Vec<SyncPeerRecord>, StoreError> {
        self.peers_where(
            "?1 OR (approved_at_ms IS NOT NULL AND revoked = 0)",
            params![include_all],
        )
    }

    /// Lists pairing requests waiting for a person.
    pub fn list_pending_peers(&self) -> Result<Vec<SyncPeerRecord>, StoreError> {
        self.peers_where("approved_at_ms IS NULL AND revoked = 0", params![])
    }

    fn peers_where(
        &self,
        condition: &str,
        args: &[&dyn rusqlite::ToSql],
    ) -> Result<Vec<SyncPeerRecord>, StoreError> {
        let mut stmt = self.conn.prepare_cached(&format!(
            "SELECT endpoint_id, name, addrs_json, relay_url, last_pulled_seq, last_pushed_seq,
                    last_seen_ms, created_at_ms, revoked, approved_at_ms, last_error
             FROM sync_peers WHERE {condition} ORDER BY created_at_ms ASC"
        ))?;
        let rows = stmt.query_map(args, row_to_sync_peer)?;
        rows.collect::<Result<Vec<_>, _>>()
            .map_err(StoreError::from)
    }

    /// Records or clears [`SyncPeerRecord::last_error`], writing only when it changed.
    pub fn set_peer_error(&self, endpoint_id: &str, error: Option<&str>) -> Result<(), StoreError> {
        self.conn.execute(
            "UPDATE sync_peers SET last_error = ?2 WHERE endpoint_id = ?1 AND last_error IS NOT ?2",
            params![endpoint_id, error],
        )?;
        Ok(())
    }

    /// Advances stored pull/push cursors and updates `last_seen_ms` for `endpoint_id`.
    pub fn update_peer_cursors(
        &self,
        endpoint_id: &str,
        last_pulled_seq: Option<i64>,
        last_pushed_seq: Option<i64>,
        last_seen_ms: u64,
    ) -> Result<(), StoreError> {
        self.conn.execute(
            "UPDATE sync_peers SET
                 last_pulled_seq = max(last_pulled_seq, coalesce(?1, last_pulled_seq)),
                 last_pushed_seq = max(last_pushed_seq, coalesce(?2, last_pushed_seq)),
                 last_seen_ms = ?3
             WHERE endpoint_id = ?4",
            params![
                last_pulled_seq,
                last_pushed_seq,
                to_i64(last_seen_ms),
                endpoint_id,
            ],
        )?;
        Ok(())
    }
}

fn audit_peer(
    tx: &Transaction<'_>,
    now_ms: i64,
    actor: &str,
    action: &str,
    endpoint_id: &str,
    name: &str,
) -> Result<(), StoreError> {
    tx.execute(
        "INSERT INTO agent_audit (timestamp_ms, agent_name, action, detail)
         VALUES (?1, ?2, ?3, ?4)",
        params![now_ms, actor, action, format!("{name} {endpoint_id}")],
    )?;
    Ok(())
}

fn row_to_sync_peer(row: &rusqlite::Row<'_>) -> rusqlite::Result<SyncPeerRecord> {
    let endpoint_id: String = row.get(0)?;
    let name: String = row.get(1)?;
    let addrs_json: String = row.get(2)?;
    let relay_url: Option<String> = row.get(3)?;
    let last_pulled_seq: i64 = row.get(4)?;
    let last_pushed_seq: i64 = row.get(5)?;
    let last_seen_ms: Option<i64> = row.get(6)?;
    let created_at_ms: i64 = row.get(7)?;
    let revoked: i64 = row.get(8)?;
    let approved_at_ms: Option<i64> = row.get(9)?;
    let last_error: Option<String> = row.get(10)?;
    let addrs: Vec<String> = serde_json::from_str(&addrs_json).map_err(sql_conv_err)?;

    Ok(SyncPeerRecord {
        endpoint_id,
        name,
        addrs,
        relay_url,
        last_pulled_seq,
        last_pushed_seq,
        last_seen_ms: last_seen_ms.and_then(|v| u64::try_from(v).ok()),
        created_at_ms: u64::try_from(created_at_ms).unwrap_or(0),
        revoked: revoked != 0,
        approved_at_ms: approved_at_ms.and_then(|v| u64::try_from(v).ok()),
        last_error,
    })
}
