//! Hashed, revocable per-device bearer tokens for `shelf inbox` (F7 Stage 1).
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
use subtle::ConstantTimeEq;

use crate::{ShelfStore, StoreError};

/// Settings key holding serialized [`InboxTokenRecord`] entries.
pub const SETTING_INBOX_TOKENS: &str = "inbox_tokens";
/// Prefix on every generated `shelf inbox` bearer token.
pub const INBOX_TOKEN_PREFIX: &str = "shf_";
/// Maximum character length of a token's human-readable device name.
pub const MAX_TOKEN_NAME_CHARS: usize = 64;
/// Maximum byte length accepted when hashing a presented bearer token.
const MAX_CANDIDATE_TOKEN_BYTES: usize = 256;
/// Domain-separation context for BLAKE3 token digests.
const TOKEN_HASH_CONTEXT: &str = "fairly-certain.shelf.inbox.token.v1";

/// Allowed capabilities of an inbox device token.
///
/// Stage 1 rule: phone tokens can add clips, read Now, and search. They can never delete,
/// modify settings, or touch the host's live clipboard.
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

/// Persisted metadata for one inbox device token (never stores the plaintext secret).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InboxTokenRecord {
    /// Stable short token identifier (`tok_<12 hex>`), safe to log and pass to `revoke`.
    pub id: String,
    /// Human-readable device label credited on clips sent with this token.
    pub name: String,
    /// Capability scope (`read-write`, `read-only`, or `write-only`).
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
}

impl InboxTokenRecord {
    /// Returns `true` while the token has not been revoked.
    #[must_use]
    pub const fn is_active(&self) -> bool {
        self.revoked_at_ms.is_none()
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

impl ShelfStore {
    /// Creates and persists a new revocable inbox device token inside an immediate SQLite
    /// transaction. Returns the plaintext bearer secret once.
    pub fn create_inbox_token(
        &mut self,
        name: &str,
        scope: InboxTokenScope,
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

        let record = InboxTokenRecord {
            id,
            name: clean_name,
            scope,
            secret_hash_hex: hex_encode(&digest),
            created_at_ms: now,
            last_used_at_ms: None,
            revoked_at_ms: None,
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
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::StoreConfig;
    use shelf_core::FakeClock;
    use shelf_protocol::DeviceId;

    #[test]
    fn create_verify_touch_and_revoke_lifecycle() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = ShelfStore::open(
            &StoreConfig::new(dir.path().to_path_buf()),
            DeviceId::new("box"),
        )
        .unwrap();
        let clock = FakeClock::new(1_766_700_000_000);

        let created = store
            .create_inbox_token("Motorola Edge 30 Neo", InboxTokenScope::ReadWrite, &clock)
            .unwrap();
        assert!(created.token.starts_with(INBOX_TOKEN_PREFIX));
        assert!(created.record.id.starts_with("tok_"));
        assert_ne!(created.record.secret_hash_hex, created.token);
        assert!(!created.record.secret_hash_hex.contains(&created.token));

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
    fn duplicate_device_names_require_id_on_revoke_and_never_store_plaintext() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = ShelfStore::open(
            &StoreConfig::new(dir.path().to_path_buf()),
            DeviceId::new("box"),
        )
        .unwrap();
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
}
