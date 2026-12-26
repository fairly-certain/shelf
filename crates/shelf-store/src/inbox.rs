//! Hashed, revocable per-device bearer tokens, SQLite-persisted idempotency keys, privacy-safe
//! audit logs, and target-owned handoff offers for `shelf inbox` (F7 Stage 1 & 2).
//!
//! Only the domain-separated BLAKE3 digest of each token is persisted in SQLite `settings`.
//! Plaintext tokens are generated from OS randomness and returned once at creation time.
//! Tokens never grant delete, unpair, or settings permissions.

use std::fmt;
use std::str::FromStr;

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use rusqlite::{OptionalExtension, TransactionBehavior, params};
use serde::{Deserialize, Serialize};
use shelf_core::Clock;
use shelf_protocol::{ContentKind, ItemId};
use subtle::ConstantTimeEq;

use crate::db::{lossy_text, to_i64};
use crate::events::{EVENT_KIND_HANDOFF, record_event_in_tx};
use crate::{ShelfStore, StoreError};

/// Settings key holding serialized [`InboxTokenRecord`] entries.
pub const SETTING_INBOX_TOKENS: &str = "inbox_tokens";
/// Prefix on every generated `shelf inbox` bearer token.
pub const INBOX_TOKEN_PREFIX: &str = "shf_";
/// Maximum character length of a token's human-readable device name.
pub const MAX_TOKEN_NAME_CHARS: usize = 64;
/// Default maximum age in seconds for readable non-saved clips when a token lacks `archive:read`.
pub const DEFAULT_INBOX_MAX_AGE_SECS: u64 = 86_400;
/// Default TTL in seconds for target-owned handoff offers when callers pass `0`.
pub const DEFAULT_HANDOFF_TTL_SECS: u64 = 300;
/// Minimum allowed TTL in seconds for target-owned handoff offers.
pub const MIN_HANDOFF_TTL_SECS: u64 = 10;
/// Maximum allowed TTL in seconds for target-owned handoff offers.
pub const MAX_HANDOFF_TTL_SECS: u64 = 3_600;
/// Maximum byte length accepted when hashing a presented bearer token.
const MAX_CANDIDATE_TOKEN_BYTES: usize = 256;
/// Domain-separation context for BLAKE3 token digests.
const TOKEN_HASH_CONTEXT: &str = "fairly-certain.shelf.inbox.token.v1";
/// Maximum retention age in milliseconds for persisted idempotency entries (7 days).
const IDEMPOTENCY_MAX_AGE_MS: u64 = 7 * 86_400_000;
/// Maximum number of persisted idempotency rows kept in SQLite.
const IDEMPOTENCY_MAX_ROWS: i64 = 1_024;
/// Maximum number of persisted audit log rows kept in SQLite.
const AUDIT_MAX_ROWS: i64 = 2_000;
/// Maximum retention age in milliseconds for terminal handoff offers (7 days).
const HANDOFF_MAX_AGE_MS: u64 = 7 * 86_400_000;
/// Maximum number of handoff offer rows kept in SQLite.
const HANDOFF_MAX_ROWS: i64 = 500;
/// Maximum number of handoff offers returned by [`ShelfStore::list_handoff_offers`].
const HANDOFF_LIST_LIMIT: i64 = 200;
/// Maximum character length stored for sanitised audit route paths.
const MAX_AUDIT_ROUTE_CHARS: usize = 128;

/// Allowed coarse capability preset of an inbox device token.
///
/// Phone tokens can add clips, read Now, and search. They can never delete, modify settings, or
/// touch the host's live clipboard directly.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum InboxTokenScope {
    /// Add clips (`POST /clip`), read Now (`GET /now`), and search/view non-local-only clips.
    #[default]
    ReadWrite,
    /// Read Now and search/view non-local-only clips only.
    ReadOnly,
    /// Add clips (`POST /clip`) only.
    WriteOnly,
}

impl InboxTokenScope {
    /// Canonical kebab-case string representation.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ReadWrite => "read-write",
            Self::ReadOnly => "read-only",
            Self::WriteOnly => "write-only",
        }
    }

    /// Whether this scope permits reading `/now`, `/search`, and `/item/*`.
    #[must_use]
    pub const fn can_read(self) -> bool {
        matches!(self, Self::ReadWrite | Self::ReadOnly)
    }

    /// Whether this scope permits submitting clips to `POST /clip`.
    #[must_use]
    pub const fn can_write(self) -> bool {
        matches!(self, Self::ReadWrite | Self::WriteOnly)
    }

    /// Default fine-grained capabilities derived when a token record omits `capabilities`.
    ///
    /// Notice [`InboxCapability::ArchiveRead`] is intentionally excluded from all default presets.
    #[must_use]
    pub fn default_capabilities(self) -> Vec<InboxCapability> {
        let mut caps = match self {
            Self::ReadWrite => vec![
                InboxCapability::ClipWrite,
                InboxCapability::NowRead,
                InboxCapability::SearchRead,
                InboxCapability::EventsSubscribe,
                InboxCapability::Trigger,
                InboxCapability::HandoffOffer,
            ],
            Self::ReadOnly => vec![
                InboxCapability::NowRead,
                InboxCapability::SearchRead,
                InboxCapability::EventsSubscribe,
            ],
            Self::WriteOnly => vec![InboxCapability::ClipWrite],
        };
        caps.sort();
        caps.dedup();
        caps
    }
}

impl fmt::Display for InboxTokenScope {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for InboxTokenScope {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "read-write" => Ok(Self::ReadWrite),
            "read-only" => Ok(Self::ReadOnly),
            "write-only" => Ok(Self::WriteOnly),
            other => Err(format!(
                "invalid scope {other:?}; expected read-write, read-only, or write-only"
            )),
        }
    }
}

/// Fine-grained permission granted to an inbox bearer token.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub enum InboxCapability {
    /// Submit clips (`POST /clip`).
    #[serde(rename = "clip:write")]
    ClipWrite,
    /// Read recent items (`GET /now`).
    #[serde(rename = "now:read")]
    NowRead,
    /// Search non-local-only clips (`GET /search`, `GET /item/*`).
    #[serde(rename = "search:read")]
    SearchRead,
    /// Bypass the default 24-hour age window on non-saved clips.
    #[serde(rename = "archive:read")]
    ArchiveRead,
    /// Subscribe to metadata-only SSE event streams (`GET /events`).
    #[serde(rename = "events:subscribe")]
    EventsSubscribe,
    /// Post neutral allowlisted trigger events (`POST /trigger`).
    #[serde(rename = "trigger")]
    Trigger,
    /// Offer a clip to another device's target-owned handoff slot (`POST /handoff`).
    #[serde(rename = "handoff:offer")]
    HandoffOffer,
    /// Respond to pending approval prompts (`ask:respond`).
    #[serde(rename = "ask:respond")]
    AskRespond,
}

impl InboxCapability {
    /// All supported fine-grained inbox capabilities.
    pub const ALL: [Self; 8] = [
        Self::ClipWrite,
        Self::NowRead,
        Self::SearchRead,
        Self::ArchiveRead,
        Self::EventsSubscribe,
        Self::Trigger,
        Self::HandoffOffer,
        Self::AskRespond,
    ];

    /// Canonical wire and CLI name.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ClipWrite => "clip:write",
            Self::NowRead => "now:read",
            Self::SearchRead => "search:read",
            Self::ArchiveRead => "archive:read",
            Self::EventsSubscribe => "events:subscribe",
            Self::Trigger => "trigger",
            Self::HandoffOffer => "handoff:offer",
            Self::AskRespond => "ask:respond",
        }
    }
}

impl fmt::Display for InboxCapability {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for InboxCapability {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "clip:write" => Ok(Self::ClipWrite),
            "now:read" => Ok(Self::NowRead),
            "search:read" => Ok(Self::SearchRead),
            "archive:read" => Ok(Self::ArchiveRead),
            "events:subscribe" => Ok(Self::EventsSubscribe),
            "trigger" => Ok(Self::Trigger),
            "handoff:offer" => Ok(Self::HandoffOffer),
            "ask:respond" => Ok(Self::AskRespond),
            other => Err(format!(
                "invalid capability {other:?}; expected one of clip:write, now:read, search:read, archive:read, events:subscribe, trigger, handoff:offer, ask:respond"
            )),
        }
    }
}

/// Persisted metadata for one inbox device token (never stores the plaintext secret).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InboxTokenRecord {
    /// Stable short token identifier (`tok_<12 hex>`), safe to log and pass to `revoke`.
    pub id: String,
    /// Human-readable device label credited on clips sent with this token.
    pub name: String,
    /// Coarse capability preset (`read-write`, `read-only`, or `write-only`).
    pub scope: InboxTokenScope,
    /// Domain-separated BLAKE3 digest of the full `shf_...` secret, lowercase hex.
    pub secret_hash_hex: String,
    /// Creation timestamp in Unix milliseconds.
    pub created_at_ms: u64,
    /// Last authenticated request timestamp in Unix milliseconds, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_used_at_ms: Option<u64>,
    /// Revocation timestamp in Unix milliseconds, if revoked.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revoked_at_ms: Option<u64>,
    /// Explicit fine-grained capabilities. When empty, defaults are derived from `scope`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub capabilities: Vec<InboxCapability>,
    /// Maximum age in seconds for readable non-saved clips (ignored when `archive:read` is held).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_age_secs: Option<u64>,
}

impl InboxTokenRecord {
    /// Returns `true` while the token has not been revoked.
    #[must_use]
    pub const fn is_active(&self) -> bool {
        self.revoked_at_ms.is_none()
    }

    /// Returns the sorted, deduplicated effective capabilities for this token.
    #[must_use]
    pub fn effective_capabilities(&self) -> Vec<InboxCapability> {
        if self.capabilities.is_empty() {
            self.scope.default_capabilities()
        } else {
            let mut caps = self.capabilities.clone();
            caps.sort();
            caps.dedup();
            caps
        }
    }

    /// Returns `true` if this token effectively holds `cap`.
    #[must_use]
    pub fn has_capability(&self, cap: InboxCapability) -> bool {
        self.effective_capabilities().contains(&cap)
    }

    /// Returns the effective maximum clip age in seconds for non-saved reads, or `None` when
    /// [`InboxCapability::ArchiveRead`] is granted.
    #[must_use]
    pub fn effective_max_age_secs(&self) -> Option<u64> {
        if self.has_capability(InboxCapability::ArchiveRead) {
            None
        } else {
            Some(self.max_age_secs.unwrap_or(DEFAULT_INBOX_MAX_AGE_SECS))
        }
    }
}

/// Result of creating a new inbox token: persisted metadata plus the one-time plaintext secret.
#[derive(Clone, PartialEq, Eq)]
pub struct CreatedInboxToken {
    pub record: InboxTokenRecord,
    pub token: String,
}

impl fmt::Debug for CreatedInboxToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CreatedInboxToken")
            .field("record", &self.record)
            .field("token", &"[REDACTED]")
            .finish()
    }
}

/// Result of attempting to revoke an inbox token by ID or active device name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RevokeInboxOutcome {
    /// One active token matched and was revoked.
    Revoked(InboxTokenRecord),
    /// No active token matched the target ID or device name.
    NotFound,
    /// Multiple active tokens share this device name; pass one of these token IDs.
    Ambiguous(Vec<InboxTokenRecord>),
}

/// Persisted result of an earlier idempotent `POST /clip` request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InboxIdempotencyRecord {
    #[serde(with = "item_id_uuid")]
    pub item_id: ItemId,
    pub kind: ContentKind,
    pub byte_size: u64,
    pub created_at_ms: u64,
}

/// Result of checking SQLite-persisted inbox idempotency state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InboxIdempotencyLookup {
    /// No entry exists for `(token_id, idempotency_key)`.
    Miss,
    /// Existing entry matches `payload_digest_hex`.
    Match(InboxIdempotencyRecord),
    /// Existing entry exists for the same key with a different payload digest.
    Conflict,
}

mod item_id_uuid {
    use super::*;
    use serde::{Deserializer, Serializer};

    pub(super) fn serialize<S: Serializer>(id: &ItemId, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&id.to_uuid_string())
    }

    pub(super) fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<ItemId, D::Error> {
        let s = String::deserialize(deserializer)?;
        ItemId::from_str(&s).map_err(serde::de::Error::custom)
    }
}

mod opt_item_id_uuid {
    use super::*;
    use serde::{Deserializer, Serializer};

    pub(super) fn serialize<S: Serializer>(
        id: &Option<ItemId>,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        match id {
            Some(id) => serializer.serialize_some(&id.to_uuid_string()),
            None => serializer.serialize_none(),
        }
    }

    pub(super) fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Option<ItemId>, D::Error> {
        let opt = Option::<String>::deserialize(deserializer)?;
        opt.map(|s| ItemId::from_str(&s).map_err(serde::de::Error::custom))
            .transpose()
    }
}

/// One privacy-safe audit entry for an authenticated `shelf inbox` request.
///
/// Never stores raw search queries, request headers, or clip body text.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InboxAuditEntry {
    pub seq: i64,
    pub at_ms: u64,
    pub token_id: String,
    pub device_name: String,
    pub method: String,
    pub route: String,
    pub status_code: u16,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "opt_item_id_uuid"
    )]
    pub item_id: Option<ItemId>,
}

/// Lifecycle state of a target-owned cross-device handoff offer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum HandoffStatus {
    /// Offered by a sender for the target device to accept or inspect.
    Offered,
    /// Target device has armed this offer for explicit pickup.
    Armed,
    /// Target device wrote the offered clip to its clipboard.
    Written,
    /// Replaced by a newer `offered` slot for the same target device.
    Superseded,
    /// Passed its expiry timestamp without being written.
    Expired,
}

impl HandoffStatus {
    /// Canonical lowercase status tag stored in SQLite and returned over JSON.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Offered => "offered",
            Self::Armed => "armed",
            Self::Written => "written",
            Self::Superseded => "superseded",
            Self::Expired => "expired",
        }
    }

    /// Returns `true` for non-terminal states (`offered` and `armed`).
    #[must_use]
    pub const fn is_active(self) -> bool {
        matches!(self, Self::Offered | Self::Armed)
    }
}

impl fmt::Display for HandoffStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for HandoffStatus {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "offered" => Ok(Self::Offered),
            "armed" => Ok(Self::Armed),
            "written" => Ok(Self::Written),
            "superseded" => Ok(Self::Superseded),
            "expired" => Ok(Self::Expired),
            other => Err(format!(
                "invalid handoff status {other:?}; expected offered, armed, written, superseded, or expired"
            )),
        }
    }
}

/// Persisted target-owned handoff offer row.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HandoffOfferRecord {
    pub offer_id: String,
    #[serde(with = "item_id_uuid")]
    pub item_id: ItemId,
    pub from_device: String,
    pub to_device: String,
    pub status: HandoffStatus,
    pub created_at_ms: u64,
    pub updated_at_ms: u64,
    pub expires_at_ms: u64,
}

/// Validates and trims a device name for an inbox token.
pub fn validate_token_name(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("device name must not be empty".to_owned());
    }
    if trimmed.chars().count() > MAX_TOKEN_NAME_CHARS {
        return Err(format!(
            "device name must be at most {MAX_TOKEN_NAME_CHARS} characters"
        ));
    }
    if trimmed
        .chars()
        .any(|c| c.is_control() || matches!(c, '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}'))
    {
        return Err("device name must not contain control or bidi characters".to_owned());
    }
    Ok(trimmed.to_owned())
}

fn sanitize_audit_route(raw: &str) -> String {
    let path_only = raw.split(['?', '#']).next().unwrap_or("");
    let cleaned: String = path_only
        .chars()
        .filter(|c| !c.is_control())
        .take(MAX_AUDIT_ROUTE_CHARS)
        .collect();
    if cleaned.is_empty() {
        "/".to_owned()
    } else {
        cleaned
    }
}

fn sanitize_audit_field(raw: &str, max_chars: usize) -> String {
    raw.trim()
        .chars()
        .filter(|c| !c.is_control())
        .take(max_chars)
        .collect()
}

fn hash_inbox_token(token: &str) -> [u8; 32] {
    blake3::derive_key(TOKEN_HASH_CONTEXT, token.as_bytes())
}

fn hex_encode(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

fn hex_decode_32(hex: &str) -> Option<[u8; 32]> {
    let bytes = hex.as_bytes();
    if bytes.len() != 64 {
        return None;
    }
    let mut out = [0u8; 32];
    for (i, chunk) in bytes.as_chunks::<2>().0.iter().enumerate() {
        let hi = hex_nibble(chunk[0])?;
        let lo = hex_nibble(chunk[1])?;
        out[i] = (hi << 4) | lo;
    }
    Some(out)
}

const fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn load_tokens_in_tx(tx: &rusqlite::Transaction<'_>) -> Result<Vec<InboxTokenRecord>, StoreError> {
    let raw: Option<String> = tx
        .query_row(
            "SELECT value_json FROM settings WHERE key = ?1",
            params![SETTING_INBOX_TOKENS],
            |r| r.get(0),
        )
        .optional()?;
    raw.map(|s| serde_json::from_str(&s).map_err(StoreError::from))
        .transpose()
        .map(Option::unwrap_or_default)
}

fn save_tokens_in_tx(
    tx: &rusqlite::Transaction<'_>,
    tokens: &[InboxTokenRecord],
) -> Result<(), StoreError> {
    let json = serde_json::to_string(tokens)?;
    tx.execute(
        "INSERT INTO settings (key, value_json) VALUES (?1, ?2)
         ON CONFLICT(key) DO UPDATE SET value_json = excluded.value_json",
        params![SETTING_INBOX_TOKENS, json],
    )?;
    Ok(())
}

fn row_to_handoff_offer(row: &rusqlite::Row<'_>) -> rusqlite::Result<Option<HandoffOfferRecord>> {
    let offer_id = lossy_text(row, 0)?;
    let item_str = lossy_text(row, 1)?;
    let from_device = lossy_text(row, 2)?;
    let to_device = lossy_text(row, 3)?;
    let status_str = lossy_text(row, 4)?;
    let created_at_ms = u64::try_from(row.get::<_, i64>(5)?).unwrap_or(0);
    let updated_at_ms = u64::try_from(row.get::<_, i64>(6)?).unwrap_or(0);
    let expires_at_ms = u64::try_from(row.get::<_, i64>(7)?).unwrap_or(0);

    let (Ok(item_id), Ok(status)) = (
        ItemId::from_str(&item_str),
        HandoffStatus::from_str(&status_str),
    ) else {
        return Ok(None);
    };
    Ok(Some(HandoffOfferRecord {
        offer_id,
        item_id,
        from_device,
        to_device,
        status,
        created_at_ms,
        updated_at_ms,
        expires_at_ms,
    }))
}

fn expire_stale_handoffs_in_tx(
    tx: &rusqlite::Transaction<'_>,
    now_ms: u64,
) -> Result<(), StoreError> {
    tx.prepare_cached(
        "UPDATE handoff_offers
         SET status = 'expired', updated_at_ms = ?1
         WHERE status IN ('offered', 'armed') AND expires_at_ms <= ?1",
    )?
    .execute(params![to_i64(now_ms)])?;
    Ok(())
}

/// Looks up a previously persisted `(token_id, idempotency_key)` entry on an existing connection
/// or inside an active SQLite transaction.
pub(crate) fn lookup_inbox_idempotency_in_tx(
    conn: &rusqlite::Connection,
    token_id: &str,
    key: &str,
    payload_digest_hex: &str,
) -> Result<InboxIdempotencyLookup, StoreError> {
    let row: Option<(String, String, String, i64, i64)> = conn
        .prepare_cached(
            "SELECT payload_digest_hex, item_id, kind, byte_size, created_at_ms
             FROM inbox_idempotency
             WHERE token_id = ?1 AND idempotency_key = ?2",
        )?
        .query_row(params![token_id, key], |r| {
            Ok((
                lossy_text(r, 0)?,
                lossy_text(r, 1)?,
                lossy_text(r, 2)?,
                r.get(3)?,
                r.get(4)?,
            ))
        })
        .optional()?;
    let Some((stored_digest, item_str, kind_str, byte_size_raw, created_raw)) = row else {
        return Ok(InboxIdempotencyLookup::Miss);
    };
    let (Ok(item_id), Ok(kind)) = (
        ItemId::from_str(&item_str),
        ContentKind::from_str(&kind_str),
    ) else {
        return Ok(InboxIdempotencyLookup::Miss);
    };
    let digest_matches = stored_digest.len() == payload_digest_hex.len()
        && bool::from(
            stored_digest
                .as_bytes()
                .ct_eq(payload_digest_hex.as_bytes()),
        );
    if digest_matches {
        Ok(InboxIdempotencyLookup::Match(InboxIdempotencyRecord {
            item_id,
            kind,
            byte_size: u64::try_from(byte_size_raw).unwrap_or(0),
            created_at_ms: u64::try_from(created_raw).unwrap_or(0),
        }))
    } else {
        Ok(InboxIdempotencyLookup::Conflict)
    }
}

/// Persists an inbox idempotency key inside an active write transaction, pruning rows older than
/// 7 days or beyond the 1,024-row cap.
#[expect(clippy::too_many_arguments)]
pub(crate) fn record_inbox_idempotency_in_tx(
    tx: &rusqlite::Transaction<'_>,
    token_id: &str,
    key: &str,
    payload_digest_hex: &str,
    item_id: ItemId,
    kind: ContentKind,
    byte_size: u64,
    now_ms: u64,
) -> Result<(), StoreError> {
    let cutoff = now_ms.saturating_sub(IDEMPOTENCY_MAX_AGE_MS);
    let inserted = tx
        .prepare_cached(
            "INSERT OR IGNORE INTO inbox_idempotency (
                 token_id, idempotency_key, payload_digest_hex,
                 item_id, kind, byte_size, created_at_ms
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        )?
        .execute(params![
            token_id,
            key,
            payload_digest_hex,
            item_id.to_string(),
            kind.as_str(),
            to_i64(byte_size),
            to_i64(now_ms),
        ])?;
    if inserted == 0 {
        let stored_digest: Option<String> = tx
            .prepare_cached(
                "SELECT payload_digest_hex
                 FROM inbox_idempotency
                 WHERE token_id = ?1 AND idempotency_key = ?2",
            )?
            .query_row(params![token_id, key], |r| lossy_text(r, 0))
            .optional()?;
        let matches = stored_digest.as_deref().is_some_and(|existing| {
            existing.len() == payload_digest_hex.len()
                && bool::from(existing.as_bytes().ct_eq(payload_digest_hex.as_bytes()))
        });
        if !matches {
            return Err(StoreError::Io(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "idempotency key already exists with a different payload digest",
            )));
        }
    }
    tx.prepare_cached("DELETE FROM inbox_idempotency WHERE created_at_ms < ?1")?
        .execute(params![to_i64(cutoff)])?;
    tx.prepare_cached(
        "DELETE FROM inbox_idempotency
         WHERE seq NOT IN (
             SELECT seq FROM inbox_idempotency ORDER BY seq DESC LIMIT ?1
         )",
    )?
    .execute(params![IDEMPOTENCY_MAX_ROWS])?;
    Ok(())
}

fn prune_handoff_offers_in_tx(
    tx: &rusqlite::Transaction<'_>,
    now_ms: u64,
) -> Result<(), StoreError> {
    let cutoff = now_ms.saturating_sub(HANDOFF_MAX_AGE_MS);
    tx.prepare_cached(
        "DELETE FROM handoff_offers
         WHERE (status IN ('superseded', 'written') AND updated_at_ms < ?1)
            OR (status = 'expired' AND (updated_at_ms < ?1 OR expires_at_ms < ?1))",
    )?
    .execute(params![to_i64(cutoff)])?;
    let total: i64 = tx
        .prepare_cached("SELECT count(*) FROM handoff_offers")?
        .query_row([], |r| r.get(0))?;
    if total > HANDOFF_MAX_ROWS {
        let excess = total - HANDOFF_MAX_ROWS;
        let deleted_terminal = tx
            .prepare_cached(
                "DELETE FROM handoff_offers
                 WHERE seq IN (
                     SELECT seq FROM handoff_offers
                     WHERE status IN ('superseded', 'expired', 'written')
                     ORDER BY updated_at_ms ASC, seq ASC
                     LIMIT ?1
                 )",
            )?
            .execute(params![excess])?;
        let remaining_excess = excess - i64::try_from(deleted_terminal).unwrap_or(0);
        if remaining_excess > 0 {
            tx.prepare_cached(
                "DELETE FROM handoff_offers
                 WHERE seq IN (
                     SELECT seq FROM handoff_offers
                     ORDER BY seq ASC
                     LIMIT ?1
                 )",
            )?
            .execute(params![remaining_excess])?;
        }
    }
    Ok(())
}

impl ShelfStore {
    /// Creates and persists a new revocable inbox device token inside an immediate SQLite
    /// transaction using default scope-derived capabilities and the default 24h read window.
    pub fn create_inbox_token(
        &mut self,
        name: &str,
        scope: InboxTokenScope,
        clock: &dyn Clock,
    ) -> Result<CreatedInboxToken, StoreError> {
        self.create_inbox_token_with_options(name, scope, None, None, clock)
    }

    /// Creates and persists a new revocable inbox device token with optional explicit
    /// fine-grained capabilities and read age cap.
    pub fn create_inbox_token_with_options(
        &mut self,
        name: &str,
        scope: InboxTokenScope,
        capabilities: Option<Vec<InboxCapability>>,
        max_age_secs: Option<u64>,
        clock: &dyn Clock,
    ) -> Result<CreatedInboxToken, StoreError> {
        let clean_name = validate_token_name(name).map_err(|msg| {
            StoreError::Io(std::io::Error::new(std::io::ErrorKind::InvalidInput, msg))
        })?;
        let mut secret_bytes = [0u8; 32];
        getrandom::fill(&mut secret_bytes).map_err(|e| {
            StoreError::Io(std::io::Error::other(format!(
                "OS randomness failed while generating inbox token: {e}"
            )))
        })?;
        let mut id_bytes = [0u8; 6];
        getrandom::fill(&mut id_bytes).map_err(|e| {
            StoreError::Io(std::io::Error::other(format!(
                "OS randomness failed while generating inbox token ID: {e}"
            )))
        })?;

        let token = format!(
            "{INBOX_TOKEN_PREFIX}{}",
            URL_SAFE_NO_PAD.encode(secret_bytes)
        );
        let digest = hash_inbox_token(&token);
        let id = format!("tok_{}", hex_encode(&id_bytes));
        let now = clock.now_unix_ms();
        let normalized_caps = match capabilities {
            Some(mut caps) => {
                caps.sort();
                caps.dedup();
                caps
            }
            None => Vec::new(),
        };

        let record = InboxTokenRecord {
            id,
            name: clean_name,
            scope,
            secret_hash_hex: hex_encode(&digest),
            created_at_ms: now,
            last_used_at_ms: None,
            revoked_at_ms: None,
            capabilities: normalized_caps,
            max_age_secs,
        };

        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let mut tokens = load_tokens_in_tx(&tx)?;
        tokens.push(record.clone());
        save_tokens_in_tx(&tx, &tokens)?;
        tx.commit()?;

        Ok(CreatedInboxToken { record, token })
    }

    /// Lists inbox token records (excluding revoked tokens unless `include_revoked` is `true`).
    pub fn list_inbox_tokens(
        &self,
        include_revoked: bool,
    ) -> Result<Vec<InboxTokenRecord>, StoreError> {
        let mut tokens = self
            .get_setting::<Vec<InboxTokenRecord>>(SETTING_INBOX_TOKENS)?
            .unwrap_or_default();
        if !include_revoked {
            tokens.retain(InboxTokenRecord::is_active);
        }
        Ok(tokens)
    }

    /// Verifies a presented bearer token against stored active token hashes in constant time.
    pub fn verify_inbox_token(
        &self,
        candidate: &str,
    ) -> Result<Option<InboxTokenRecord>, StoreError> {
        if candidate.len() > MAX_CANDIDATE_TOKEN_BYTES || !candidate.starts_with(INBOX_TOKEN_PREFIX)
        {
            return Ok(None);
        }
        let candidate_digest = hash_inbox_token(candidate);
        let tokens = self
            .get_setting::<Vec<InboxTokenRecord>>(SETTING_INBOX_TOKENS)?
            .unwrap_or_default();
        let mut matched: Option<InboxTokenRecord> = None;
        for record in tokens {
            let Some(stored_digest) = hex_decode_32(&record.secret_hash_hex) else {
                continue;
            };
            if bool::from(candidate_digest.ct_eq(&stored_digest)) && record.is_active() {
                matched = Some(record);
            }
        }
        Ok(matched)
    }

    /// Updates `last_used_at_ms` for `token_id` if absent or older than `min_interval_ms`.
    ///
    /// Performs a read-only freshness pre-check before opening an immediate write transaction so
    /// bursts of read requests do not contend for SQLite's writer lock.
    pub fn touch_inbox_token(
        &mut self,
        token_id: &str,
        min_interval_ms: u64,
        clock: &dyn Clock,
    ) -> Result<(), StoreError> {
        let now = clock.now_unix_ms();
        let current = self
            .get_setting::<Vec<InboxTokenRecord>>(SETTING_INBOX_TOKENS)?
            .unwrap_or_default();
        let needs_write = current.iter().any(|r| {
            r.id == token_id
                && r.is_active()
                && r.last_used_at_ms
                    .is_none_or(|prev| now.saturating_sub(prev) >= min_interval_ms)
        });
        if !needs_write {
            return Ok(());
        }
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let mut tokens = load_tokens_in_tx(&tx)?;
        let mut changed = false;
        for record in &mut tokens {
            if record.id == token_id && record.is_active() {
                let stale = record
                    .last_used_at_ms
                    .is_none_or(|prev| now.saturating_sub(prev) >= min_interval_ms);
                if stale {
                    record.last_used_at_ms = Some(now);
                    changed = true;
                }
                break;
            }
        }
        if changed {
            save_tokens_in_tx(&tx, &tokens)?;
        }
        tx.commit()?;
        Ok(())
    }

    /// Revokes an active inbox token by exact `tok_...` ID or unique active device name.
    pub fn revoke_inbox_token(
        &mut self,
        id_or_name: &str,
        clock: &dyn Clock,
    ) -> Result<RevokeInboxOutcome, StoreError> {
        let target = id_or_name.trim();
        if target.is_empty() {
            return Ok(RevokeInboxOutcome::NotFound);
        }
        let now = clock.now_unix_ms();
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let mut tokens = load_tokens_in_tx(&tx)?;

        if let Some(record) = tokens.iter_mut().find(|t| t.is_active() && t.id == target) {
            record.revoked_at_ms = Some(now);
            let revoked = record.clone();
            save_tokens_in_tx(&tx, &tokens)?;
            tx.commit()?;
            return Ok(RevokeInboxOutcome::Revoked(revoked));
        }

        let needle = target.to_ascii_lowercase();
        let matching_indices: Vec<usize> = tokens
            .iter()
            .enumerate()
            .filter(|(_, t)| t.is_active() && t.name.to_ascii_lowercase() == needle)
            .map(|(i, _)| i)
            .collect();

        match matching_indices.as_slice() {
            [] => Ok(RevokeInboxOutcome::NotFound),
            [idx] => {
                tokens[*idx].revoked_at_ms = Some(now);
                let revoked = tokens[*idx].clone();
                save_tokens_in_tx(&tx, &tokens)?;
                tx.commit()?;
                Ok(RevokeInboxOutcome::Revoked(revoked))
            }
            many => Ok(RevokeInboxOutcome::Ambiguous(
                many.iter().map(|&i| tokens[i].clone()).collect(),
            )),
        }
    }

    /// Looks up a previously persisted `(token_id, idempotency_key)` entry in SQLite.
    pub fn lookup_inbox_idempotency(
        &self,
        token_id: &str,
        key: &str,
        payload_digest_hex: &str,
    ) -> Result<InboxIdempotencyLookup, StoreError> {
        lookup_inbox_idempotency_in_tx(&self.conn, token_id, key, payload_digest_hex)
    }

    /// Persists an inbox idempotency key inside an immediate transaction, pruning rows older
    /// than 7 days or beyond the 1,024-row cap.
    #[expect(clippy::too_many_arguments)]
    pub fn record_inbox_idempotency(
        &mut self,
        token_id: &str,
        key: &str,
        payload_digest_hex: &str,
        item_id: ItemId,
        kind: ContentKind,
        byte_size: u64,
        clock: &dyn Clock,
    ) -> Result<(), StoreError> {
        let now = clock.now_unix_ms();
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        record_inbox_idempotency_in_tx(
            &tx,
            token_id,
            key,
            payload_digest_hex,
            item_id,
            kind,
            byte_size,
            now,
        )?;
        tx.commit()?;
        Ok(())
    }

    /// Records one privacy-safe inbox audit entry (never storing raw query strings, headers, or
    /// clip body text) and caps the table at 2,000 rows.
    #[expect(clippy::too_many_arguments)]
    pub fn record_inbox_audit(
        &mut self,
        token_id: &str,
        device_name: &str,
        method: &str,
        route: &str,
        status_code: u16,
        item_id: Option<ItemId>,
        clock: &dyn Clock,
    ) -> Result<(), StoreError> {
        let now = clock.now_unix_ms();
        let clean_token_id = sanitize_audit_field(token_id, 64);
        let clean_device = sanitize_audit_field(device_name, MAX_TOKEN_NAME_CHARS);
        let clean_method = sanitize_audit_field(method, 16);
        let clean_route = sanitize_audit_route(route);
        let item_str = item_id.map(|id| id.to_string());

        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.prepare_cached(
            "INSERT INTO inbox_audit (
                 at_ms, token_id, device_name, route, method, status_code, item_id
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        )?
        .execute(params![
            to_i64(now),
            clean_token_id,
            clean_device,
            clean_route,
            clean_method,
            i64::from(status_code),
            item_str.as_deref(),
        ])?;
        tx.prepare_cached(
            "DELETE FROM inbox_audit
             WHERE seq NOT IN (
                 SELECT seq FROM inbox_audit ORDER BY seq DESC LIMIT ?1
             )",
        )?
        .execute(params![AUDIT_MAX_ROWS])?;
        tx.commit()?;
        Ok(())
    }

    /// Lists up to `limit` newest inbox audit entries, optionally filtered by `token_id`.
    pub fn list_inbox_audit(
        &self,
        token_id: Option<&str>,
        limit: usize,
    ) -> Result<Vec<InboxAuditEntry>, StoreError> {
        let bounded = i64::try_from(limit)
            .unwrap_or(AUDIT_MAX_ROWS)
            .clamp(0, AUDIT_MAX_ROWS);
        let map_row = |r: &rusqlite::Row<'_>| {
            let seq: i64 = r.get(0)?;
            let at_ms = u64::try_from(r.get::<_, i64>(1)?).unwrap_or(0);
            let token_id = lossy_text(r, 2)?;
            let device_name = lossy_text(r, 3)?;
            let route = lossy_text(r, 4)?;
            let method = lossy_text(r, 5)?;
            let status_code = u16::try_from(r.get::<_, i64>(6)?).unwrap_or(0);
            let item_raw: Option<String> = r.get(7)?;
            let item_id = item_raw.as_deref().and_then(|s| ItemId::from_str(s).ok());
            Ok(InboxAuditEntry {
                seq,
                at_ms,
                token_id,
                device_name,
                method,
                route,
                status_code,
                item_id,
            })
        };
        let entries = if let Some(tid) = token_id {
            let mut stmt = self.conn.prepare_cached(
                "SELECT seq, at_ms, token_id, device_name, route, method, status_code, item_id
                 FROM inbox_audit
                 WHERE token_id = ?1
                 ORDER BY seq DESC
                 LIMIT ?2",
            )?;
            let rows = stmt.query_map(params![tid, bounded], map_row)?;
            rows.collect::<Result<Vec<_>, _>>()?
        } else {
            let mut stmt = self.conn.prepare_cached(
                "SELECT seq, at_ms, token_id, device_name, route, method, status_code, item_id
                 FROM inbox_audit
                 ORDER BY seq DESC
                 LIMIT ?1",
            )?;
            let rows = stmt.query_map(params![bounded], map_row)?;
            rows.collect::<Result<Vec<_>, _>>()?
        };
        Ok(entries)
    }

    /// Creates a target-owned handoff offer inside an immediate transaction, superseding any
    /// prior active `offered` slot for `to_device` and emitting a metadata-only
    /// [`EVENT_KIND_HANDOFF`] durable event in `clip_events`.
    pub fn create_handoff_offer(
        &mut self,
        item_id: ItemId,
        from_device: &str,
        to_device: &str,
        ttl_secs: u64,
        clock: &dyn Clock,
    ) -> Result<HandoffOfferRecord, StoreError> {
        let clean_from = validate_token_name(from_device).map_err(|msg| {
            StoreError::Io(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!("invalid from_device: {msg}"),
            ))
        })?;
        let clean_to = validate_token_name(to_device).map_err(|msg| {
            StoreError::Io(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!("invalid to_device: {msg}"),
            ))
        })?;
        let clamped_ttl = if ttl_secs == 0 {
            DEFAULT_HANDOFF_TTL_SECS
        } else {
            ttl_secs.clamp(MIN_HANDOFF_TTL_SECS, MAX_HANDOFF_TTL_SECS)
        };
        let mut id_bytes = [0u8; 6];
        getrandom::fill(&mut id_bytes).map_err(|e| {
            StoreError::Io(std::io::Error::other(format!(
                "OS randomness failed while generating handoff offer ID: {e}"
            )))
        })?;
        let offer_id = format!("off_{}", hex_encode(&id_bytes));
        let now = clock.now_unix_ms();
        let expires_at_ms = now.saturating_add(clamped_ttl.saturating_mul(1_000));
        let item_id_str = item_id.to_string();

        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        expire_stale_handoffs_in_tx(&tx, now)?;
        tx.prepare_cached(
            "UPDATE handoff_offers
             SET status = 'superseded', updated_at_ms = ?1
             WHERE to_device = ?2 AND status = 'offered'",
        )?
        .execute(params![to_i64(now), clean_to])?;
        tx.prepare_cached(
            "INSERT INTO handoff_offers (
                 offer_id, item_id, from_device, to_device, status,
                 created_at_ms, updated_at_ms, expires_at_ms
             ) VALUES (?1, ?2, ?3, ?4, 'offered', ?5, ?5, ?6)",
        )?
        .execute(params![
            offer_id,
            item_id_str,
            clean_from,
            clean_to,
            to_i64(now),
            to_i64(expires_at_ms),
        ])?;
        record_event_in_tx(
            &tx,
            now,
            Some(&item_id_str),
            EVENT_KIND_HANDOFF,
            Some(&clean_from),
            Some(&clean_to),
            Some(&offer_id),
        )?;
        prune_handoff_offers_in_tx(&tx, now)?;
        tx.commit()?;

        Ok(HandoffOfferRecord {
            offer_id,
            item_id,
            from_device: clean_from,
            to_device: clean_to,
            status: HandoffStatus::Offered,
            created_at_ms: now,
            updated_at_ms: now,
            expires_at_ms,
        })
    }

    /// Lists handoff offers (newest first), first marking any expired `offered`/`armed` rows as
    /// `expired`.
    pub fn list_handoff_offers(
        &mut self,
        to_device: Option<&str>,
        include_inactive: bool,
        clock: &dyn Clock,
    ) -> Result<Vec<HandoffOfferRecord>, StoreError> {
        let now = clock.now_unix_ms();
        let has_expired: bool = self.conn.query_row(
            "SELECT EXISTS(
                 SELECT 1 FROM handoff_offers
                 WHERE status IN ('offered', 'armed') AND expires_at_ms <= ?1
             )",
            params![to_i64(now)],
            |r| r.get(0),
        )?;
        if has_expired {
            let tx = self
                .conn
                .transaction_with_behavior(TransactionBehavior::Immediate)?;
            expire_stale_handoffs_in_tx(&tx, now)?;
            tx.commit()?;
        }

        let mut out = Vec::new();
        match (to_device, include_inactive) {
            (Some(target), true) => {
                let mut stmt = self.conn.prepare_cached(
                    "SELECT offer_id, item_id, from_device, to_device, status,
                            created_at_ms, updated_at_ms, expires_at_ms
                     FROM handoff_offers
                     WHERE to_device = ?1
                     ORDER BY seq DESC
                     LIMIT ?2",
                )?;
                let rows =
                    stmt.query_map(params![target, HANDOFF_LIST_LIMIT], row_to_handoff_offer)?;
                for row in rows {
                    if let Some(offer) = row? {
                        out.push(offer);
                    }
                }
            }
            (Some(target), false) => {
                let mut stmt = self.conn.prepare_cached(
                    "SELECT offer_id, item_id, from_device, to_device, status,
                            created_at_ms, updated_at_ms, expires_at_ms
                     FROM handoff_offers
                     WHERE to_device = ?1 AND status IN ('offered', 'armed')
                     ORDER BY seq DESC
                     LIMIT ?2",
                )?;
                let rows =
                    stmt.query_map(params![target, HANDOFF_LIST_LIMIT], row_to_handoff_offer)?;
                for row in rows {
                    if let Some(offer) = row? {
                        out.push(offer);
                    }
                }
            }
            (None, true) => {
                let mut stmt = self.conn.prepare_cached(
                    "SELECT offer_id, item_id, from_device, to_device, status,
                            created_at_ms, updated_at_ms, expires_at_ms
                     FROM handoff_offers
                     ORDER BY seq DESC
                     LIMIT ?1",
                )?;
                let rows = stmt.query_map(params![HANDOFF_LIST_LIMIT], row_to_handoff_offer)?;
                for row in rows {
                    if let Some(offer) = row? {
                        out.push(offer);
                    }
                }
            }
            (None, false) => {
                let mut stmt = self.conn.prepare_cached(
                    "SELECT offer_id, item_id, from_device, to_device, status,
                            created_at_ms, updated_at_ms, expires_at_ms
                     FROM handoff_offers
                     WHERE status IN ('offered', 'armed')
                     ORDER BY seq DESC
                     LIMIT ?1",
                )?;
                let rows = stmt.query_map(params![HANDOFF_LIST_LIMIT], row_to_handoff_offer)?;
                for row in rows {
                    if let Some(offer) = row? {
                        out.push(offer);
                    }
                }
            }
        }
        Ok(out)
    }

    /// Transitions an existing handoff offer to `next` after expiring stale active rows.
    ///
    /// Returns `Ok(None)` when `offer_id` does not exist. Rejects transitions out of a terminal
    /// state (`written`, `superseded`, `expired`) unless `next` matches the current status.
    pub fn transition_handoff_offer(
        &mut self,
        offer_id: &str,
        next: HandoffStatus,
        clock: &dyn Clock,
    ) -> Result<Option<HandoffOfferRecord>, StoreError> {
        let now = clock.now_unix_ms();
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        expire_stale_handoffs_in_tx(&tx, now)?;
        let current: Option<HandoffOfferRecord> = tx
            .prepare_cached(
                "SELECT offer_id, item_id, from_device, to_device, status,
                        created_at_ms, updated_at_ms, expires_at_ms
                 FROM handoff_offers
                 WHERE offer_id = ?1",
            )?
            .query_row(params![offer_id], row_to_handoff_offer)
            .optional()?
            .flatten();
        let Some(mut offer) = current else {
            return Ok(None);
        };
        if offer.status == next {
            tx.commit()?;
            return Ok(Some(offer));
        }
        let allowed = matches!(
            (offer.status, next),
            (
                HandoffStatus::Offered,
                HandoffStatus::Armed
                    | HandoffStatus::Written
                    | HandoffStatus::Superseded
                    | HandoffStatus::Expired
            ) | (
                HandoffStatus::Armed,
                HandoffStatus::Written | HandoffStatus::Superseded | HandoffStatus::Expired
            )
        );
        if !allowed {
            return Err(StoreError::Io(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!(
                    "cannot transition handoff offer {offer_id} from {} to {}",
                    offer.status, next
                ),
            )));
        }
        tx.prepare_cached(
            "UPDATE handoff_offers SET status = ?1, updated_at_ms = ?2 WHERE offer_id = ?3",
        )?
        .execute(params![next.as_str(), to_i64(now), offer_id])?;
        tx.commit()?;
        offer.status = next;
        offer.updated_at_ms = now;
        Ok(Some(offer))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::StoreConfig;
    use crate::tests::{capture, rep, text};
    use shelf_core::FakeClock;
    use shelf_protocol::DeviceId;

    fn open_store(dir: &std::path::Path) -> ShelfStore {
        ShelfStore::open(&StoreConfig::new(dir.to_path_buf()), DeviceId::new("box")).unwrap()
    }

    #[test]
    fn create_verify_touch_and_revoke_lifecycle() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = open_store(dir.path());
        let clock = FakeClock::new(1_766_700_000_000);

        let created = store
            .create_inbox_token("Motorola Edge 30 Neo", InboxTokenScope::ReadWrite, &clock)
            .unwrap();
        assert!(created.token.starts_with(INBOX_TOKEN_PREFIX));
        assert!(created.record.id.starts_with("tok_"));
        assert_ne!(created.record.secret_hash_hex, created.token);
        assert!(!created.record.secret_hash_hex.contains(&created.token));
        assert!(!created.record.has_capability(InboxCapability::ArchiveRead));
        assert_eq!(
            created.record.effective_max_age_secs(),
            Some(DEFAULT_INBOX_MAX_AGE_SECS)
        );

        let verified = store.verify_inbox_token(&created.token).unwrap().unwrap();
        assert_eq!(verified.id, created.record.id);
        assert_eq!(verified.name, "Motorola Edge 30 Neo");
        assert_eq!(verified.scope, InboxTokenScope::ReadWrite);
        assert!(verified.last_used_at_ms.is_none());

        assert!(
            store
                .verify_inbox_token("shf_wrong_secret")
                .unwrap()
                .is_none()
        );
        assert!(store.verify_inbox_token("").unwrap().is_none());

        clock.advance(5_000);
        store
            .touch_inbox_token(&created.record.id, 60_000, &clock)
            .unwrap();
        let touched = store.verify_inbox_token(&created.token).unwrap().unwrap();
        assert_eq!(touched.last_used_at_ms, Some(1_766_700_005_000));

        // Throttled inside 60s window.
        clock.advance(10_000);
        store
            .touch_inbox_token(&created.record.id, 60_000, &clock)
            .unwrap();
        let throttled = store.verify_inbox_token(&created.token).unwrap().unwrap();
        assert_eq!(throttled.last_used_at_ms, Some(1_766_700_005_000));

        // Revocation takes effect immediately.
        clock.advance(60_000);
        let outcome = store
            .revoke_inbox_token("motorola edge 30 neo", &clock)
            .unwrap();
        let RevokeInboxOutcome::Revoked(revoked) = outcome else {
            panic!("expected Revoked, got {outcome:?}");
        };
        assert_eq!(revoked.id, created.record.id);
        assert!(revoked.revoked_at_ms.is_some());
        assert!(store.verify_inbox_token(&created.token).unwrap().is_none());
        assert!(store.list_inbox_tokens(false).unwrap().is_empty());
        assert_eq!(store.list_inbox_tokens(true).unwrap().len(), 1);
    }

    #[test]
    fn legacy_token_json_deserializes_and_derives_defaults() {
        let legacy_json = r#"{
            "id": "tok_001122334455",
            "name": "Old Phone",
            "scope": "read-write",
            "secret_hash_hex": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            "created_at_ms": 1766700000000
        }"#;
        let rec: InboxTokenRecord = serde_json::from_str(legacy_json).unwrap();
        assert!(rec.capabilities.is_empty());
        assert!(rec.max_age_secs.is_none());
        let mut expected = vec![
            InboxCapability::ClipWrite,
            InboxCapability::NowRead,
            InboxCapability::SearchRead,
            InboxCapability::EventsSubscribe,
            InboxCapability::Trigger,
            InboxCapability::HandoffOffer,
        ];
        expected.sort();
        assert_eq!(rec.effective_capabilities(), expected);
        assert!(!rec.has_capability(InboxCapability::ArchiveRead));
        assert!(!rec.has_capability(InboxCapability::AskRespond));
        assert_eq!(
            rec.effective_max_age_secs(),
            Some(DEFAULT_INBOX_MAX_AGE_SECS)
        );

        let ro: InboxTokenRecord = serde_json::from_str(
            r#"{
                "id": "tok_111111111111",
                "name": "RO",
                "scope": "read-only",
                "secret_hash_hex": "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
                "created_at_ms": 1766700000000
            }"#,
        )
        .unwrap();
        assert_eq!(
            ro.effective_capabilities(),
            vec![
                InboxCapability::NowRead,
                InboxCapability::SearchRead,
                InboxCapability::EventsSubscribe,
            ]
        );
        assert!(!ro.has_capability(InboxCapability::ClipWrite));

        let wo: InboxTokenRecord = serde_json::from_str(
            r#"{
                "id": "tok_222222222222",
                "name": "WO",
                "scope": "write-only",
                "secret_hash_hex": "cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc",
                "created_at_ms": 1766700000000
            }"#,
        )
        .unwrap();
        assert_eq!(
            wo.effective_capabilities(),
            vec![InboxCapability::ClipWrite]
        );

        // Legacy fields remain omitted when serializing default records.
        let encoded = serde_json::to_string(&rec).unwrap();
        assert!(!encoded.contains("capabilities"));
        assert!(!encoded.contains("max_age_secs"));

        // Capability round-trip over Display/FromStr/serde.
        assert_eq!(InboxCapability::ALL.len(), 8);
        for cap in InboxCapability::ALL {
            assert_eq!(InboxCapability::from_str(cap.as_str()).unwrap(), cap);
            assert_eq!(cap.to_string(), cap.as_str());
            let json = serde_json::to_string(&cap).unwrap();
            assert_eq!(json, format!("\"{}\"", cap.as_str()));
            assert_eq!(serde_json::from_str::<InboxCapability>(&json).unwrap(), cap);
        }
        assert!(InboxCapability::from_str("delete:all").is_err());
    }

    #[test]
    fn custom_capabilities_and_archive_read_override_max_age() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = open_store(dir.path());
        let clock = FakeClock::new(1_766_700_000_000);

        let limited = store
            .create_inbox_token_with_options(
                "Short Window",
                InboxTokenScope::ReadOnly,
                Some(vec![
                    InboxCapability::SearchRead,
                    InboxCapability::NowRead,
                    InboxCapability::SearchRead,
                ]),
                Some(3_600),
                &clock,
            )
            .unwrap();
        assert_eq!(
            limited.record.capabilities,
            vec![InboxCapability::NowRead, InboxCapability::SearchRead]
        );
        assert!(limited.record.has_capability(InboxCapability::NowRead));
        assert!(
            !limited
                .record
                .has_capability(InboxCapability::EventsSubscribe)
        );
        assert!(!limited.record.has_capability(InboxCapability::ClipWrite));
        assert_eq!(limited.record.effective_max_age_secs(), Some(3_600));

        let archive = store
            .create_inbox_token_with_options(
                "Archive Phone",
                InboxTokenScope::ReadWrite,
                Some(vec![
                    InboxCapability::ArchiveRead,
                    InboxCapability::SearchRead,
                ]),
                Some(300),
                &clock,
            )
            .unwrap();
        assert!(archive.record.has_capability(InboxCapability::ArchiveRead));
        assert_eq!(archive.record.effective_max_age_secs(), None);

        let verified = store.verify_inbox_token(&archive.token).unwrap().unwrap();
        assert_eq!(verified.effective_max_age_secs(), None);
        assert_eq!(
            verified.effective_capabilities(),
            vec![InboxCapability::SearchRead, InboxCapability::ArchiveRead]
        );
    }

    #[test]
    fn duplicate_device_names_require_id_on_revoke_and_never_store_plaintext() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = open_store(dir.path());
        let clock = FakeClock::new(1_766_700_000_000);

        let a = store
            .create_inbox_token("iPhone", InboxTokenScope::ReadOnly, &clock)
            .unwrap();
        let b = store
            .create_inbox_token("iPhone", InboxTokenScope::WriteOnly, &clock)
            .unwrap();
        assert_ne!(a.token, b.token);
        assert_ne!(a.record.id, b.record.id);

        let amb = store.revoke_inbox_token("iPhone", &clock).unwrap();
        assert!(matches!(amb, RevokeInboxOutcome::Ambiguous(ref v) if v.len() == 2));

        let ok = store.revoke_inbox_token(&a.record.id, &clock).unwrap();
        assert!(matches!(ok, RevokeInboxOutcome::Revoked(r) if r.id == a.record.id));
        assert!(store.verify_inbox_token(&a.token).unwrap().is_none());
        assert!(store.verify_inbox_token(&b.token).unwrap().is_some());

        // Plaintext secrets never appear anywhere in the settings row.
        let raw_json: String = store
            .conn
            .query_row(
                "SELECT value_json FROM settings WHERE key = ?1",
                params![SETTING_INBOX_TOKENS],
                |r| r.get(0),
            )
            .unwrap();
        assert!(!raw_json.contains(&a.token));
        assert!(!raw_json.contains(&b.token));
    }

    #[test]
    fn rejects_control_chars_and_empty_device_names() {
        assert!(validate_token_name("   ").is_err());
        assert!(validate_token_name("phone\nnewline").is_err());
        assert!(validate_token_name("bad\u{202E}bidi").is_err());
        assert!(validate_token_name(&"a".repeat(65)).is_err());
        assert_eq!(validate_token_name("  OnePlus  ").unwrap(), "OnePlus");
    }

    #[test]
    fn idempotency_persists_across_reopen_detects_conflict_and_prunes() {
        let dir = tempfile::tempdir().unwrap();
        let clock = FakeClock::new(1_766_700_000_000);
        let item = capture(
            &mut open_store(dir.path()),
            &[vec![rep("public.utf8-plain-text", b"hello")]],
            None,
            &clock,
        );
        let item_id = item.id;

        {
            let mut store = open_store(dir.path());
            assert_eq!(
                store
                    .lookup_inbox_idempotency("tok_a", "key-1", "deadbeef")
                    .unwrap(),
                InboxIdempotencyLookup::Miss
            );
            store
                .record_inbox_idempotency(
                    "tok_a",
                    "key-1",
                    "deadbeef",
                    item_id,
                    ContentKind::Text,
                    5,
                    &clock,
                )
                .unwrap();
            assert_eq!(
                store
                    .lookup_inbox_idempotency("tok_a", "key-1", "cafebabe")
                    .unwrap(),
                InboxIdempotencyLookup::Conflict
            );
            // Same key under a different token is isolated.
            assert_eq!(
                store
                    .lookup_inbox_idempotency("tok_b", "key-1", "deadbeef")
                    .unwrap(),
                InboxIdempotencyLookup::Miss
            );
        }

        // Survives reopen.
        let mut store = open_store(dir.path());
        assert_eq!(
            store
                .lookup_inbox_idempotency("tok_a", "key-1", "deadbeef")
                .unwrap(),
            InboxIdempotencyLookup::Match(InboxIdempotencyRecord {
                item_id,
                kind: ContentKind::Text,
                byte_size: 5,
                created_at_ms: 1_766_700_000_000,
            })
        );

        // Age pruning removes entries older than 7 days when a new entry is written.
        clock.advance(IDEMPOTENCY_MAX_AGE_MS + 1);
        store
            .record_inbox_idempotency(
                "tok_a",
                "key-fresh",
                "010203",
                item_id,
                ContentKind::Link,
                12,
                &clock,
            )
            .unwrap();
        assert_eq!(
            store
                .lookup_inbox_idempotency("tok_a", "key-1", "deadbeef")
                .unwrap(),
            InboxIdempotencyLookup::Miss
        );
        assert!(matches!(
            store
                .lookup_inbox_idempotency("tok_a", "key-fresh", "010203")
                .unwrap(),
            InboxIdempotencyLookup::Match(_)
        ));
    }

    #[test]
    fn audit_log_strips_queries_and_caps_rows() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = open_store(dir.path());
        let clock = FakeClock::new(1_766_700_000_000);

        store
            .record_inbox_audit(
                "tok_1",
                "OnePlus",
                "GET",
                "/search?q=super-secret-query#frag",
                200,
                None,
                &clock,
            )
            .unwrap();
        let rows = store.list_inbox_audit(Some("tok_1"), 10).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].route, "/search");
        assert!(!rows[0].route.contains("super-secret-query"));
        assert!(!rows[0].route.contains("frag"));

        for i in 0..2_005 {
            clock.advance(1);
            store
                .record_inbox_audit(
                    "tok_bulk",
                    "Phone",
                    "GET",
                    &format!("/now?n={i}"),
                    200,
                    None,
                    &clock,
                )
                .unwrap();
        }
        let all = store.list_inbox_audit(None, 5_000).unwrap();
        assert_eq!(all.len(), 2_000);
        assert!(
            store
                .list_inbox_audit(Some("tok_1"), 10)
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn handoff_offer_lifecycle_supersede_expiry_and_erase_cleanup() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = open_store(dir.path());
        let clock = FakeClock::new(1_766_700_000_000);

        let item1 = capture(
            &mut store,
            &[vec![text("first handoff payload")]],
            None,
            &clock,
        )
        .id;
        let item2 = capture(
            &mut store,
            &[vec![text("second handoff payload")]],
            None,
            &clock,
        )
        .id;

        // TTL clamps to 10..=3600 and defaults 0 -> 300.
        let o1 = store
            .create_handoff_offer(item1, "OnePlus", "mac", 2, &clock)
            .unwrap();
        assert_eq!(o1.expires_at_ms, 1_766_700_010_000);
        assert_eq!(o1.status, HandoffStatus::Offered);

        let o2 = store
            .create_handoff_offer(item2, "OnePlus", "mac", 0, &clock)
            .unwrap();
        assert_eq!(o2.expires_at_ms, 1_766_700_300_000);

        let active = store
            .list_handoff_offers(Some("mac"), false, &clock)
            .unwrap();
        assert_eq!(active.len(), 1);
        assert_eq!(active[0].offer_id, o2.offer_id);

        let all = store
            .list_handoff_offers(Some("mac"), true, &clock)
            .unwrap();
        let old = all.iter().find(|o| o.offer_id == o1.offer_id).unwrap();
        assert_eq!(old.status, HandoffStatus::Superseded);

        // Durable handoff_offered events were emitted.
        let events = store.events_after(0, 20).unwrap();
        let handoff_events: Vec<_> = events
            .iter()
            .filter(|e| e.kind == EVENT_KIND_HANDOFF)
            .collect();
        assert_eq!(handoff_events.len(), 2);
        assert_eq!(handoff_events[0].actor_name.as_deref(), Some("OnePlus"));
        assert_eq!(handoff_events[0].source.as_deref(), Some("mac"));
        assert_eq!(
            handoff_events[0].detail.as_deref(),
            Some(o1.offer_id.as_str())
        );

        // Transition o2: Offered -> Armed -> Written.
        clock.advance(5_000);
        let armed = store
            .transition_handoff_offer(&o2.offer_id, HandoffStatus::Armed, &clock)
            .unwrap()
            .unwrap();
        assert_eq!(armed.status, HandoffStatus::Armed);
        let written = store
            .transition_handoff_offer(&o2.offer_id, HandoffStatus::Written, &clock)
            .unwrap()
            .unwrap();
        assert_eq!(written.status, HandoffStatus::Written);
        assert!(
            store
                .transition_handoff_offer(&o2.offer_id, HandoffStatus::Offered, &clock)
                .is_err()
        );

        // Expiry path.
        let o3 = store
            .create_handoff_offer(item1, "Linux", "mac", 10, &clock)
            .unwrap();
        clock.advance(10_000);
        assert!(
            store
                .list_handoff_offers(Some("mac"), false, &clock)
                .unwrap()
                .is_empty()
        );
        let after_exp = store
            .list_handoff_offers(Some("mac"), true, &clock)
            .unwrap();
        let o3_now = after_exp
            .iter()
            .find(|o| o.offer_id == o3.offer_id)
            .unwrap();
        assert_eq!(o3_now.status, HandoffStatus::Expired);

        // Permanent erase removes matching handoff_offers and inbox_idempotency rows.
        store
            .record_inbox_idempotency(
                "tok_x",
                "idem-erase",
                "abcdef",
                item1,
                ContentKind::Text,
                21,
                &clock,
            )
            .unwrap();
        let report = store.erase_item(item1, &clock).unwrap();
        assert_eq!(report.erased, 1);
        assert_eq!(
            store
                .lookup_inbox_idempotency("tok_x", "idem-erase", "abcdef")
                .unwrap(),
            InboxIdempotencyLookup::Miss
        );
        let remaining = store.list_handoff_offers(None, true, &clock).unwrap();
        assert!(remaining.iter().all(|o| o.item_id != item1));
        assert!(remaining.iter().any(|o| o.item_id == item2));
    }

    #[test]
    fn record_inbox_idempotency_rejects_conflicting_digest() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = open_store(dir.path());
        let clock = FakeClock::new(1_766_700_000_000);
        let item = capture(
            &mut store,
            &[vec![rep("public.utf8-plain-text", b"payload")]],
            None,
            &clock,
        );
        store
            .record_inbox_idempotency(
                "tok_1",
                "k1",
                "digest_a",
                item.id,
                ContentKind::Text,
                7,
                &clock,
            )
            .unwrap();
        // Matching digest is idempotent.
        store
            .record_inbox_idempotency(
                "tok_1",
                "k1",
                "digest_a",
                item.id,
                ContentKind::Text,
                7,
                &clock,
            )
            .unwrap();
        // Conflicting digest returns an error without overwriting the stored record.
        assert!(
            store
                .record_inbox_idempotency(
                    "tok_1",
                    "k1",
                    "digest_b",
                    item.id,
                    ContentKind::Text,
                    7,
                    &clock,
                )
                .is_err()
        );
        assert_eq!(
            store
                .lookup_inbox_idempotency("tok_1", "k1", "digest_a")
                .unwrap(),
            InboxIdempotencyLookup::Match(InboxIdempotencyRecord {
                item_id: item.id,
                kind: ContentKind::Text,
                byte_size: 7,
                created_at_ms: 1_766_700_000_000,
            })
        );
    }

    #[test]
    fn handoff_offers_prune_old_terminal_cap_rows_and_limit_listing() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = open_store(dir.path());
        let clock = FakeClock::new(1_766_700_000_000);
        let item = capture(&mut store, &[vec![text("handoff clip")]], None, &clock).id;

        // Seed 505 offers for the same target so 504 are superseded terminal rows.
        for _ in 0..505 {
            clock.advance(1);
            store
                .create_handoff_offer(item, "OnePlus", "mac", 300, &clock)
                .unwrap();
        }
        let total: i64 = store
            .conn
            .query_row("SELECT count(*) FROM handoff_offers", [], |r| r.get(0))
            .unwrap();
        assert_eq!(total, HANDOFF_MAX_ROWS);

        let listed = store
            .list_handoff_offers(Some("mac"), true, &clock)
            .unwrap();
        assert_eq!(listed.len(), usize::try_from(HANDOFF_LIST_LIMIT).unwrap());

        // Terminal offers older than 7 days (including the expired 505th offer) are pruned on the next create.
        clock.advance(300_000 + HANDOFF_MAX_AGE_MS + 1);
        let fresh = store
            .create_handoff_offer(item, "OnePlus", "mac", 300, &clock)
            .unwrap();
        let remaining = store
            .list_handoff_offers(Some("mac"), true, &clock)
            .unwrap();
        assert_eq!(remaining.len(), 1);
        assert_eq!(remaining[0].offer_id, fresh.offer_id);
    }
}
