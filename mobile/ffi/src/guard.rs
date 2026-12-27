//! Cross-platform clipboard echo, recency, and undo guard matching `ClipboardGuard.kt`.

use std::collections::VecDeque;
use std::sync::Mutex;

use sha2::{Digest, Sha256};

pub const EXTRA_SHELF_ORIGIN: &str = "dev.fairlycertain.shelf.origin";
pub const EXTRA_SHELF_ITEM_ID: &str = "dev.fairlycertain.shelf.item_id";
pub const LOCAL_RECENCY_GUARD_MS: i64 = 60_000;
pub const ECHO_SUPPRESSION_MS: i64 = 10_000;
pub const MAX_CLIPBOARD_BYTES: usize = 262_144;

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct LocalBoardSnapshot {
    pub is_sensitive: bool,
    pub timestamp_ms: i64,
    pub is_from_shelf: bool,
    pub current_text: Option<String>,
    pub is_board_readable: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Enum)]
pub enum ApplyDecision {
    ApplySilently,
    ConfirmNotification { reason: String },
    SkipEcho,
    SkipAgentOffer,
    WriteFailed { reason: String },
}

#[derive(Debug)]
struct EchoEntry {
    digest: [u8; 32],
    recorded_at_ms: i64,
}

#[derive(Debug, Default)]
struct GuardState {
    echo_ring: VecDeque<EchoEntry>,
    before_image_text: Option<String>,
    last_written_digest: Option<[u8; 32]>,
    last_written_item_id: Option<String>,
}

impl GuardState {
    fn prune_echo_ring(&mut self, now_ms: i64) {
        self.echo_ring.retain(|entry| {
            now_ms >= entry.recorded_at_ms
                && now_ms.saturating_sub(entry.recorded_at_ms) < ECHO_SUPPRESSION_MS
        });
    }

    fn record_echo(&mut self, digest: [u8; 32], now_ms: i64) {
        self.prune_echo_ring(now_ms);
        self.echo_ring.push_back(EchoEntry {
            digest,
            recorded_at_ms: now_ms,
        });
    }

    fn contains_digest(&self, digest: &[u8; 32]) -> bool {
        self.echo_ring.iter().any(|entry| &entry.digest == digest)
    }

    fn matches_last_write(
        &self,
        current_board_text: Option<&str>,
        current_board_is_from_shelf: bool,
    ) -> bool {
        let Some(expected) = self.last_written_digest else {
            return false;
        };
        match current_board_text {
            Some(text) => sha256_bytes(text) == expected,
            None => current_board_is_from_shelf,
        }
    }
}

/// Thread-safe clipboard echo, recency, and undo guard handle exported via UniFFI.
///
/// Clock-dependent methods take explicit `now_ms` so iOS, Android, and Rust tests share identical
/// deterministic transitions.
#[derive(Debug, uniffi::Object)]
pub struct ClipboardGuardHandle {
    state: Mutex<GuardState>,
}

#[uniffi::export]
impl ClipboardGuardHandle {
    #[uniffi::constructor]
    pub fn new() -> Self {
        Self {
            state: Mutex::new(GuardState::default()),
        }
    }

    pub fn decide_item_apply(
        &self,
        item_id: &str,
        text: &str,
        auto_copy_eligible: bool,
        in_reply_to: Option<String>,
        board: LocalBoardSnapshot,
        now_ms: i64,
    ) -> ApplyDecision {
        if !auto_copy_eligible || in_reply_to.is_some_and(|s| !s.trim().is_empty()) {
            return ApplyDecision::SkipAgentOffer;
        }
        self.decide_desktop_apply(item_id, text, board, now_ms)
    }

    pub fn decide_desktop_apply(
        &self,
        _item_id: &str,
        text: &str,
        board: LocalBoardSnapshot,
        now_ms: i64,
    ) -> ApplyDecision {
        if text.len() > MAX_CLIPBOARD_BYTES {
            return ApplyDecision::WriteFailed {
                reason: "oversized".to_string(),
            };
        }
        let mut state = self.lock();
        state.prune_echo_ring(now_ms);
        let digest = sha256_bytes(text);
        if state.contains_digest(&digest) {
            return ApplyDecision::SkipEcho;
        }
        if !board.is_board_readable {
            return ApplyDecision::ConfirmNotification {
                reason: "background_unreadable".to_string(),
            };
        }
        if board.is_sensitive {
            return ApplyDecision::ConfirmNotification {
                reason: "sensitive_clipboard".to_string(),
            };
        }
        if !board.is_from_shelf
            && board.timestamp_ms > 0
            && now_ms >= board.timestamp_ms
            && now_ms.saturating_sub(board.timestamp_ms) < LOCAL_RECENCY_GUARD_MS
        {
            return ApplyDecision::ConfirmNotification {
                reason: "recent_local_copy".to_string(),
            };
        }
        ApplyDecision::ApplySilently
    }

    pub fn commit_applied_write(
        &self,
        item_id: &str,
        text: &str,
        board: LocalBoardSnapshot,
        now_ms: i64,
    ) {
        let mut state = self.lock();
        let digest = sha256_bytes(text);
        state.before_image_text =
            if board.is_board_readable && !board.is_sensitive && !board.is_from_shelf {
                board.current_text
            } else {
                None
            };
        state.last_written_digest = Some(digest);
        state.last_written_item_id = Some(item_id.to_string());
        state.record_echo(digest, now_ms);
    }

    pub fn record_confirmed_write(
        &self,
        item_id: &str,
        text: &str,
        board: LocalBoardSnapshot,
        now_ms: i64,
    ) {
        self.commit_applied_write(item_id, text, board, now_ms);
    }

    pub fn record_outgoing_copy(&self, text: &str, now_ms: i64) {
        let mut state = self.lock();
        state.record_echo(sha256_bytes(text), now_ms);
    }

    pub fn should_suppress_outgoing_capture(
        &self,
        text: &str,
        is_sensitive: bool,
        is_from_shelf: bool,
        now_ms: i64,
    ) -> bool {
        if is_sensitive || is_from_shelf {
            return true;
        }
        let mut state = self.lock();
        state.prune_echo_ring(now_ms);
        state.contains_digest(&sha256_bytes(text))
    }

    pub fn peek_undo_text(
        &self,
        current_board_text: Option<String>,
        current_board_is_from_shelf: bool,
    ) -> Option<String> {
        let state = self.lock();
        let restore = state.before_image_text.as_ref()?;
        if state.matches_last_write(current_board_text.as_deref(), current_board_is_from_shelf) {
            Some(restore.clone())
        } else {
            None
        }
    }

    pub fn commit_undo_restore(&self, restored_text: &str, now_ms: i64) {
        let mut state = self.lock();
        state.before_image_text = None;
        state.last_written_digest = None;
        state.last_written_item_id = None;
        state.record_echo(sha256_bytes(restored_text), now_ms);
    }

    pub fn consume_undo_text(
        &self,
        current_board_text: Option<String>,
        current_board_is_from_shelf: bool,
        now_ms: i64,
    ) -> Option<String> {
        let mut state = self.lock();
        state.last_written_digest?;
        let matches =
            state.matches_last_write(current_board_text.as_deref(), current_board_is_from_shelf);
        let restore = state.before_image_text.take();
        state.last_written_digest = None;
        state.last_written_item_id = None;
        if !matches {
            return None;
        }
        let restored_text = restore?;
        state.record_echo(sha256_bytes(&restored_text), now_ms);
        Some(restored_text)
    }

    pub fn is_recent_echo(&self, text: &str, now_ms: i64) -> bool {
        let mut state = self.lock();
        state.prune_echo_ring(now_ms);
        state.contains_digest(&sha256_bytes(text))
    }

    pub fn clear_undo(&self) {
        let mut state = self.lock();
        state.before_image_text = None;
        state.last_written_digest = None;
        state.last_written_item_id = None;
    }

    pub fn can_offer_undo(&self) -> bool {
        let state = self.lock();
        state.before_image_text.is_some() && state.last_written_digest.is_some()
    }

    pub fn last_item_id(&self) -> Option<String> {
        let state = self.lock();
        state.last_written_item_id.clone()
    }
}

impl Default for ClipboardGuardHandle {
    fn default() -> Self {
        Self::new()
    }
}

impl ClipboardGuardHandle {
    fn lock(&self) -> std::sync::MutexGuard<'_, GuardState> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

fn sha256_bytes(text: &str) -> [u8; 32] {
    let digest = Sha256::digest(text.as_bytes());
    let mut out = [0u8; 32];
    out.copy_from_slice(&digest);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn readable_board(text: &str, timestamp_ms: i64) -> LocalBoardSnapshot {
        LocalBoardSnapshot {
            is_sensitive: false,
            timestamp_ms,
            is_from_shelf: false,
            current_text: Some(text.to_string()),
            is_board_readable: true,
        }
    }

    #[test]
    fn enforces_size_echo_sensitivity_and_recency_guards() {
        let guard = ClipboardGuardHandle::new();
        let now = 1_000_000;

        let oversized = "x".repeat(MAX_CLIPBOARD_BYTES + 1);
        assert_eq!(
            guard.decide_desktop_apply("i1", &oversized, readable_board("old", 100), now),
            ApplyDecision::WriteFailed {
                reason: "oversized".to_string()
            }
        );

        let unreadable = LocalBoardSnapshot {
            is_sensitive: false,
            timestamp_ms: 0,
            is_from_shelf: false,
            current_text: None,
            is_board_readable: false,
        };
        assert_eq!(
            guard.decide_desktop_apply("i1", "hello", unreadable, now),
            ApplyDecision::ConfirmNotification {
                reason: "background_unreadable".to_string()
            }
        );

        let sensitive = LocalBoardSnapshot {
            is_sensitive: true,
            timestamp_ms: 0,
            is_from_shelf: false,
            current_text: None,
            is_board_readable: true,
        };
        assert_eq!(
            guard.decide_desktop_apply("i1", "hello", sensitive, now),
            ApplyDecision::ConfirmNotification {
                reason: "sensitive_clipboard".to_string()
            }
        );

        assert_eq!(
            guard.decide_desktop_apply("i1", "hello", readable_board("local", now - 10_000), now),
            ApplyDecision::ConfirmNotification {
                reason: "recent_local_copy".to_string()
            }
        );

        let stale_board = readable_board("old", now - LOCAL_RECENCY_GUARD_MS - 1);
        assert_eq!(
            guard.decide_desktop_apply("i1", "hello", stale_board.clone(), now),
            ApplyDecision::ApplySilently
        );

        guard.commit_applied_write("i1", "hello", stale_board, now);
        assert!(guard.can_offer_undo());
        assert_eq!(guard.last_item_id().as_deref(), Some("i1"));
        assert_eq!(
            guard.decide_desktop_apply("i1", "hello", readable_board("hello", 0), now + 5_000),
            ApplyDecision::SkipEcho
        );
        assert!(guard.should_suppress_outgoing_capture("hello", false, false, now + 5_000));
        assert!(!guard.is_recent_echo("hello", now + ECHO_SUPPRESSION_MS));
    }

    #[test]
    fn undo_restore_verifies_current_board_and_suppresses_echo() {
        let guard = ClipboardGuardHandle::new();
        let now = 2_000_000;
        let board = readable_board("original text", now - 90_000);
        guard.commit_applied_write("clip-9", "from desktop", board, now);

        assert_eq!(
            guard.peek_undo_text(Some("something else".to_string()), false),
            None
        );
        assert_eq!(
            guard.peek_undo_text(Some("from desktop".to_string()), true),
            Some("original text".to_string())
        );
        assert_eq!(
            guard.consume_undo_text(Some("from desktop".to_string()), true, now + 1_000),
            Some("original text".to_string())
        );
        assert!(!guard.can_offer_undo());
        assert!(guard.is_recent_echo("original text", now + 2_000));

        // Second write with shelf-origin board clears undo image so we never restore another clip.
        let shelf_board = LocalBoardSnapshot {
            is_sensitive: false,
            timestamp_ms: now,
            is_from_shelf: true,
            current_text: Some("previous shelf".to_string()),
            is_board_readable: true,
        };
        guard.commit_applied_write("clip-10", "next desktop", shelf_board, now + 3_000);
        assert!(!guard.can_offer_undo());
    }

    #[test]
    fn clock_regression_does_not_keep_expired_echo_entries_alive() {
        let guard = ClipboardGuardHandle::new();
        guard.record_outgoing_copy("A", 100_000);
        guard.record_outgoing_copy("B", 10_000);
        assert!(!guard.is_recent_echo("B", 21_000));
        assert!(!guard.is_recent_echo("A", 21_000));

        // Future local board timestamp after clock regression must not trigger recency guard.
        let future_board = readable_board("local", 100_000);
        assert_eq!(
            guard.decide_desktop_apply("clip-future", "incoming", future_board, 21_000),
            ApplyDecision::ApplySilently
        );
    }

    #[test]
    fn staged_agent_offers_and_replies_never_auto_copy() {
        let guard = ClipboardGuardHandle::new();
        let now = 5_000_000;
        let stale_board = readable_board("human copy", now - LOCAL_RECENCY_GUARD_MS - 1);

        assert_eq!(
            guard.decide_item_apply(
                "offer-1",
                "agent reply",
                false,
                None,
                stale_board.clone(),
                now
            ),
            ApplyDecision::SkipAgentOffer
        );
        assert_eq!(
            guard.decide_item_apply(
                "reply-1",
                "agent reply",
                true,
                Some("019b5786-a300-70ac-bfdc-9dbf084c5b70".to_string()),
                stale_board.clone(),
                now
            ),
            ApplyDecision::SkipAgentOffer
        );
        assert_eq!(
            guard.decide_item_apply("human-1", "normal clip", true, None, stale_board, now),
            ApplyDecision::ApplySilently
        );
    }
}
