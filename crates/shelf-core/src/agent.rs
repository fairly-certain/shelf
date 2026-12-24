//! Agent-first pasteboard access policy, provenance badges, wire error codes, and audit records.

use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};
use shelf_protocol::{ItemId, SourceAppMeta};

/// Default inline text ceiling (32 KiB) returned by MCP / agent reads so oversized payloads never
/// flood an agent's context window (callers pass `--out <path>` / `out_path` for large or binary
/// blobs).
pub const DEFAULT_AGENT_MAX_INLINE_BYTES: usize = 32 * 1024;

/// Default ARGB header accent (`#7C5CFF` soft violet) rendered on cards contributed by an agent.
pub const AGENT_ACCENT_ARGB: u32 = 0xFF7C_5CFF;

/// Stable wire error codes returned by `shelf` CLI `--json` and `shelf mcp serve`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum WireErrorCode {
    #[serde(rename = "SHELF_NOT_FOUND")]
    NotFound,
    #[serde(rename = "SHELF_POLICY_DENIED")]
    PolicyDenied,
    #[serde(rename = "SHELF_CLIPBOARD_UNAVAILABLE")]
    ClipboardUnavailable,
    #[serde(rename = "SHELF_BLOB_TOO_LARGE")]
    BlobTooLarge,
    #[serde(rename = "SHELF_INVALID_ARGUMENT")]
    InvalidArgument,
    #[serde(rename = "SHELF_INTERNAL")]
    Internal,
}

impl WireErrorCode {
    /// Canonical uppercase error code string.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::NotFound => "SHELF_NOT_FOUND",
            Self::PolicyDenied => "SHELF_POLICY_DENIED",
            Self::ClipboardUnavailable => "SHELF_CLIPBOARD_UNAVAILABLE",
            Self::BlobTooLarge => "SHELF_BLOB_TOO_LARGE",
            Self::InvalidArgument => "SHELF_INVALID_ARGUMENT",
            Self::Internal => "SHELF_INTERNAL",
        }
    }
}

/// Configurable authority boundaries for local same-user agents accessing Shelf.
///
/// All three capabilities default to `true` so local agents can inspect, add, and hand off items
/// seamlessly, while password managers, concealed UTIs, and `is_local_only` items stay strictly
/// excluded.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentPolicy {
    /// Allow local agents to list, search, and read non-private items.
    pub allow_read: bool,
    /// Allow local agents to add new items into Shelf history/saved.
    pub allow_put: bool,
    /// Allow local agents to write onto the live OS pasteboard (`--copy` / `shelf_copy`).
    pub allow_live_clipboard_write: bool,
    /// Additional source app bundle IDs hidden from agent reads.
    #[serde(default)]
    pub blocked_bundles: BTreeSet<String>,
    /// Maximum inline UTF-8 bytes returned directly in MCP tool responses.
    pub max_inline_bytes: usize,
}

impl Default for AgentPolicy {
    fn default() -> Self {
        Self {
            allow_read: true,
            allow_put: true,
            allow_live_clipboard_write: true,
            blocked_bundles: BTreeSet::new(),
            max_inline_bytes: DEFAULT_AGENT_MAX_INLINE_BYTES,
        }
    }
}

impl AgentPolicy {
    /// Returns `true` when an item from `source_bundle_id` with `is_local_only` is readable by an
    /// agent under this policy.
    #[must_use]
    pub fn can_read_item(&self, is_local_only: bool, source_bundle_id: Option<&str>) -> bool {
        if !self.allow_read || is_local_only {
            return false;
        }
        if let Some(bundle) = source_bundle_id
            && self
                .blocked_bundles
                .iter()
                .any(|b| b.eq_ignore_ascii_case(bundle))
        {
            return false;
        }
        true
    }
}

/// Audited agent operation kind persisted in `agent_audit`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentAction {
    ReadLatest,
    List,
    Search,
    Get,
    Put,
    CopyToClipboard,
    CaptureLive,
    Save,
    Delete,
}

impl AgentAction {
    /// Canonical lowercase storage string.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ReadLatest => "read_latest",
            Self::List => "list",
            Self::Search => "search",
            Self::Get => "get",
            Self::Put => "put",
            Self::CopyToClipboard => "copy_to_clipboard",
            Self::CaptureLive => "capture_live",
            Self::Save => "save",
            Self::Delete => "delete",
        }
    }
}

/// Single entry in the `agent_audit` table.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentAuditEntry {
    pub seq: i64,
    pub timestamp_ms: u64,
    pub agent_name: String,
    pub action: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub item_id: Option<ItemId>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

/// Builds a canonical [`SourceAppMeta`] provenance tag for an agent-contributed clipboard item.
#[must_use]
pub fn agent_source_app(agent_name: &str) -> SourceAppMeta {
    let trimmed = agent_name.trim();
    let display = if trimmed.is_empty() { "agent" } else { trimmed };
    let slug: String = display
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c.to_ascii_lowercase()
            } else {
                '-'
            }
        })
        .collect();
    SourceAppMeta {
        bundle_id: format!("agent.{slug}"),
        name: format!("Agent · {display}"),
        accent_argb: Some(AGENT_ACCENT_ARGB),
        icon_hash: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_agent_policy_enables_all_three_while_hiding_local_only() {
        let mut policy = AgentPolicy::default();
        assert!(policy.allow_read);
        assert!(policy.allow_put);
        assert!(policy.allow_live_clipboard_write);
        assert!(policy.can_read_item(false, Some("com.apple.Safari")));
        assert!(!policy.can_read_item(true, Some("com.apple.Safari")));

        policy.blocked_bundles.insert("com.bank.App".into());
        assert!(!policy.can_read_item(false, Some("com.bank.app")));
    }

    #[test]
    fn agent_source_app_builds_clean_bundle_id() {
        let meta = agent_source_app("Claude Code");
        assert_eq!(meta.bundle_id, "agent.claude-code");
        assert_eq!(meta.name, "Agent · Claude Code");
        assert_eq!(meta.accent_argb, Some(AGENT_ACCENT_ARGB));
    }
}
