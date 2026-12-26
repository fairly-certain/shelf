//! Core testable command handlers shared by the `shelf` CLI and `shelf mcp serve` stdio MCP server.

use std::path::{Path, PathBuf};
use std::str::FromStr;

use serde::{Deserialize, Serialize};
use shelf_core::{
    AgentAction, AgentPolicy, Clock, Page, ParsedQuery, PrivacyPolicy, WireErrorCode,
    agent_source_app, classify::truncate_utf8,
};
use shelf_platform::{
    ClipboardBackend, ClipboardRepresentation, PasteInjectorBackend, resolve_git_context,
};
use shelf_protocol::formats::{HANDFUL_UTI, is_textual_mime};
use shelf_protocol::{
    ActorMeta, ClipEventKind, ClipItem, ClipProvenance, ClipTrailSummary, ContentKind, DeviceId,
    FileMeta, HandfulManifest, ImageMeta, ItemDetails, ItemId, ItemOccurrence, ItemPresence,
    RepresentationMeta, SourceContext, StalenessVerdict,
};
pub use shelf_store::MAX_HANDFUL_MANIFEST_BYTES;
use shelf_store::{
    IngestMeta, IngestOptions, IngestOutcome, IngestSourceApp, ItemReadStatus, RawRepresentation,
    SOURCE_URL_UTI, SearchCursor, ShelfStore, StoreError, StoreStats, Unfinished,
    ingest::decode_text, ingest_clipboard_items, ingest_clipboard_items_with_provenance,
};

use crate::content::{
    FILE_URL, NotReady, PLAIN_TEXT, for_clipboard, is_plain_text, one_per_line, resolve_type,
    text_of_fetched_files, type_name,
};
use crate::files;
use crate::ipc::{ShelfNotifyEvent, notify_listener};

/// Digits shown for a clip. An ID starts with its creation time in milliseconds, which is exactly
/// these twelve, so a short ID printed now stays unique unless a clip is made in the same
/// millisecond. Fewer digits would clash with the next clip a minute later.
pub const SHORT_ID_DIGITS: usize = 12;
/// Default inline text budget for `get` before spilling to `<data-dir>/exports/`.
pub const DEFAULT_GET_INLINE_BYTES: usize = 8 * 1024;
/// Maximum head preview bytes sent inline when a clip spills to `<data-dir>/exports/`.
pub const SPILL_PREVIEW_BYTES: usize = 512;
/// Tight character cap for fallback member `preview_text` when `text` is omitted.
const HANDFUL_FALLBACK_PREVIEW_CHARS: usize = 120;
/// Settings key storing bounded MCP idempotency keys (`Vec<(key, item_id, at_ms)>`).
const SETTING_IDEMPOTENCY_KEYS: &str = "mcp_idempotency_keys";
/// Maximum recent idempotency keys retained in `settings`.
const MAX_IDEMPOTENCY_KEYS: usize = 200;
/// How long a clip deleted outside the app can still be brought back.
pub const UNDO_TIME_MS: u64 = 10 * 60_000;
/// Fewest digits accepted, so a stray word or number is not taken for a clip.
const MIN_ID_DIGITS: usize = 6;

/// Why a command failed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CmdError {
    pub code: WireErrorCode,
    pub message: String,
}

impl CmdError {
    #[must_use]
    pub fn new(code: WireErrorCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }
}

impl CmdError {
    /// Process exit code: 2 wrong usage, 3 nothing found, 4 not allowed, 5 no clipboard, else 1.
    #[must_use]
    pub const fn exit_code(&self) -> u8 {
        match self.code {
            WireErrorCode::InvalidArgument => 2,
            WireErrorCode::NotFound => 3,
            WireErrorCode::PolicyDenied => 4,
            WireErrorCode::ClipboardUnavailable => 5,
            WireErrorCode::BlobTooLarge | WireErrorCode::Internal => 1,
        }
    }
}

impl std::fmt::Display for CmdError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl From<shelf_store::StoreError> for CmdError {
    fn from(err: shelf_store::StoreError) -> Self {
        Self::new(WireErrorCode::Internal, err.to_string())
    }
}

impl From<shelf_platform::PlatformError> for CmdError {
    fn from(err: shelf_platform::PlatformError) -> Self {
        Self::new(WireErrorCode::ClipboardUnavailable, err.to_string())
    }
}

/// Everything `--json` says about a clip.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ItemSummary {
    pub id: String,
    /// Shortest start of `id` worth typing. Accepted wherever an ID is.
    pub short_id: String,
    pub kind: ContentKind,
    pub created_at_ms: u64,
    pub updated_at_ms: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    pub preview_text: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source_app: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source_bundle_id: Option<String>,
    /// The site it was copied from, such as `github.com`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub site: Option<String>,
    /// The page it was copied from. Only when one clip was asked about by itself, because an address
    /// can hold a password or a token.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source_url: Option<String>,
    pub is_saved: bool,
    pub details: serde_json::Value,
    pub representations: Vec<RepSummary>,
}

/// One stored format of a clip.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RepSummary {
    pub uti: String,
    pub mime: String,
    pub byte_size: u64,
}

/// Result of `list` and `search` (shared with `shelf-desktop` socket RPC).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ListResult {
    pub count: usize,
    pub items: Vec<ItemSummary>,
}

/// Keyset-paginated result of `find` and `shelf_find`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PagedListResult {
    pub count: usize,
    pub items: Vec<ItemSummary>,
    pub has_more: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_cursor: Option<String>,
}

/// One format of a clip with its exact bytes.
#[derive(Debug, Clone)]
pub struct Content {
    pub item: ClipItem,
    pub uti: String,
    pub mime: String,
    pub bytes: Vec<u8>,
}

/// One expanded member inside a Handful bundle returned by `get` / `shelf_get`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct HandfulMemberResult {
    pub item_id: String,
    pub short_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub role: Option<String>,
    /// `"ok"` or `"missing"` (policy-denied members collapse to `"missing"`).
    pub status: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub kind: Option<ContentKind>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mime: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub byte_size: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub preview_text: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub truncated: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub spilled: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub path: Option<PathBuf>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sha256: Option<String>,
}

/// Result of `get`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct GetResult {
    pub item: ItemSummary,
    pub uti: String,
    pub mime: String,
    pub byte_size: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    /// `text` is only the beginning or a slice. Full bytes are at `path` when spilled.
    pub truncated: bool,
    /// `true` when content exceeded `max_bytes` or was binary/image and was written to `path`.
    pub spilled: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub path: Option<PathBuf>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sha256: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub total_lines: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub line_range: Option<(usize, usize)>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub actor: Option<ActorMeta>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub provenance: Option<ClipProvenance>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub staleness_verdict: Option<StalenessVerdict>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub handful_members: Option<Vec<HandfulMemberResult>>,
}

/// What to add with [`ShelfOps::put`].
#[derive(Debug, Default)]
pub struct Offer {
    pub representations: Vec<RawRepresentation>,
    pub title: Option<String>,
    pub save: bool,
    pub copy: bool,
    pub source_path: Option<PathBuf>,
    pub in_reply_to: Option<ItemId>,
    pub explicit_agent: bool,
    pub is_mcp: bool,
    pub idempotency_key: Option<String>,
}

/// Result of `shelf trigger`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct TriggerResult {
    pub seq: i64,
    pub event_id: String,
    pub source: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub item_id: Option<String>,
    pub listener_notified: bool,
}

/// Result of `shelf undo-copy`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct UndoCopyResult {
    pub restored: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub restored_item_id: Option<String>,
    pub change_count: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

/// Result of `put`. `item` carries the title and source of *this* put, even when the content was
/// already on the shelf under others.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PutResult {
    pub item: ItemSummary,
    pub deduplicated: bool,
    /// Who the stored clip is credited to, when that is not this caller.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub first_source_app: Option<String>,
    pub copied_to_clipboard: bool,
    /// Why the clipboard was not written, when it was asked for and could not be.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub copy_error: Option<String>,
    pub listener_notified: bool,
}

/// Result of `copy`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CopyResult {
    pub item_id: String,
    pub plain_only: bool,
    pub representations_written: usize,
    pub change_count: i64,
}

/// Result of `status`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct StatusResult {
    pub version: &'static str,
    pub data_dir: String,
    pub stats: StoreStats,
    pub accessibility_granted: bool,
    pub clipboard_change_count: Option<i64>,
    pub agent_policy: AgentPolicy,
    /// Linux only: macOS itself keeps one app and one shortcut.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub app: Option<AppStatus>,
}

/// The running app and what opens it, as far as this desktop session can tell.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct AppStatus {
    /// `None` when it is not running.
    pub pid: Option<i32>,
    pub program: Option<String>,
    /// The program file has been replaced since the app started, so it is an older version.
    pub outdated: bool,
    /// The keys that open and close Shelf.
    pub shortcuts: Vec<String>,
    /// Who acts on them, or why there are none.
    pub shortcut_note: String,
    /// Copies that should not be there. Starting the service again stops them.
    pub other_copies: Vec<i32>,
}

#[cfg(target_os = "linux")]
fn app_status() -> Option<AppStatus> {
    use shelf_platform::linux::app;
    let copies = app::copies();
    let served_by = app::service_pid();
    let running = copies
        .iter()
        .find(|copy| Some(copy.pid) == served_by)
        .or_else(|| copies.first());
    let (shortcuts, shortcut_note) = if !app::session_is_gnome() {
        let note = "Ctrl+Shift+B, if this desktop let the app register it";
        (Vec::new(), note.to_owned())
    } else {
        match app::command_shortcuts() {
            Ok(keys) => (keys, "GNOME runs shelf toggle for these".to_owned()),
            Err(why) => (Vec::new(), why),
        }
    };
    Some(AppStatus {
        pid: running.map(|copy| copy.pid),
        program: running.map(|copy| copy.program.to_string_lossy().into_owned()),
        outdated: running.is_some_and(|copy| copy.outdated),
        shortcuts,
        shortcut_note,
        other_copies: copies
            .iter()
            .map(|copy| copy.pid)
            .filter(|pid| running.is_some_and(|copy| copy.pid != *pid))
            .collect(),
    })
}

#[cfg(not(target_os = "linux"))]
const fn app_status() -> Option<AppStatus> {
    None
}

/// One `audit` row.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct AuditRow {
    pub timestamp_ms: u64,
    pub agent_name: String,
    pub action: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub item_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

/// One local `clip_events` row for `shelf events`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct EventRow {
    pub at_ms: u64,
    pub kind: ClipEventKind,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub item_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub app_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

/// Live filesystem state of a copied file or source document relative to when it was copied.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum StalenessStatus {
    Unchanged,
    Modified,
    Missing,
}

/// Live staleness check for one file or document path attached to a clip.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PathCheck {
    pub role: &'static str,
    pub path: String,
    pub status: StalenessStatus,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub recorded_modified_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub current_modified_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub recorded_branch: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub current_branch: Option<String>,
    pub branch_changed: bool,
}

/// Local-only provenance, paste trail, and staleness report for `shelf why`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct WhyResult {
    pub id: String,
    pub short_id: String,
    pub kind: ContentKind,
    pub created_at_ms: u64,
    pub updated_at_ms: u64,
    pub origin_device: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source_app: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source_bundle_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source_url: Option<String>,
    pub is_saved: bool,
    pub is_local_only: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub actor: Option<ActorMeta>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub provenance: Option<ClipProvenance>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub occurrences: Vec<ItemOccurrence>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub staleness_verdict: Option<StalenessVerdict>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub context: Option<SourceContext>,
    pub trail: ClipTrailSummary,
    pub staleness: Vec<PathCheck>,
}

/// Runtime dependencies passed into every command handler (real macOS or fake test harness).
pub struct ShelfOps<'a> {
    pub store: &'a mut ShelfStore,
    pub clipboard: &'a dyn ClipboardBackend,
    pub injector: &'a dyn PasteInjectorBackend,
    pub clock: &'a dyn Clock,
    pub data_dir: PathBuf,
    pub device_id: DeviceId,
    pub agent_name: String,
    pub explicit_agent: bool,
}

impl std::fmt::Debug for ShelfOps<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ShelfOps")
            .field("data_dir", &self.data_dir)
            .field("device_id", &self.device_id)
            .field("agent_name", &self.agent_name)
            .finish_non_exhaustive()
    }
}

impl ShelfOps<'_> {
    /// Captures the live OS clipboard once into `ShelfStore` (skipping internal markers and
    /// password managers). Returns the stored item if captured.
    pub fn capture_live(&mut self) -> Result<Option<ItemSummary>, CmdError> {
        let snap = self.clipboard.read_snapshot()?;
        if snap.is_internal || snap.items.is_empty() {
            return Ok(None);
        }
        let raw_items: Vec<Vec<RawRepresentation>> = snap
            .items
            .into_iter()
            .map(|item| {
                item.into_iter()
                    .map(|rep| RawRepresentation {
                        uti: rep.uti,
                        bytes: rep.bytes,
                    })
                    .collect()
            })
            .collect();
        let source_app = snap.source_app.map(|a| IngestSourceApp {
            bundle_id: a.bundle_id,
            name: a.name,
            accent_argb: None,
            icon_png: a.icon_png,
        });
        let privacy = self.store.load_privacy_policy()?;
        let outcome = ingest_clipboard_items(
            self.store,
            &raw_items,
            source_app.as_ref(),
            &privacy,
            &self.device_id,
            self.clock,
            &IngestOptions::default(),
        )?;
        match outcome {
            IngestOutcome::Stored { item, .. } => {
                self.record(AgentAction::CaptureLive, Some(item.id), None);
                let _ = notify_listener(
                    &self.data_dir,
                    &ShelfNotifyEvent::ItemStored {
                        item_id: item.id,
                        copied_live: false,
                    },
                );
                Ok(Some(self.summary(&item)?))
            }
            IngestOutcome::Empty | IngestOutcome::SkippedByPrivacy => Ok(None),
            IngestOutcome::Unreadable { utis } => Err(CmdError::new(
                WireErrorCode::ClipboardUnavailable,
                format!(
                    "the app that copied did not hand over {}",
                    type_names(utis.iter().map(String::as_str))
                ),
            )),
        }
    }

    /// Returns the newest item matching optional `kind` (optionally capturing live OS clipboard
    /// first when `live` is `true`).
    pub fn latest(
        &mut self,
        kind: Option<ContentKind>,
        live: bool,
    ) -> Result<ItemSummary, CmdError> {
        let policy = self.reading_policy()?;
        if live {
            let _ = self.capture_live()?;
        }
        let Some(item) = self.store.latest_item(kind, Some(&policy))? else {
            return Err(not_found("no matching clips"));
        };
        self.record(
            AgentAction::ReadLatest,
            Some(item.id),
            kind.map(ContentKind::as_str),
        );
        self.summary(&item)
    }

    /// Lists or searches items using [`ParsedQuery`] under [`AgentPolicy`].
    pub fn search(
        &mut self,
        query: &ParsedQuery,
        limit: usize,
        offset: usize,
        audit_action: AgentAction,
    ) -> Result<ListResult, CmdError> {
        let policy = self.reading_policy()?;
        let page = self.store.search_for_agent(query, &policy, limit, offset)?;
        let found = format!("{} results", page.items.len());
        self.record(audit_action, None, Some(&found));
        let items = page
            .items
            .iter()
            .map(|item| self.summary(item))
            .collect::<Result<Vec<_>, _>>()?;
        Ok(ListResult {
            count: items.len(),
            items,
        })
    }

    /// Keyset-paginated search under [`AgentPolicy`] returning an opaque `next_cursor`.
    pub fn search_paged(
        &mut self,
        query: &ParsedQuery,
        limit: usize,
        cursor: Option<SearchCursor>,
        audit_action: AgentAction,
    ) -> Result<PagedListResult, CmdError> {
        let policy = self.reading_policy()?;
        let page = self
            .store
            .search_for_agent_after(query, &policy, limit, cursor)?;
        let found = format!("{} results", page.items.len());
        self.record(audit_action, None, Some(&found));
        let items = page
            .items
            .iter()
            .map(|item| self.summary(item))
            .collect::<Result<Vec<_>, _>>()?;
        let has_more = page.next.is_some();
        let next_cursor = page.next.map(|c| c.encode());
        Ok(PagedListResult {
            count: items.len(),
            items,
            has_more,
            next_cursor,
        })
    }

    /// Describes a clip without reading its content.
    pub fn describe(&mut self, target: &str) -> Result<ItemSummary, CmdError> {
        let policy = self.reading_policy()?;
        let item = self.resolve_item(target, &policy)?;
        self.record(AgentAction::Get, Some(item.id), Some("meta"));
        self.full_summary(&item)
    }

    /// Reads the exact bytes of one format of a clip: `wanted` (MIME type or UTI), or the most
    /// useful one. Never substitutes the preview for content that is not here.
    pub fn read(&mut self, target: &str, wanted: Option<&str>) -> Result<Content, CmdError> {
        let policy = self.reading_policy()?;
        let item = self.resolve_item(target, &policy)?;
        let uti = wanted.map(resolve_type).transpose()?;
        let Some(rep) = select_representation(&item, uti) else {
            return Err(not_found(format!(
                "clip {} has no {}; it has {}",
                item.id,
                wanted.unwrap_or("content"),
                if item.representations.is_empty() {
                    "no stored formats".to_owned()
                } else {
                    type_names(item.representations.iter().map(|r| r.uti.as_str()))
                }
            )));
        };
        let (mut uti, mut mime) = (rep.uti.clone(), rep.mime.clone());
        let bytes = if is_plain_text(&uti)
            && let Some(text) = text_of_fetched_files(self.store, &item)
        {
            (uti, mime) = plain_text();
            text.map_err(|why| not_ready(&item, why))?.into_bytes()
        } else if uti == FILE_URL {
            // Where the file is on this device, which the stored address may not be.
            let mut items = self.for_clipboard(&item, false)?.into_iter().flatten();
            let address = items.find(|rep| rep.uti == FILE_URL);
            address.ok_or_else(|| not_here(&item))?.bytes
        } else {
            self.store
                .content(item.id, rep.blob_hash)?
                .ok_or_else(|| not_here(&item))?
        };
        self.record(AgentAction::Get, Some(item.id), wanted);
        Ok(Content {
            item,
            uti,
            mime,
            bytes,
        })
    }

    /// Reads a clip for an agent: text inline up to `max_bytes` (default 8 KiB); binary/image or
    /// oversized text spills to `<data-dir>/exports/` with only a short head preview inline
    /// (`<= 512 B`) so callers never flood their context window.
    pub fn get(&mut self, target: &str, wanted: Option<&str>) -> Result<GetResult, CmdError> {
        self.get_with_options(target, wanted, None, None, None)
    }

    /// Resolves a candidate Handful member clip under the active [`AgentPolicy`] and rejects
    /// nested Handful bundles so manifests stay acyclic and single-hop.
    pub fn resolve_handful_member(&mut self, target: &str) -> Result<(ClipItem, String), CmdError> {
        let policy = self.reading_policy()?;
        let item = self.resolve_item(target, &policy)?;
        if item.representations.iter().any(|r| r.uti == HANDFUL_UTI) {
            return Err(invalid(format!(
                "cannot nest handful {} inside another handful",
                item.id
            )));
        }
        let short_id = self.short_id(item.id)?;
        Ok((item, short_id))
    }

    /// Returns metadata-only member descriptions for a Handful clip (no export spills or member
    /// body reads) for `shelf get --meta`.
    pub fn describe_handful_members(
        &self,
        id: ItemId,
    ) -> Result<Option<Vec<HandfulMemberResult>>, CmdError> {
        let policy = self.reading_policy()?;
        let item = match self.store.project_item_for_policy(id, &policy, None)? {
            ItemReadStatus::Visible(item) => *item,
            ItemReadStatus::Denied => return Err(denied("that clip is hidden from agents")),
            ItemReadStatus::Missing | ItemReadStatus::OutsideWindow => return Ok(None),
        };
        let Some(manifest_rep) = item.representations.iter().find(|r| r.uti == HANDFUL_UTI) else {
            return Ok(None);
        };
        let Some(projected) = self
            .store
            .resolve_handful_for_policy(&item, &policy, None)?
        else {
            return Err(self.handful_manifest_error(&item, manifest_rep)?);
        };
        let mut results = Vec::with_capacity(projected.members.len());
        for member in projected.members {
            let ItemReadStatus::Visible(m) = member.status else {
                // Collapse denied/missing members to "missing" so callers cannot probe blocked apps.
                results.push(missing_handful_member(member.item_id, member.role));
                continue;
            };
            let m = *m;
            let rep = select_representation(&m, None);
            let short_id = self.short_id(m.id)?;
            results.push(HandfulMemberResult {
                item_id: m.id.to_string(),
                short_id,
                role: member.role,
                status: "ok",
                kind: Some(m.kind),
                title: m.title.clone(),
                mime: rep.map(|r| r.mime.clone()),
                byte_size: rep.and_then(|r| usize::try_from(r.byte_size).ok()),
                preview_text: cap_preview(&m.preview_text, HANDFUL_FALLBACK_PREVIEW_CHARS, 480),
                text: None,
                truncated: false,
                spilled: false,
                path: None,
                sha256: None,
            });
        }
        Ok(Some(results))
    }

    fn handful_manifest_error(
        &self,
        item: &ClipItem,
        manifest_rep: &RepresentationMeta,
    ) -> Result<CmdError, CmdError> {
        let Some((manifest_bytes, was_truncated)) = self.store.content_prefix(
            item.id,
            manifest_rep.blob_hash,
            MAX_HANDFUL_MANIFEST_BYTES,
        )?
        else {
            return Ok(not_here(item));
        };
        if was_truncated {
            return Ok(invalid("handful manifest exceeds maximum allowed size"));
        }
        match HandfulManifest::from_json_bytes(&manifest_bytes) {
            Err(err) => Ok(invalid(err)),
            Ok(_) => Ok(invalid("handful manifest could not be loaded")),
        }
    }

    fn expand_handful_members(
        &self,
        item: &ClipItem,
        manifest_rep: &RepresentationMeta,
        policy: &AgentPolicy,
        line_offset: Option<usize>,
        line_limit: Option<usize>,
        inline_limit: usize,
    ) -> Result<HandfulExpansion, CmdError> {
        let Some(projected) = self.store.resolve_handful_for_policy(item, policy, None)? else {
            return Err(self.handful_manifest_error(item, manifest_rep)?);
        };
        let slicing = line_offset.is_some() || line_limit.is_some();
        let slice_start = line_offset.unwrap_or(0);
        let slice_end = line_limit.map_or(usize::MAX, |n| slice_start.saturating_add(n));
        let mut line_cursor = 0usize;
        let mut remaining_inline = inline_limit;
        let mut any_truncated = false;
        let mut warnings = Vec::new();
        push_unique_warnings(
            &mut warnings,
            crate::provenance::scan_secret_warnings(None, item.source_url.as_deref()),
        );
        let mut results = Vec::with_capacity(projected.members.len());
        for member in projected.members {
            let ItemReadStatus::Visible(m) = member.status else {
                // Collapse denied/missing members to "missing" so callers cannot probe blocked apps.
                results.push(missing_handful_member(member.item_id, member.role));
                continue;
            };
            let m = *m;
            let short_id = self.short_id(m.id)?;
            // Guard against any corrupted nested handful: do not recurse.
            let is_nested = m.representations.iter().any(|r| r.uti == HANDFUL_UTI);
            let rep_opt = if is_nested {
                select_representation(&m, Some(PLAIN_TEXT))
            } else {
                select_representation(&m, None)
            };
            let (uti, mime, bytes) = if !is_nested && matches!(m.details, ItemDetails::File(_)) {
                if self.store.item_presence(&m) != ItemPresence::Here {
                    let preview = cap_preview(
                        &m.preview_text,
                        HANDFUL_FALLBACK_PREVIEW_CHARS,
                        remaining_inline,
                    );
                    if let Some(ref p) = preview {
                        remaining_inline = remaining_inline.saturating_sub(p.len());
                    }
                    results.push(HandfulMemberResult {
                        item_id: m.id.to_string(),
                        short_id,
                        role: member.role,
                        status: "missing",
                        kind: Some(m.kind),
                        title: m.title.clone(),
                        mime: None,
                        byte_size: None,
                        preview_text: preview,
                        text: None,
                        truncated: false,
                        spilled: false,
                        path: None,
                        sha256: None,
                    });
                    continue;
                }
                let paths = self.store.local_file_paths(&m);
                let (u, mm) = plain_text();
                (u, mm, one_per_line(&paths).into_bytes())
            } else if let Some(rep) = rep_opt {
                let Some(bytes) = self.store.content(m.id, rep.blob_hash)? else {
                    let preview = cap_preview(
                        &m.preview_text,
                        HANDFUL_FALLBACK_PREVIEW_CHARS,
                        remaining_inline,
                    );
                    if let Some(ref p) = preview {
                        remaining_inline = remaining_inline.saturating_sub(p.len());
                    }
                    results.push(HandfulMemberResult {
                        item_id: m.id.to_string(),
                        short_id,
                        role: member.role,
                        status: "missing",
                        kind: Some(m.kind),
                        title: m.title.clone(),
                        mime: Some(rep.mime.clone()),
                        byte_size: usize::try_from(rep.byte_size).ok(),
                        preview_text: preview,
                        text: None,
                        truncated: false,
                        spilled: false,
                        path: None,
                        sha256: None,
                    });
                    continue;
                };
                (rep.uti.clone(), rep.mime.clone(), bytes)
            } else {
                let preview = cap_preview(
                    &m.preview_text,
                    HANDFUL_FALLBACK_PREVIEW_CHARS,
                    remaining_inline,
                );
                if let Some(ref p) = preview {
                    remaining_inline = remaining_inline.saturating_sub(p.len());
                }
                results.push(HandfulMemberResult {
                    item_id: m.id.to_string(),
                    short_id,
                    role: member.role,
                    status: "missing",
                    kind: Some(m.kind),
                    title: m.title.clone(),
                    mime: None,
                    byte_size: None,
                    preview_text: preview,
                    text: None,
                    truncated: false,
                    spilled: false,
                    path: None,
                    sha256: None,
                });
                continue;
            };

            let byte_size = bytes.len();
            let member_text = is_textual(&mime).then(|| decode_text(&uti, &bytes));
            push_unique_warnings(
                &mut warnings,
                crate::provenance::scan_secret_warnings(
                    member_text.as_deref(),
                    m.source_url.as_deref(),
                ),
            );
            if let Some(full_text) = member_text {
                if slicing {
                    let lines: Vec<&str> = full_text.split_inclusive('\n').collect();
                    let m_start = line_cursor;
                    let m_end = m_start.saturating_add(lines.len());
                    line_cursor = m_end;
                    let lo = slice_start.max(m_start);
                    let hi = slice_end.min(m_end);
                    if lo >= hi {
                        any_truncated = true;
                        results.push(HandfulMemberResult {
                            item_id: m.id.to_string(),
                            short_id,
                            role: member.role,
                            status: "ok",
                            kind: Some(m.kind),
                            title: m.title.clone(),
                            mime: Some(mime),
                            byte_size: Some(byte_size),
                            preview_text: None,
                            text: None,
                            truncated: false,
                            spilled: false,
                            path: None,
                            sha256: None,
                        });
                        continue;
                    }
                    let selected = lines[lo - m_start..hi - m_start].concat();
                    if selected.len() <= remaining_inline {
                        remaining_inline = remaining_inline.saturating_sub(selected.len());
                        results.push(HandfulMemberResult {
                            item_id: m.id.to_string(),
                            short_id,
                            role: member.role,
                            status: "ok",
                            kind: Some(m.kind),
                            title: m.title.clone(),
                            mime: Some(mime),
                            byte_size: Some(byte_size),
                            preview_text: None,
                            text: Some(selected),
                            truncated: false,
                            spilled: false,
                            path: None,
                            sha256: None,
                        });
                    } else {
                        any_truncated = true;
                        let digest = crate::provenance::sha256_hex(&bytes);
                        let exported = self.store.while_kept(m.id, || {
                            files::export(
                                &self.data_dir,
                                m.id,
                                &uti,
                                &bytes,
                                self.clock.now_unix_ms(),
                            )
                        })?;
                        let (path, sha256) = match exported {
                            Some(Ok(p)) => (Some(p), Some(digest)),
                            Some(Err(err)) => return Err(err),
                            None => {
                                results.push(missing_handful_member(m.id, member.role));
                                continue;
                            }
                        };
                        let clipped = truncate_utf8(&selected, remaining_inline);
                        remaining_inline = remaining_inline.saturating_sub(clipped.len());
                        let text = (!clipped.is_empty()).then_some(clipped);
                        results.push(HandfulMemberResult {
                            item_id: m.id.to_string(),
                            short_id,
                            role: member.role,
                            status: "ok",
                            kind: Some(m.kind),
                            title: m.title.clone(),
                            mime: Some(mime),
                            byte_size: Some(byte_size),
                            preview_text: None,
                            text,
                            truncated: true,
                            spilled: true,
                            path,
                            sha256,
                        });
                    }
                    continue;
                }

                line_cursor = line_cursor.saturating_add(full_text.split_inclusive('\n').count());
                if full_text.len() <= remaining_inline {
                    remaining_inline = remaining_inline.saturating_sub(full_text.len());
                    results.push(HandfulMemberResult {
                        item_id: m.id.to_string(),
                        short_id,
                        role: member.role,
                        status: "ok",
                        kind: Some(m.kind),
                        title: m.title.clone(),
                        mime: Some(mime),
                        byte_size: Some(byte_size),
                        preview_text: None,
                        text: Some(full_text),
                        truncated: false,
                        spilled: false,
                        path: None,
                        sha256: None,
                    });
                } else {
                    any_truncated = true;
                    let digest = crate::provenance::sha256_hex(&bytes);
                    let exported = self.store.while_kept(m.id, || {
                        files::export(&self.data_dir, m.id, &uti, &bytes, self.clock.now_unix_ms())
                    })?;
                    let (path, sha256) = match exported {
                        Some(Ok(p)) => (Some(p), Some(digest)),
                        Some(Err(err)) => return Err(err),
                        None => {
                            results.push(missing_handful_member(m.id, member.role));
                            continue;
                        }
                    };
                    let cap = SPILL_PREVIEW_BYTES.min(remaining_inline);
                    let inline_text = if cap >= 64 {
                        let clipped = truncate_utf8(&full_text, cap);
                        remaining_inline = remaining_inline.saturating_sub(clipped.len());
                        (!clipped.is_empty()).then_some(clipped)
                    } else {
                        None
                    };
                    let preview_text = if inline_text.is_none() {
                        let p = cap_preview(
                            &m.preview_text,
                            HANDFUL_FALLBACK_PREVIEW_CHARS,
                            remaining_inline,
                        );
                        if let Some(ref text) = p {
                            remaining_inline = remaining_inline.saturating_sub(text.len());
                        }
                        p
                    } else {
                        None
                    };
                    results.push(HandfulMemberResult {
                        item_id: m.id.to_string(),
                        short_id,
                        role: member.role,
                        status: "ok",
                        kind: Some(m.kind),
                        title: m.title.clone(),
                        mime: Some(mime),
                        byte_size: Some(byte_size),
                        preview_text,
                        text: inline_text,
                        truncated: true,
                        spilled: true,
                        path,
                        sha256,
                    });
                }
            } else if slicing {
                results.push(HandfulMemberResult {
                    item_id: m.id.to_string(),
                    short_id,
                    role: member.role,
                    status: "ok",
                    kind: Some(m.kind),
                    title: m.title.clone(),
                    mime: Some(mime),
                    byte_size: Some(byte_size),
                    preview_text: None,
                    text: None,
                    truncated: false,
                    spilled: false,
                    path: None,
                    sha256: None,
                });
            } else {
                any_truncated = true;
                let digest = crate::provenance::sha256_hex(&bytes);
                let exported = self.store.while_kept(m.id, || {
                    files::export(&self.data_dir, m.id, &uti, &bytes, self.clock.now_unix_ms())
                })?;
                let (path, sha256) = match exported {
                    Some(Ok(p)) => (Some(p), Some(digest)),
                    Some(Err(err)) => return Err(err),
                    None => {
                        results.push(missing_handful_member(m.id, member.role));
                        continue;
                    }
                };
                let preview_text = cap_preview(
                    &m.preview_text,
                    HANDFUL_FALLBACK_PREVIEW_CHARS,
                    remaining_inline,
                );
                if let Some(ref p) = preview_text {
                    remaining_inline = remaining_inline.saturating_sub(p.len());
                }
                results.push(HandfulMemberResult {
                    item_id: m.id.to_string(),
                    short_id,
                    role: member.role,
                    status: "ok",
                    kind: Some(m.kind),
                    title: m.title.clone(),
                    mime: Some(mime),
                    byte_size: Some(byte_size),
                    preview_text,
                    text: None,
                    truncated: true,
                    spilled: true,
                    path,
                    sha256,
                });
            }
        }
        let total_lines = line_cursor;
        let line_range = slicing.then(|| {
            let s = slice_start.min(total_lines);
            let e = slice_end.min(total_lines);
            (s, e)
        });
        if let Some((s, e)) = line_range
            && (s > 0 || e < total_lines)
        {
            any_truncated = true;
        }
        Ok(HandfulExpansion {
            members: results,
            warnings,
            total_lines,
            line_range,
            truncated: any_truncated,
        })
    }

    /// Reads a clip with optional line slicing (`offset`, `limit`) and inline byte ceiling
    /// (`max_bytes`, default [`DEFAULT_GET_INLINE_BYTES`]).
    pub fn get_with_options(
        &mut self,
        target: &str,
        wanted: Option<&str>,
        line_offset: Option<usize>,
        line_limit: Option<usize>,
        max_bytes: Option<usize>,
    ) -> Result<GetResult, CmdError> {
        let mut content = self.read(target, wanted)?;
        let policy = self.store.load_agent_policy()?;
        let policy_limit = policy.max_inline_bytes;
        let inline_limit = max_bytes
            .unwrap_or(DEFAULT_GET_INLINE_BYTES)
            .min(policy_limit)
            .clamp(256, 65_536);

        if wanted.is_none()
            && let Some(manifest_rep) = content
                .item
                .representations
                .iter()
                .find(|r| r.uti == HANDFUL_UTI)
        {
            let expanded = self.expand_handful_members(
                &content.item,
                manifest_rep,
                &policy,
                line_offset,
                line_limit,
                inline_limit,
            )?;
            let (actor, provenance) = self
                .store
                .item_provenance(content.item.id)
                .unwrap_or((None, None));
            let staleness_verdict = provenance
                .as_ref()
                .and_then(|p| p.source_ref.as_ref())
                .map(|sref| crate::provenance::verify_source_ref(sref, None));
            return Ok(GetResult {
                item: self.full_summary(&content.item)?,
                byte_size: content.bytes.len(),
                uti: content.uti,
                mime: content.mime,
                // Never expose stale baked member previews from the plain-text representation.
                text: None,
                truncated: expanded.truncated,
                spilled: false,
                path: None,
                sha256: None,
                total_lines: Some(expanded.total_lines),
                line_range: expanded.line_range,
                actor,
                provenance,
                staleness_verdict,
                warnings: expanded.warnings,
                handful_members: Some(expanded.members),
            });
        }

        if wanted.is_none() && matches!(content.item.details, ItemDetails::File(_)) {
            if self.store.item_presence(&content.item) != ItemPresence::Here {
                return Err(not_here(&content.item));
            }
            let paths = self.store.local_file_paths(&content.item);
            (content.uti, content.mime) = plain_text();
            content.bytes = one_per_line(&paths).into_bytes();
        }

        let full_text =
            is_textual(&content.mime).then(|| decode_text(&content.uti, &content.bytes));
        let (actor, provenance) = self
            .store
            .item_provenance(content.item.id)
            .unwrap_or((None, None));
        let staleness_verdict = provenance
            .as_ref()
            .and_then(|p| p.source_ref.as_ref())
            .map(|sref| crate::provenance::verify_source_ref(sref, None));
        let warnings = crate::provenance::scan_secret_warnings(
            full_text.as_deref(),
            content.item.source_url.as_deref(),
        );

        let slicing = line_offset.is_some() || line_limit.is_some();
        let (total_lines, line_range, selected_text) = match &full_text {
            Some(text) => {
                let lines: Vec<&str> = text.split_inclusive('\n').collect();
                let total = lines.len();
                if slicing {
                    let start = line_offset.unwrap_or(0).min(total);
                    let end = line_limit
                        .map_or(total, |n| start.saturating_add(n))
                        .min(total);
                    let slice = lines[start..end].concat();
                    (Some(total), Some((start, end)), Some(slice))
                } else {
                    (Some(total), None, Some(text.clone()))
                }
            }
            None => (None, None, None),
        };

        let needs_spill = selected_text
            .as_ref()
            .is_none_or(|t| t.len() > inline_limit);
        let (path, sha256, inline_text, truncated, spilled) = if needs_spill {
            let id = content.item.id;
            let digest = crate::provenance::sha256_hex(&content.bytes);
            let exported = self.store.while_kept(id, || {
                files::export(
                    &self.data_dir,
                    id,
                    &content.uti,
                    &content.bytes,
                    self.clock.now_unix_ms(),
                )
            })?;
            let path =
                exported.ok_or_else(|| not_found(format!("clip {id} was just deleted")))??;
            // CRITICAL P0 FIX: never send multi-KiB text inline alongside a spill file.
            let preview = selected_text
                .as_deref()
                .map(|t| truncate_utf8(t, SPILL_PREVIEW_BYTES));
            (Some(path), Some(digest), preview, true, true)
        } else {
            let partial_slice = match (total_lines, line_range) {
                (Some(total), Some((start, end))) => start > 0 || end < total,
                _ => false,
            };
            (None, None, selected_text, partial_slice, false)
        };

        Ok(GetResult {
            item: self.full_summary(&content.item)?,
            byte_size: content.bytes.len(),
            uti: content.uti,
            mime: content.mime,
            text: inline_text,
            truncated,
            spilled,
            path,
            sha256,
            total_lines,
            line_range,
            actor,
            provenance,
            staleness_verdict,
            warnings,
            handful_members: None,
        })
    }

    /// Adds a clip credited to the calling agent, then puts it on the live clipboard if asked.
    ///
    /// The clip is stored first. If the clipboard cannot be written the result says so in
    /// `copy_error` rather than failing, because the caller must not store it again.
    pub fn put(&mut self, offer: Offer) -> Result<PutResult, CmdError> {
        self.check_client_allowed()?;
        let policy = self.store.load_agent_policy()?;
        if !policy.allow_put {
            return Err(denied("agents may not add clips (Shelf settings)"));
        }
        if offer.copy && !policy.allow_live_clipboard_write {
            return Err(denied(
                "agents may not write the clipboard (Shelf settings)",
            ));
        }
        let idem_key = offer
            .idempotency_key
            .as_deref()
            .map(str::trim)
            .filter(|k| !k.is_empty())
            .map(str::to_owned);
        if let Some(ref key) = idem_key {
            if key.len() > 128 {
                return Err(invalid("idempotency_key must be 128 characters or fewer"));
            }
            if let Some(existing) = self.lookup_idempotency_key(key, &policy)? {
                return Ok(PutResult {
                    item: self.summary(&existing)?,
                    deduplicated: true,
                    first_source_app: None,
                    copied_to_clipboard: false,
                    copy_error: None,
                    listener_notified: false,
                });
            }
        }

        let provenance = agent_source_app(&self.agent_name);
        let source = IngestSourceApp {
            bundle_id: provenance.bundle_id,
            name: provenance.name,
            accent_argb: provenance.accent_argb,
            icon_png: None,
        };
        let pasteboard_items = [offer.representations];
        let primary_bytes = pasteboard_items[0].first().map(|r| r.bytes.as_slice());
        let actor = crate::provenance::detect_actor(
            &self.agent_name,
            offer.explicit_agent || self.explicit_agent,
            offer.is_mcp,
            Some(source.bundle_id.clone()),
        );
        let prov = crate::provenance::collect_provenance(
            offer.source_path.as_deref(),
            primary_bytes,
            offer.in_reply_to,
            !offer.is_mcp,
        );
        let ingest_options = IngestOptions {
            title_override: offer.title.clone(),
            mark_saved: offer.save,
            force_local_only: false,
            bypass_privacy_policy: true,
            defer_thumbnail: false,
        };
        let outcome = ingest_clipboard_items_with_provenance(
            self.store,
            &pasteboard_items,
            Some(&source),
            &PrivacyPolicy::default(),
            &self.device_id,
            self.clock,
            &IngestMeta {
                options: &ingest_options,
                actor: Some(&actor),
                provenance: prov.as_ref(),
            },
        )?;
        let IngestOutcome::Stored {
            item, deduplicated, ..
        } = outcome
        else {
            return Err(invalid(
                "that content is marked private, so it was not stored",
            ));
        };

        let copy_error = if offer.copy {
            let live: Vec<ClipboardRepresentation> = pasteboard_items
                .into_iter()
                .flatten()
                .map(|rep| ClipboardRepresentation {
                    uti: rep.uti,
                    bytes: rep.bytes,
                })
                .collect();
            self.clipboard
                .write_representations(&live, true)
                .err()
                .map(|e| e.to_string())
        } else {
            None
        };
        let copied = offer.copy && copy_error.is_none();
        if let Some(ref key) = idem_key {
            self.store_idempotency_key(key, item.id);
        }
        drop(self.store.record_event(&shelf_protocol::ClipEvent {
            at_ms: self.clock.now_unix_ms(),
            item_id: Some(item.id),
            kind: ClipEventKind::Copied,
            app_bundle_id: Some(source.bundle_id.clone()),
            app_name: Some(source.name.clone()),
            detail: Some("put".to_owned()),
        }));
        self.record(
            AgentAction::Put,
            Some(item.id),
            Some(if copied { "copy=true" } else { "copy=false" }),
        );
        let listener_notified = notify_listener(
            &self.data_dir,
            &ShelfNotifyEvent::ItemStored {
                item_id: item.id,
                copied_live: copied,
            },
        );

        let mut summary = self.summary(&item)?;
        let first_source_app = summary
            .source_app
            .replace(source.name)
            .filter(|_| summary.source_bundle_id.as_deref() != Some(source.bundle_id.as_str()));
        summary.source_bundle_id = Some(source.bundle_id);
        if offer.title.is_some() {
            summary.title = offer.title;
        }
        Ok(PutResult {
            item: summary,
            deduplicated,
            first_source_app,
            copied_to_clipboard: copied,
            copy_error,
            listener_notified,
        })
    }

    /// Promotes an existing clip onto the live OS clipboard, keeping its pasteboard items apart
    /// and marking it so the watcher does not capture it again.
    pub fn copy(&mut self, target: &str, plain_only: bool) -> Result<CopyResult, CmdError> {
        self.copy_as(target, plain_only.then_some("plain"))
    }

    /// Promotes an existing clip onto the live clipboard as `plain`, `html`, `raw`, or all
    /// captured formats (`None`). Rejects `latest` and records a before-image for `undo-copy`.
    pub fn copy_as(&mut self, target: &str, mode: Option<&str>) -> Result<CopyResult, CmdError> {
        self.check_client_allowed()?;
        let policy = self.store.load_agent_policy()?;
        if !policy.allow_read || !policy.allow_live_clipboard_write {
            return Err(denied(
                "agents may not write the clipboard (Shelf settings)",
            ));
        }
        if is_latest(target) {
            return Err(invalid(
                "copy rejects 'latest'; pass an explicit clip ID from shelf find/list or put",
            ));
        }
        let item = self.resolve_item(target, &policy)?;
        let plain_only = matches!(mode, Some("plain"));
        let items = match mode {
            None | Some("plain") => self.for_clipboard(&item, plain_only)?,
            Some("html") => {
                let rep = select_representation(&item, Some("public.html")).ok_or_else(|| {
                    not_found(format!("clip {} has no text/html representation", item.id))
                })?;
                let bytes = self
                    .store
                    .content(item.id, rep.blob_hash)?
                    .ok_or_else(|| not_here(&item))?;
                vec![vec![ClipboardRepresentation {
                    uti: rep.uti.clone(),
                    bytes,
                }]]
            }
            Some("raw") => {
                let rep = select_representation(&item, None).ok_or_else(|| {
                    not_found(format!("clip {} has no stored representations", item.id))
                })?;
                let bytes = self
                    .store
                    .content(item.id, rep.blob_hash)?
                    .ok_or_else(|| not_here(&item))?;
                vec![vec![ClipboardRepresentation {
                    uti: rep.uti.clone(),
                    bytes,
                }]]
            }
            Some(other) => {
                return Err(invalid(format!(
                    "unsupported copy format '{other}'; use plain, html, or raw"
                )));
            }
        };
        // Fail closed when the current clipboard snapshot cannot be inspected: never persist a
        // potentially concealed, transient, or unrelated before-image.
        let (before_sensitive, live_first_hash) = match self.clipboard.read_snapshot() {
            Ok(snap) => {
                let sensitive = snap.is_concealed
                    || snap.all_utis().iter().any(|u| {
                        shelf_platform::is_concealed_uti(u)
                            || matches!(
                                *u,
                                "org.nspasteboard.TransientType"
                                    | "org.nspasteboard.AutoGeneratedType"
                            )
                    });
                let first_hash = snap
                    .items
                    .first()
                    .and_then(|reps| reps.first())
                    .filter(|r| !r.bytes.is_empty())
                    .map(|r| shelf_core::hash_bytes(&r.bytes));
                (sensitive, first_hash)
            }
            Err(_) => (true, None),
        };
        let before_item_id = if before_sensitive {
            None
        } else {
            self.store
                .search_for_agent(&ParsedQuery::default(), &policy, 1, 0)?
                .items
                .into_iter()
                .next()
                .filter(|prev| {
                    prev.id != item.id
                        && live_first_hash
                            .is_some_and(|h| prev.representations.iter().any(|r| r.blob_hash == h))
                })
                .map(|prev| prev.id)
        };
        let representations_written = items.iter().map(Vec::len).sum();
        let change_count = self.clipboard.write_items(&items, true)?;
        let os_gen = u64::try_from(change_count.max(0)).unwrap_or(0);
        let mut fence = crate::events_cmd::WriteFence::load_persisted(self.store)
            .unwrap_or_else(|_| crate::events_cmd::WriteFence::new());
        fence.record_write(item.id, os_gen, format!("copy-{}", item.id));
        drop(fence.persist_latest(self.store));
        if let Some(before_id) = before_item_id {
            drop(crate::events_cmd::record_before_image_for_copy(
                self.store,
                before_id,
                item.id,
                os_gen,
                before_sensitive,
                self.clock,
            ));
        }
        self.record(
            AgentAction::CopyToClipboard,
            Some(item.id),
            Some(mode.unwrap_or("rich")),
        );
        let _ = notify_listener(
            &self.data_dir,
            &ShelfNotifyEvent::ClipboardCopied { item_id: item.id },
        );

        Ok(CopyResult {
            item_id: item.id.to_string(),
            plain_only,
            representations_written,
            change_count,
        })
    }

    /// Restores the clip present before the last `shelf copy` only if the OS clipboard generation
    /// still matches our write and policy permits reading/writing it.
    pub fn undo_copy(&mut self) -> Result<UndoCopyResult, CmdError> {
        self.check_client_allowed()?;
        let policy = self.store.load_agent_policy()?;
        if !policy.allow_read || !policy.allow_live_clipboard_write {
            return Err(denied(
                "agents may not write the clipboard (Shelf settings)",
            ));
        }
        let mut fence = crate::events_cmd::WriteFence::load_persisted(self.store)
            .unwrap_or_else(|_| crate::events_cmd::WriteFence::new());
        let out = crate::events_cmd::run_undo_copy_with_policy(
            self.store,
            self.clipboard,
            Some(&mut fence),
            Some(&policy),
            self.clock,
        )?;
        if out.restored {
            drop(fence.persist_latest(self.store));
        }
        let change_count = out
            .os_generation
            .and_then(|g| i64::try_from(g).ok())
            .or_else(|| self.clipboard.change_count().ok())
            .unwrap_or(0);
        Ok(UndoCopyResult {
            restored: out.restored,
            restored_item_id: out.before_item_id,
            change_count,
            reason: out.reason,
        })
    }

    /// Appends a neutral trigger event to local `clip_events` and broadcasts over `shelf.sock`
    /// without executing anything inside Shelf.
    pub fn trigger(
        &mut self,
        source: &str,
        item_target: Option<&str>,
        detail: Option<&str>,
    ) -> Result<TriggerResult, CmdError> {
        let clean_source: String = source
            .chars()
            .filter(|c| !c.is_control())
            .take(64)
            .collect();
        let clean_source = clean_source.trim().to_owned();
        if clean_source.is_empty() {
            return Err(invalid("--source must not be empty"));
        }
        let item_id = match item_target {
            Some(target) => Some(self.resolve_local_item(target)?.id),
            None => None,
        };
        let out = crate::events_cmd::run_trigger_with_detail(
            self.store,
            &self.data_dir,
            &clean_source,
            item_id,
            Some(&self.agent_name),
            detail,
            self.clock,
        )?;
        Ok(TriggerResult {
            seq: out.seq,
            event_id: out.event_id,
            source: out.source,
            item_id: out.item_id,
            listener_notified: out.listener_notified,
        })
    }

    /// Sets or clears the saved mark on an item (rejects `latest`).
    pub fn set_saved(&mut self, target: &str, saved: bool) -> Result<ItemSummary, CmdError> {
        self.check_client_allowed()?;
        let policy = self.store.load_agent_policy()?;
        if !policy.allow_put {
            return Err(denied("agents may not change clips (Shelf settings)"));
        }
        if is_latest(target) {
            return Err(invalid(
                "save/unsave rejects 'latest'; pass an explicit clip ID from shelf find/list or put",
            ));
        }
        let item = self.resolve_item(target, &policy)?;
        let _ = self.store.set_saved(item.id, saved, self.clock)?;
        self.record(
            AgentAction::Save,
            Some(item.id),
            Some(if saved { "saved=true" } else { "saved=false" }),
        );
        let _ = notify_listener(
            &self.data_dir,
            &ShelfNotifyEvent::ItemSaved {
                item_id: item.id,
                is_saved: saved,
            },
        );
        let updated = self.store.get_item(item.id)?.unwrap_or(item);
        self.summary(&updated)
    }

    /// Takes a clip, and any export of it, off the shelf. Returns its ID, and why
    /// traces of it are still on disk if some are.
    ///
    /// `target` must be a whole ID or a short one as printed. `latest`, and a shorter start of an
    /// ID, may be another clip by the time it is looked up, and surely is when a caller asks twice.
    /// Without `at_once` the clip is only hidden, so a person can still bring it back. [`tidy`]
    /// erases it later, and paired devices hear of it then. With `at_once` that need not be waited
    /// for: a hidden clip is erased as well.
    pub fn delete(
        &mut self,
        target: &str,
        at_once: bool,
    ) -> Result<(String, Option<Unfinished>), CmdError> {
        self.check_client_allowed()?;
        let policy = self.store.load_agent_policy()?;
        if !policy.allow_put {
            return Err(denied("agents may not delete clips (Shelf settings)"));
        }
        let digits = id_digits(target);
        if digits.as_ref().is_none_or(|d| d.len() < SHORT_ID_DIGITS) {
            return Err(invalid(format!(
                "delete needs a clip ID as shelf list prints it, at least {SHORT_ID_DIGITS} characters; latest or a shorter start may be another clip by now"
            )));
        }
        let id = self.resolve_id(target, ShelfStore::ids_ever_starting_with, Some(&policy))?;
        let Some(item) = self.readable(id, &policy)? else {
            let digits = id.to_string().replace('-', "");
            return if self.store.ids_ever_starting_with(&digits, 1)?.is_empty() {
                Err(not_found(format!("no clip {id}")))
            } else {
                // Erased before. Saying so again is what whoever asks twice needs.
                Ok((id.to_string(), None))
            };
        };
        let unfinished = if at_once {
            self.store.erase_item(item.id, self.clock)?.unfinished
        } else {
            let _ = self.store.hide_item(item.id, self.clock)?;
            None
        };
        files::sweep_exports(self.store, &self.data_dir, self.clock.now_unix_ms());
        self.record(AgentAction::Delete, Some(item.id), None);
        let _ = notify_listener(
            &self.data_dir,
            &ShelfNotifyEvent::ItemDeleted { item_id: item.id },
        );
        Ok((item.id.to_string(), unfinished))
    }

    /// Returns store health, Accessibility status, live clipboard generation, and active policy.
    pub fn status(&self) -> Result<StatusResult, CmdError> {
        Ok(StatusResult {
            version: env!("CARGO_PKG_VERSION"),
            data_dir: self.data_dir.to_string_lossy().into_owned(),
            stats: self.store.stats()?,
            accessibility_granted: self.injector.has_accessibility_permission(),
            clipboard_change_count: self.clipboard.change_count().ok(),
            agent_policy: self.store.load_agent_policy()?,
            app: app_status(),
        })
    }

    /// Reads recent `agent_audit` records.
    pub fn audit(&self, limit: usize) -> Result<Vec<AuditRow>, CmdError> {
        let entries = self.store.recent_agent_audit(limit)?;
        Ok(entries
            .into_iter()
            .map(|e| AuditRow {
                timestamp_ms: e.timestamp_ms,
                agent_name: e.agent_name,
                action: e.action,
                item_id: e.item_id.map(|id| id.to_string()),
                detail: e.detail,
            })
            .collect())
    }

    /// Reads recent local-only `clip_events` rows (never exposed over MCP).
    pub fn events(&self, limit: usize) -> Result<Vec<EventRow>, CmdError> {
        let entries = self.store.recent_events(limit)?;
        Ok(entries
            .into_iter()
            .map(|e| EventRow {
                at_ms: e.at_ms,
                kind: e.kind,
                item_id: e.item_id.map(|id| id.to_string()),
                app_name: e.app_name,
                detail: e.detail,
            })
            .collect())
    }

    /// Erases all local-only `clip_events` rows and notifies a warm `Shelf.app` to rotate its
    /// event stream epoch and clear its in-memory replay ring.
    pub fn clear_events(&self) -> Result<(), CmdError> {
        self.store.clear_events()?;
        let _ = notify_listener(
            &self.data_dir,
            &ShelfNotifyEvent::EventsCleared {
                boot_epoch: self.store.boot_epoch(),
            },
        );
        Ok(())
    }

    /// Builds a local-only provenance, paste-trail, and live staleness report for one clip.
    ///
    /// Runs strictly for human CLI inspection (`tool: None` in `args.rs`): `SourceContext` and
    /// `clip_events` are never exposed over MCP.
    pub fn why(&self, target: &str) -> Result<WhyResult, CmdError> {
        let item = self.resolve_local_item(target)?;
        let context = self
            .store
            .get_item_context(item.id)?
            .filter(|ctx| !ctx.is_empty());
        let trail = self.store.item_trail(item.id)?;
        let (actor, provenance) = self.store.item_provenance(item.id)?;
        let occurrences = self.store.item_occurrences(item.id)?;
        let base_dir = context
            .as_ref()
            .and_then(|c| c.document_path.as_deref())
            .and_then(|p| {
                let path = Path::new(p);
                let repo = provenance.as_ref().and_then(|pr| pr.repo.as_deref());
                crate::provenance::resolve_repo_root(path, repo)
            });
        let staleness_verdict = provenance
            .as_ref()
            .and_then(|p| p.source_ref.as_ref())
            .map(|sref| crate::provenance::verify_source_ref(sref, base_dir.as_deref()));
        let warnings = crate::provenance::scan_secret_warnings(
            Some(&item.preview_text),
            item.source_url.as_deref(),
        );
        let staleness = collect_staleness(&item, context.as_ref());
        Ok(WhyResult {
            id: item.id.to_string(),
            short_id: self.short_id(item.id)?,
            kind: item.kind,
            created_at_ms: item.created_at_ms,
            updated_at_ms: item.updated_at_ms,
            origin_device: item.origin_device.as_str().to_owned(),
            source_app: item.source_app.as_ref().map(|a| a.name.clone()),
            source_bundle_id: item.source_app.as_ref().map(|a| a.bundle_id.clone()),
            source_url: item.source_url,
            is_saved: item.is_saved,
            is_local_only: item.is_local_only,
            actor,
            provenance,
            occurrences,
            staleness_verdict,
            warnings,
            context,
            trail,
            staleness,
        })
    }

    fn check_client_allowed(&self) -> Result<(), CmdError> {
        self.store
            .check_agent_client_allowed(&self.agent_name)
            .map_err(denied)
    }

    fn reading_policy(&self) -> Result<AgentPolicy, CmdError> {
        self.check_client_allowed()?;
        let policy = self.store.load_agent_policy()?;
        if policy.allow_read {
            Ok(policy)
        } else {
            Err(denied("agents may not read clips (Shelf settings)"))
        }
    }

    fn record(&self, action: AgentAction, item: Option<ItemId>, detail: Option<&str>) {
        drop(
            self.store
                .record_agent_audit(&self.agent_name, action, item, detail, self.clock),
        );
    }

    fn for_clipboard(
        &self,
        item: &ClipItem,
        plain_only: bool,
    ) -> Result<Vec<Vec<ClipboardRepresentation>>, CmdError> {
        for_clipboard(self.store, item, plain_only).map_err(|why| not_ready(item, why))
    }

    /// [`Self::summary`] and the page's address, for the one clip that was asked about.
    fn full_summary(&self, item: &ClipItem) -> Result<ItemSummary, CmdError> {
        Ok(ItemSummary {
            source_url: item.source_url.clone(),
            ..self.summary(item)?
        })
    }

    pub(crate) fn summary(&self, item: &ClipItem) -> Result<ItemSummary, CmdError> {
        let mut details = serde_json::to_value(&item.details)
            .map_err(|e| CmdError::new(WireErrorCode::Internal, e.to_string()))?;
        if let ItemDetails::Image(ImageMeta {
            thumb_hash: Some(hash),
            ..
        })
        | ItemDetails::File(FileMeta {
            thumb_hash: Some(hash),
            ..
        }) = &item.details
        {
            details["thumb_hash"] = hash.to_hex().into();
        }
        Ok(ItemSummary {
            id: item.id.to_string(),
            short_id: self.short_id(item.id)?,
            kind: item.kind,
            created_at_ms: item.created_at_ms,
            updated_at_ms: item.updated_at_ms,
            title: item.title.clone(),
            preview_text: item.preview_text.clone(),
            source_app: item.source_app.as_ref().map(|a| a.name.clone()),
            source_bundle_id: item.source_app.as_ref().map(|a| a.bundle_id.clone()),
            site: item
                .source_url
                .as_deref()
                .and_then(Page::parse)
                .map(|page| page.site().to_owned()),
            source_url: None,
            is_saved: item.is_saved,
            details,
            representations: item
                .representations
                .iter()
                .map(|r| RepSummary {
                    uti: r.uti.clone(),
                    mime: r.mime.clone(),
                    byte_size: r.byte_size,
                })
                .collect(),
        })
    }

    /// The first [`SHORT_ID_DIGITS`] of the ID, or all of it when another clip shares them or did.
    fn short_id(&self, id: ItemId) -> Result<String, CmdError> {
        let full = id.to_string();
        let short = short_prefix(id);
        Ok(if self.store.ids_ever_starting_with(&short, 2)?.len() > 1 {
            full
        } else {
            short
        })
    }

    fn lookup_idempotency_key(
        &self,
        key: &str,
        policy: &AgentPolicy,
    ) -> Result<Option<ClipItem>, CmdError> {
        let scoped = format!("{}\0{key}", self.agent_name);
        let entries: Vec<(String, String, u64)> = self
            .store
            .get_setting(SETTING_IDEMPOTENCY_KEYS)?
            .unwrap_or_default();
        let Some((_, id_str, _)) = entries.iter().rev().find(|(k, _, _)| k == &scoped) else {
            return Ok(None);
        };
        let Ok(id) = ItemId::from_str(id_str) else {
            return Ok(None);
        };
        let Some(item) = self.store.get_item(id)? else {
            return Ok(None);
        };
        if item.deleted_at_ms.is_some() {
            return Ok(None);
        }
        let app = item.source_app.as_ref().map(|a| a.bundle_id.as_str());
        if !policy.can_read_item(item.is_local_only, app) {
            return Ok(None);
        }
        Ok(Some(item))
    }

    fn store_idempotency_key(&self, key: &str, id: ItemId) {
        let scoped = format!("{}\0{key}", self.agent_name);
        let mut entries: Vec<(String, String, u64)> = self
            .store
            .get_setting(SETTING_IDEMPOTENCY_KEYS)
            .ok()
            .flatten()
            .unwrap_or_default();
        entries.retain(|(k, _, _)| k != &scoped);
        entries.push((scoped, id.to_string(), self.clock.now_unix_ms()));
        if entries.len() > MAX_IDEMPOTENCY_KEYS {
            let drain = entries.len() - MAX_IDEMPOTENCY_KEYS;
            entries.drain(..drain);
        }
        drop(self.store.set_setting(SETTING_IDEMPOTENCY_KEYS, &entries));
    }

    /// `find` looks up the clips a start of an ID could mean.
    fn resolve_id(
        &self,
        given: &str,
        find: fn(&ShelfStore, &str, usize) -> Result<Vec<ItemId>, StoreError>,
        policy: Option<&AgentPolicy>,
    ) -> Result<ItemId, CmdError> {
        let given = given.trim();
        let digits = id_digits(given).ok_or_else(|| {
            invalid(format!(
                "{given} is not a clip ID; use one from shelf find/list, at least its first {MIN_ID_DIGITS} hex characters"
            ))
        })?;
        if let Ok(id) = ItemId::from_str(&digits) {
            return Ok(id);
        }
        let found = find(self.store, &digits, 10)?;
        match found.as_slice() {
            [] => Err(not_found(format!("no clip {given}"))),
            [id] => Ok(*id),
            several => {
                let now = self.clock.now_unix_ms();
                let mut lines = Vec::with_capacity(several.len());
                for id in several {
                    let row = match self.store.get_item(*id).ok().flatten() {
                        Some(item)
                            if policy.is_none_or(|p| {
                                let app = item.source_app.as_ref().map(|a| a.bundle_id.as_str());
                                p.can_read_item(item.is_local_only, app)
                            }) =>
                        {
                            let secs = now.saturating_sub(item.updated_at_ms) / 1_000;
                            let age = match secs {
                                0..60 => format!("{secs}s"),
                                60..3_600 => format!("{}m", secs / 60),
                                3_600..86_400 => format!("{}h", secs / 3_600),
                                _ => format!("{}d", secs / 86_400),
                            };
                            let actor = item.source_app.as_ref().map_or("-", |a| {
                                a.name.strip_prefix("Agent · ").unwrap_or(&a.name)
                            });
                            let preview: String = item
                                .preview_text
                                .chars()
                                .filter(|c| !c.is_control())
                                .take(40)
                                .collect();
                            format!("  {id}	{age}	{actor}	{preview}")
                        }
                        _ => format!("  {id}	-	-	(unavailable)"),
                    };
                    lines.push(row);
                }
                Err(invalid(format!(
                    "{given} matches more than one clip:
{}",
                    lines.join(
                        "
"
                    )
                )))
            }
        }
    }

    fn resolve_item(&self, target: &str, policy: &AgentPolicy) -> Result<ClipItem, CmdError> {
        if is_latest(target) {
            return self
                .store
                .latest_item(None, Some(policy))?
                .ok_or_else(|| not_found("the shelf is empty"));
        }
        let id = self.resolve_id(target, ShelfStore::ids_starting_with, Some(policy))?;
        match self.store.project_item_for_policy(id, policy, None)? {
            ItemReadStatus::Visible(item) => Ok(*item),
            ItemReadStatus::Denied => Err(denied("that clip is hidden from agents")),
            ItemReadStatus::Missing | ItemReadStatus::OutsideWindow => {
                Err(not_found(format!("no clip {id}")))
            }
        }
    }

    fn resolve_local_item(&self, target: &str) -> Result<ClipItem, CmdError> {
        if is_latest(target) {
            return self
                .store
                .latest_item(None, None)?
                .ok_or_else(|| not_found("the shelf is empty"));
        }
        let id = self.resolve_id(target, ShelfStore::ids_starting_with, None)?;
        self.store
            .get_item(id)?
            .filter(|item| item.deleted_at_ms.is_none())
            .ok_or_else(|| not_found(format!("no clip {id}")))
    }

    /// The clip, deleted a moment ago or not, if agents may know of it.
    fn readable(&self, id: ItemId, policy: &AgentPolicy) -> Result<Option<ClipItem>, CmdError> {
        let item = self.store.get_item(id)?;
        if item.as_ref().is_some_and(|item| {
            let app = item.source_app.as_ref().map(|a| a.bundle_id.as_str());
            !policy.can_read_item(item.is_local_only, app)
        }) {
            return Err(denied("that clip is hidden from agents"));
        }
        Ok(item)
    }
}

/// Maximum file entries stat'd during a single `shelf why` run.
const MAX_STALENESS_FILES: usize = 50;

fn collect_staleness(item: &ClipItem, context: Option<&SourceContext>) -> Vec<PathCheck> {
    let mut checks = Vec::new();
    let mut doc_path_seen = None;
    if let Some(ctx) = context
        && let Some(doc_path) = ctx.document_path.as_deref()
        && !doc_path.is_empty()
    {
        let clean = doc_path.strip_prefix("file://").unwrap_or(doc_path);
        doc_path_seen = Some(clean);
        checks.push(check_path_staleness(
            "document",
            clean,
            None,
            item.created_at_ms,
            ctx.git_branch.as_deref(),
        ));
    }
    if let ItemDetails::File(meta) = &item.details {
        for entry in meta.entries.iter().take(MAX_STALENESS_FILES) {
            let clean = entry.path.strip_prefix("file://").unwrap_or(&entry.path);
            if clean.is_empty() || doc_path_seen == Some(clean) {
                continue;
            }
            checks.push(check_path_staleness(
                "file",
                clean,
                entry.modified_at_ms,
                item.created_at_ms,
                None,
            ));
        }
    }
    checks
}

fn check_path_staleness(
    role: &'static str,
    raw_path: &str,
    recorded_modified_ms: Option<u64>,
    reference_ms: u64,
    recorded_branch: Option<&str>,
) -> PathCheck {
    let path = Path::new(raw_path);
    let current_modified_ms = std::fs::metadata(path).ok().and_then(|meta| {
        meta.modified()
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .and_then(|d| u64::try_from(d.as_millis()).ok())
    });
    let status = match std::fs::metadata(path) {
        Err(_) => StalenessStatus::Missing,
        Ok(_) => match (recorded_modified_ms, current_modified_ms) {
            (Some(rec), Some(cur)) if cur != rec => StalenessStatus::Modified,
            (None, Some(cur)) if cur > reference_ms => StalenessStatus::Modified,
            _ => StalenessStatus::Unchanged,
        },
    };
    let current_branch = if role == "document" {
        resolve_git_context(path).1
    } else {
        None
    };
    let branch_changed = recorded_branch.is_some() && current_branch.as_deref() != recorded_branch;
    PathCheck {
        role,
        path: raw_path.to_owned(),
        status,
        recorded_modified_ms,
        current_modified_ms,
        recorded_branch: recorded_branch.map(str::to_owned),
        current_branch,
        branch_changed,
    }
}

/// Erases clips that agents deleted a while ago, and exports nobody needs any more.
///
/// Every long-running part of `shelf` calls it now and then, and so does every short command, so
/// a deleted clip goes for good whether or not the app is running. What fails now, such as on a
/// busy store, is tried again next time.
pub fn tidy(store: &mut ShelfStore, data_dir: &Path, clock: &dyn Clock) {
    let now = clock.now_unix_ms();
    drop(store.erase_hidden_older_than(now.saturating_sub(UNDO_TIME_MS), clock));
    files::sweep_exports(store, data_dir, now);
}

/// The hex digits of an ID or the start of one, or `None` if `given` is something else.
#[must_use]
pub fn id_digits(given: &str) -> Option<String> {
    let digits = given.trim().replace('-', "").to_ascii_lowercase();
    (digits.len() >= MIN_ID_DIGITS && digits.bytes().all(|b| b.is_ascii_hexdigit()))
        .then_some(digits)
}

/// Returns `true` when `target` names the newest clip (`latest`, case-insensitive).
#[must_use]
pub fn is_latest(target: &str) -> bool {
    target.trim().eq_ignore_ascii_case("latest")
}

fn type_names<'a>(names: impl Iterator<Item = &'a str>) -> String {
    let mut names: Vec<&str> = names.map(type_name).collect();
    names.dedup();
    names.join(", ")
}

fn invalid(message: impl Into<String>) -> CmdError {
    CmdError::new(WireErrorCode::InvalidArgument, message)
}

fn not_found(message: impl Into<String>) -> CmdError {
    CmdError::new(WireErrorCode::NotFound, message)
}

fn not_ready(item: &ClipItem, why: NotReady) -> CmdError {
    match why {
        NotReady::NotHere => not_here(item),
        NotReady::NoPlainText => not_found(format!("clip {} has no plain text", item.id)),
        NotReady::Store(err) => err.into(),
    }
}

/// The names of plain text, as UTI and MIME type.
fn plain_text() -> (String, String) {
    (PLAIN_TEXT.to_owned(), "text/plain".to_owned())
}

fn not_here(item: &ClipItem) -> CmdError {
    not_found(format!(
        "that clip's content is not on this device; `shelf sync fetch {}` asks the others for it",
        item.id
    ))
}

fn denied(message: impl Into<String>) -> CmdError {
    CmdError::new(WireErrorCode::PolicyDenied, message)
}

/// Picks `wanted`, or the format a reader most likely wants: the picture for a picture, else text.
fn select_representation<'a>(
    item: &'a ClipItem,
    wanted: Option<&str>,
) -> Option<&'a RepresentationMeta> {
    let find = |uti: &str| item.representations.iter().find(|r| r.uti == uti);
    if let Some(uti) = wanted {
        return find(uti);
    }
    let pictures: &[&str] = if item.kind == ContentKind::Image {
        &[
            "public.png",
            "public.jpeg",
            "org.webmproject.webp",
            "public.webp",
            "com.compuserve.gif",
            "public.tiff",
            "public.heic",
            "public.svg-image",
        ]
    } else {
        &[]
    };
    let texts = [
        "public.utf8-plain-text",
        "public.plain-text",
        "public.text",
        "public.utf16-plain-text",
        "public.utf16-external-plain-text",
        "public.url",
        "public.file-url",
        "public.html",
    ];
    pictures
        .iter()
        .copied()
        .chain(texts)
        .find_map(find)
        .or_else(|| {
            // Where it was copied from is not what was copied.
            let mut formats = item.representations.iter();
            formats.find(|rep| rep.uti != SOURCE_URL_UTI)
        })
}

struct HandfulExpansion {
    members: Vec<HandfulMemberResult>,
    warnings: Vec<String>,
    total_lines: usize,
    line_range: Option<(usize, usize)>,
    truncated: bool,
}

fn missing_handful_member(item_id: ItemId, role: Option<String>) -> HandfulMemberResult {
    HandfulMemberResult {
        item_id: item_id.to_string(),
        short_id: short_prefix(item_id),
        role,
        status: "missing",
        kind: None,
        title: None,
        mime: None,
        byte_size: None,
        preview_text: None,
        text: None,
        truncated: false,
        spilled: false,
        path: None,
        sha256: None,
    }
}

fn cap_preview(raw: &str, max_chars: usize, max_bytes: usize) -> Option<String> {
    if max_chars == 0 || max_bytes == 0 || raw.is_empty() {
        return None;
    }
    let by_chars: String = raw.chars().take(max_chars).collect();
    let clipped = truncate_utf8(&by_chars, max_bytes);
    (!clipped.is_empty()).then_some(clipped)
}

fn push_unique_warnings(dst: &mut Vec<String>, incoming: Vec<String>) {
    for warning in incoming {
        if !dst.contains(&warning) {
            dst.push(warning);
        }
    }
}

fn short_prefix(id: ItemId) -> String {
    let mut short = id.to_string().replace('-', "");
    short.truncate(SHORT_ID_DIGITS);
    short
}

fn is_textual(mime: &str) -> bool {
    is_textual_mime(mime)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    use crate::content::representations;
    use shelf_core::FakeClock;
    use shelf_platform::{ActiveAppInfo, ClipboardSnapshot, FakePlatform, PlatformError};
    use shelf_protocol::{Hlc, SyncOp, SyncOpKind};
    use shelf_store::{ContentPart, PartialAccess, StoreConfig};

    /// A throwaway store and pretend clipboard.
    pub(crate) struct Bench {
        dir: tempfile::TempDir,
        store: ShelfStore,
        pub(crate) fake: FakePlatform,
        pub(crate) clock: FakeClock,
    }

    impl Bench {
        pub(crate) fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            let config = StoreConfig::new(dir.path().to_path_buf());
            Self {
                store: ShelfStore::open(&config, DeviceId::new("mac-test")).unwrap(),
                dir,
                fake: FakePlatform::new(),
                clock: FakeClock::new(1_766_586_000_000),
            }
        }

        pub(crate) fn dir(&self) -> &Path {
            self.dir.path()
        }

        pub(crate) fn ops(&mut self, agent: &str) -> ShelfOps<'_> {
            self.clock.advance(1_000);
            ShelfOps {
                store: &mut self.store,
                clipboard: &self.fake,
                injector: &self.fake,
                clock: &self.clock,
                data_dir: self.dir.path().to_path_buf(),
                device_id: DeviceId::new("mac-test"),
                agent_name: agent.to_owned(),
                explicit_agent: false,
            }
        }

        /// Stores text the way a capture would.
        fn capture(&mut self, text: &str, options: &IngestOptions) -> ClipItem {
            self.capture_item(&[("public.utf8-plain-text", text)], options)
        }

        fn capture_item(&mut self, reps: &[(&str, &str)], options: &IngestOptions) -> ClipItem {
            let reps = reps.iter().map(|(uti, bytes)| RawRepresentation {
                uti: (*uti).to_owned(),
                bytes: bytes.as_bytes().to_vec(),
            });
            self.capture_items(&[reps.collect()], options)
        }

        fn capture_items(
            &mut self,
            items: &[Vec<RawRepresentation>],
            options: &IngestOptions,
        ) -> ClipItem {
            self.clock.advance(1_000);
            let outcome = ingest_clipboard_items(
                &mut self.store,
                items,
                None,
                &PrivacyPolicy::default(),
                &DeviceId::new("mac-test"),
                &self.clock,
                options,
            );
            match outcome.unwrap() {
                IngestOutcome::Stored { item, .. } => *item,
                other => panic!("not stored: {other:?}"),
            }
        }

        /// Hears of `item` from the device it was copied on, which sends only `content` along.
        fn receive(&mut self, item: ClipItem, content: &[&str]) {
            let content: Vec<_> = content
                .iter()
                .map(|bytes| self.store.blobs().stage_blob(bytes.as_bytes()).unwrap())
                .collect();
            let device_id = DeviceId::new("linux:0123456789abcdef");
            let item = ClipItem {
                origin_device: device_id.clone(),
                ..item
            };
            let op = SyncOp {
                op_id: ItemId::from_unix_ms(1, [9; 10]),
                hlc: Hlc {
                    wall_ms: item.updated_at_ms,
                    counter: 0,
                    device_id,
                },
                item_id: item.id,
                kind: SyncOpKind::InsertItem {
                    item: Box::new(item),
                },
            };
            self.store
                .apply_remote_sync_ops_batch(&[(1, op)], &content, &self.clock)
                .unwrap();
        }

        /// Fetches the one file of a received clip. Returns where it is now.
        fn fetch_file(&mut self, id: ItemId, content: &[u8]) -> PathBuf {
            let part = ContentPart::File(0);
            let PartialAccess::Open(partial) = self.store.open_partial(id, part).unwrap() else {
                panic!("the transfer could not start")
            };
            let mut partial = partial.read().unwrap();
            partial.append(content).unwrap();
            assert!(self.store.publish(id, &partial.finish().unwrap()).unwrap());
            let item = self.store.get_item(id).unwrap().unwrap();
            let [landed] = &self.store.local_file_paths(&item)[..] else {
                panic!("it did not land")
            };
            landed.clone()
        }

        /// The first item on the pretend clipboard, format by format.
        fn pasted(&self) -> Vec<(String, String)> {
            let items = self.fake.clipboard_items();
            let reps = items.into_iter().next().unwrap_or_default().into_iter();
            reps.map(|rep| (rep.uti, String::from_utf8(rep.bytes).unwrap()))
                .collect()
        }
    }

    fn assert_not_here(bench: &mut Bench, id: &str, types: &[Option<&str>]) {
        let before = bench.fake.change_count().unwrap();
        let mut ops = bench.ops("codex");
        for wanted in types {
            let errors = [
                ops.get(id, *wanted).map(drop),
                ops.read(id, *wanted).map(drop),
                ops.copy(id, false).map(drop),
            ];
            for done in errors {
                let err = done.unwrap_err();
                assert_eq!(err.exit_code(), 3);
                assert!(err.message.contains(&format!("`shelf sync fetch {id}`")));
            }
        }
        assert_eq!(bench.fake.change_count().unwrap(), before);
    }

    fn offer(bytes: &[u8], title: Option<&str>) -> Offer {
        Offer {
            representations: representations(bytes.to_vec(), None, None).unwrap(),
            title: title.map(str::to_owned),
            ..Offer::default()
        }
    }

    fn png() -> Vec<u8> {
        let mut png = vec![0u8; 24];
        png[..8].copy_from_slice(b"\x89PNG\r\n\x1a\n");
        png[16..20].copy_from_slice(&320u32.to_be_bytes());
        png[20..24].copy_from_slice(&240u32.to_be_bytes());
        png
    }

    /// A machine with no display server.
    struct NoClipboard;

    impl ClipboardBackend for NoClipboard {
        fn change_count(&self) -> Result<i64, PlatformError> {
            Err(PlatformError::Unavailable("no display".into()))
        }
        fn read_snapshot(&self) -> Result<ClipboardSnapshot, PlatformError> {
            Err(PlatformError::Unavailable("no display".into()))
        }
        fn write_representations(
            &self,
            _: &[ClipboardRepresentation],
            _: bool,
        ) -> Result<i64, PlatformError> {
            Err(PlatformError::Unavailable("no display".into()))
        }
    }

    #[test]
    fn a_put_without_a_clipboard_is_stored_and_says_so() {
        let mut bench = Bench::new();
        let mut ops = bench.ops("codex");
        ops.clipboard = &NoClipboard;
        let put = ops
            .put(Offer {
                copy: true,
                ..offer(b"kept", None)
            })
            .unwrap();
        assert!(!put.copied_to_clipboard);
        assert!(put.copy_error.unwrap().contains("no display"));
        assert_eq!(ops.latest(None, false).unwrap().id, put.item.id);
        assert_eq!(ops.copy("latest", false).unwrap_err().exit_code(), 2);
        assert_eq!(ops.copy(&put.item.id, false).unwrap_err().exit_code(), 5);
    }

    #[test]
    fn putting_the_same_thing_again_answers_with_the_new_title_and_source() {
        let mut bench = Bench::new();
        let first = bench
            .ops("codex")
            .put(offer(b"same", Some("first")))
            .unwrap();
        assert!(first.first_source_app.is_none());
        let second = bench
            .ops("claude-code")
            .put(offer(b"same", Some("second")))
            .unwrap();
        assert!(second.deduplicated);
        assert_eq!(second.item.id, first.item.id);
        assert_eq!(second.item.title.as_deref(), Some("second"));
        assert_eq!(
            second.item.source_bundle_id.as_deref(),
            Some("agent.claude-code")
        );
        assert_eq!(second.first_source_app.as_deref(), Some("Agent · codex"));
    }

    #[test]
    fn a_short_id_finds_its_clip_and_a_shared_one_is_an_error() {
        let mut bench = Bench::new();
        let mut ops = bench.ops("codex");
        // The clock stands still, so both IDs start with the same millisecond.
        let one = ops.put(offer(b"one", None)).unwrap().item;
        assert_eq!(one.short_id.len(), SHORT_ID_DIGITS);
        assert_eq!(ops.describe(&one.short_id).unwrap().id, one.id);
        let two = ops.put(offer(b"two", None)).unwrap().item;
        assert_eq!(two.short_id, two.id);

        let clash = ops.describe(&one.short_id).unwrap_err();
        assert_eq!(clash.exit_code(), 2);
        assert!(clash.message.contains(&one.id) && clash.message.contains(&two.id));
        assert_eq!(ops.describe("ffffffff").unwrap_err().exit_code(), 3);
        assert_eq!(ops.describe("hello").unwrap_err().exit_code(), 2);
        assert_eq!(ops.describe(&one.id[..4]).unwrap_err().exit_code(), 2);

        ops.delete(&two.id, true).unwrap();
        assert_eq!(ops.describe(&one.short_id).unwrap().id, one.id);
    }

    #[test]
    fn repeating_a_delete_never_takes_another_clip() {
        let mut bench = Bench::new();
        let mut ops = bench.ops("codex");
        let unwanted = ops.put(offer(b"unwanted", None)).unwrap().item;
        // The clock stands still, so this one starts with the same millisecond.
        let twin = ops.put(offer(b"twin", None)).unwrap().item;
        for at_once in [false, false, true, true] {
            assert_eq!(ops.delete(&unwanted.id, at_once).unwrap().0, unwanted.id);
            // Once meant the other one too, so it must not come to mean only this one.
            let short = ops.delete(&unwanted.short_id, at_once);
            assert_eq!(short.unwrap_err().exit_code(), 2);
            assert_eq!(ops.describe(&twin.id).unwrap().short_id, twin.id);
        }

        let mut ops = bench.ops("codex");
        let next = ops.put(offer(b"copied a second later", None)).unwrap().item;
        // Every clip of the last few minutes starts like this.
        assert_eq!(ops.delete(&next.id[..8], true).unwrap_err().exit_code(), 2);
        ops.delete(&next.short_id, false).unwrap();
        assert_eq!(ops.delete(&next.short_id, false).unwrap().0, next.id);
        assert!(ops.describe(&twin.id).is_ok());
        let nobody = ItemId::from_unix_ms(1, [1; 10]).to_string();
        assert_eq!(ops.delete(&nobody, true).unwrap_err().exit_code(), 3);
    }

    #[test]
    fn a_person_can_erase_what_an_agent_deleted() {
        let mut bench = Bench::new();
        let mut ops = bench.ops("codex");
        let id = ops.put(offer(b"hunter2", None)).unwrap().item.id;
        ops.delete(&id, false).unwrap();
        let stored = |ops: &ShelfOps<'_>| ops.store.get_item(id.parse().unwrap()).unwrap();
        assert!(stored(&ops).is_some());
        ops.delete(&id, true).unwrap();
        assert!(stored(&ops).is_none());
    }

    #[test]
    fn several_copied_files_go_back_as_several_items() {
        let mut bench = Bench::new();
        let files = ["a", "b", "c"].map(|name| {
            vec![RawRepresentation {
                uti: "public.file-url".to_owned(),
                bytes: format!("file:///tmp/{name}.txt").into_bytes(),
            }]
        });
        let item = bench.capture_items(&files, &IngestOptions::default());
        let mut ops = bench.ops("codex");
        let seen = CountItems::default();
        ops.clipboard = &seen;
        ops.copy(&item.id.to_string(), false).unwrap();
        assert_eq!(seen.0.get(), 3);
    }

    #[derive(Default)]
    struct CountItems(std::cell::Cell<usize>);

    impl ClipboardBackend for CountItems {
        fn change_count(&self) -> Result<i64, PlatformError> {
            Ok(1)
        }
        fn read_snapshot(&self) -> Result<ClipboardSnapshot, PlatformError> {
            Err(PlatformError::Unavailable("write only".into()))
        }
        fn write_representations(
            &self,
            _: &[ClipboardRepresentation],
            _: bool,
        ) -> Result<i64, PlatformError> {
            self.0.set(1);
            Ok(1)
        }
        fn write_items(
            &self,
            items: &[Vec<ClipboardRepresentation>],
            _: bool,
        ) -> Result<i64, PlatformError> {
            self.0.set(items.len());
            Ok(1)
        }
    }

    #[test]
    fn content_that_is_not_here_is_never_replaced_by_its_label() {
        let mut bench = Bench::new();
        let mut ops = bench.ops("codex");
        let put = ops.put(offer(&png(), None)).unwrap();
        assert_eq!(put.item.preview_text, "PNG · 320×240");
        let id = put.item.id;

        let got = ops.get(&id, None).unwrap();
        assert_eq!(std::fs::read(got.path.unwrap()).unwrap(), png());
        assert!(got.text.is_none());
        assert_eq!(ops.read(&id, Some("text/html")).unwrap_err().exit_code(), 3);
        assert_eq!(ops.copy(&id, true).unwrap_err().exit_code(), 3);

        let hash = shelf_core::hash_bytes(&png());
        ops.store.drop_stored_blob_for_test(hash).unwrap();
        for err in [
            ops.get(&id, None).unwrap_err(),
            ops.copy(&id, false).unwrap_err(),
        ] {
            assert_eq!(err.exit_code(), 3);
            assert!(err.message.contains(&format!("`shelf sync fetch {id}`")));
        }
        assert_eq!(bench.fake.change_count().unwrap(), 1);
    }

    /// Two clips can hold the same bytes, and one of them may be hidden from agents.
    #[test]
    fn a_clip_is_never_read_through_another_one_with_the_same_content() {
        let (mut far, mut bench) = (Bench::new(), Bench::new());
        let private = IngestOptions {
            force_local_only: true,
            ..Default::default()
        };
        bench.capture("same words", &private);
        far.clock.advance(1);
        let item = far.capture("same words", &IngestOptions::default());
        let id = item.id.to_string();
        bench.receive(item, &[]);
        assert_not_here(&mut bench, &id, &[None, Some("text/plain")]);
        let plain = bench.ops("codex").copy(&id, true);
        assert_eq!(plain.unwrap_err().exit_code(), 3);
    }

    /// The path of a file copied on another device leads nowhere here, or to a different file.
    #[test]
    fn a_file_from_another_device_is_the_fetched_one_or_nothing() {
        let (url, name) = ("file:///home/ana/a%20report.txt", "a report.txt");
        let formats = [("public.file-url", url), ("public.utf8-plain-text", name)];
        let (mut far, mut bench) = (Bench::new(), Bench::new());
        let item = far.capture_item(&formats, &IngestOptions::default());
        let (id, short) = (item.id, item.id.to_string());
        bench.receive(item, &[url, name]);
        let address = Some("public.file-url");
        assert_not_here(&mut bench, &short, &[address]);
        let mut ops = bench.ops("codex");
        assert_eq!(ops.get(&short, None).unwrap_err().exit_code(), 3);
        let landed = bench.fetch_file(id, b"the report");

        bench.ops("codex").copy(&short, false).unwrap();
        let pasted = bench.pasted();
        assert_eq!(pasted[0].0, "public.file-url");
        let there = landed.to_string_lossy().replace(' ', "%20");
        assert_eq!(pasted[0].1, format!("file://{there}"));
        let mut ops = bench.ops("codex");
        let got = ops.get(&short, None).unwrap().text;
        assert_eq!(got.as_deref(), landed.to_str());
        assert_eq!(
            ops.read(&short, address).unwrap().bytes,
            pasted[0].1.as_bytes()
        );
    }

    /// Files (Nautilus) offers the path as text beside the address, Finder the name, and some apps
    /// offer no text at all.
    #[test]
    fn the_text_of_a_file_from_another_device_is_where_it_is_here() {
        let url = ("public.file-url", "file:///home/ana/a%20report.txt");
        let path = ("public.utf8-plain-text", "/home/ana/a report.txt");
        let name = ("public.utf8-plain-text", "a report.txt");
        for formats in [&[url, path][..], &[url, name], &[url]] {
            let (mut far, mut bench) = (Bench::new(), Bench::new());
            let item = far.capture_item(formats, &IngestOptions::default());
            let (id, short) = (item.id, item.id.to_string());
            let content: Vec<&str> = formats.iter().map(|(_, bytes)| *bytes).collect();
            bench.receive(item, &content);
            let text = (formats.len() > 1).then_some("text/plain");
            assert_not_here(&mut bench, &short, &[None, text]);
            let plain = bench.ops("codex").copy(&short, true);
            assert_eq!(plain.unwrap_err().exit_code(), 3);

            let landed = bench.fetch_file(id, b"the report");
            let landed = landed.to_str().unwrap();
            let mut ops = bench.ops("codex");
            ops.copy(&short, true).unwrap();
            if text.is_some() {
                assert_eq!(ops.read(&short, text).unwrap().bytes, landed.as_bytes());
                assert_eq!(ops.read(&short, None).unwrap().bytes, landed.as_bytes());
                assert_eq!(ops.get(&short, text).unwrap().text.as_deref(), Some(landed));
            }
            let plain = ("public.utf8-plain-text".to_owned(), landed.to_owned());
            assert_eq!(bench.pasted()[0], plain);
        }
    }

    #[test]
    fn a_clip_of_very_many_files_is_read_whole() {
        let mut bench = Bench::new();
        let names: Vec<String> = (0..450)
            .map(|i| format!("{}-{i:05}.jpeg", "holiday-picture".repeat(6)))
            .collect();
        let items: Vec<Vec<RawRepresentation>> = names
            .iter()
            .map(|name| {
                let rep = |uti: &str, text: String| RawRepresentation {
                    uti: uti.to_owned(),
                    bytes: text.into_bytes(),
                };
                vec![
                    rep("public.file-url", format!("file:///home/ana/{name}")),
                    rep("public.utf8-plain-text", name.clone()),
                ]
            })
            .collect();
        let item = bench.capture_items(&items, &IngestOptions::default());
        let got = bench.ops("codex").get(&item.id.to_string(), None).unwrap();
        assert!(got.truncated);
        let all = std::fs::read_to_string(got.path.unwrap()).unwrap();
        let paths: Vec<String> = names.iter().map(|n| format!("/home/ana/{n}")).collect();
        assert_eq!(all.lines().collect::<Vec<_>>(), paths);
        assert_eq!(got.byte_size, all.len());
        assert_eq!(
            (&*got.uti, &*got.mime),
            ("public.utf8-plain-text", "text/plain")
        );
    }

    #[test]
    fn exports_go_when_the_clip_is_erased_or_a_day_has_passed() {
        let mut bench = Bench::new();
        let mut ops = bench.ops("codex");
        let first = ops.put(offer(&png(), None)).unwrap().item.id;
        let second = ops.put(offer(b"%PDF-1.7", None)).unwrap().item.id;
        let first_file = ops.get(&first, None).unwrap().path.unwrap();
        let second_file = ops.get(&second, None).unwrap().path.unwrap();
        ops.delete(&first, false).unwrap();
        assert!(!first_file.exists() && second_file.exists());

        bench.clock.advance(23 * 3_600_000);
        let ops = bench.ops("codex");
        files::sweep_exports(ops.store, &ops.data_dir, ops.clock.now_unix_ms());
        assert!(second_file.exists());
        bench.clock.advance(2 * 3_600_000);
        let ops = bench.ops("codex");
        files::sweep_exports(ops.store, &ops.data_dir, ops.clock.now_unix_ms());
        assert!(!second_file.exists());
    }

    #[test]
    fn long_text_comes_back_short_with_the_rest_in_a_file() {
        let mut bench = Bench::new();
        let mut ops = bench.ops("codex");
        let long = "é".repeat(40_000);
        let id = ops.put(offer(long.as_bytes(), None)).unwrap().item.id;
        let got = ops.get(&id, None).unwrap();
        assert!(got.truncated && got.spilled && got.text.unwrap().len() <= SPILL_PREVIEW_BYTES);
        assert_eq!(std::fs::read(got.path.unwrap()).unwrap(), long.as_bytes());
        assert_eq!(ops.read(&id, None).unwrap().bytes, long.as_bytes());
    }

    #[test]
    fn capture_keeps_user_copies_and_skips_shelf_and_secrets() {
        let mut bench = Bench::new();
        bench
            .ops("codex")
            .put(Offer {
                copy: true,
                ..offer(b"from shelf", None)
            })
            .unwrap();
        assert!(bench.ops("codex").capture_live().unwrap().is_none());

        let text = |bytes: &[u8]| ClipboardRepresentation {
            uti: "public.utf8-plain-text".into(),
            bytes: bytes.to_vec(),
        };
        let app = |bundle_id: &str| {
            Some(ActiveAppInfo {
                bundle_id: bundle_id.into(),
                name: "Some App".into(),
                pid: 99,
                icon_png: None,
            })
        };
        bench.fake.simulate_user_copy(
            vec![text(b"https://example.com/docs")],
            app("com.apple.Safari"),
        );
        let latest = bench.ops("codex").latest(None, true).unwrap();
        assert_eq!(latest.kind, ContentKind::Link);
        assert_eq!(latest.source_app.as_deref(), Some("Some App"));

        let concealed = ClipboardRepresentation {
            uti: "org.nspasteboard.ConcealedType".into(),
            bytes: Vec::new(),
        };
        bench
            .fake
            .simulate_user_copy(vec![text(b"hunter2"), concealed], app("com.example.vault"));
        assert!(bench.ops("codex").capture_live().unwrap().is_none());
    }

    #[test]
    fn local_only_clips_and_closed_policies_stay_closed() {
        let mut bench = Bench::new();
        bench.capture("readable older item", &IngestOptions::default());
        bench.capture(
            "newer private item",
            &IngestOptions {
                force_local_only: true,
                ..Default::default()
            },
        );
        let mut ops = bench.ops("reviewer");
        assert_eq!(
            ops.latest(None, false).unwrap().preview_text,
            "readable older item"
        );
        let list = ops
            .search(&ParsedQuery::default(), 10, 0, AgentAction::List)
            .unwrap();
        assert_eq!(list.count, 1);

        let closed = AgentPolicy {
            allow_read: false,
            allow_put: false,
            allow_live_clipboard_write: false,
            ..AgentPolicy::default()
        };
        ops.store.save_agent_policy(&closed).unwrap();
        for err in [
            ops.latest(None, false).unwrap_err(),
            ops.read("latest", None).unwrap_err(),
            ops.put(offer(b"x", None)).unwrap_err(),
            ops.copy("latest", false).unwrap_err(),
            ops.delete("latest", true).unwrap_err(),
        ] {
            assert_eq!(err.exit_code(), 4);
        }
    }

    #[test]
    fn audit_and_details_print_ids_and_hashes_as_text() {
        let mut bench = Bench::new();
        let mut ops = bench.ops("codex");
        let image = image_with_thumb();
        let put = ops.put(offer(&image, None)).unwrap();
        assert_eq!(put.item.details["thumb_hash"].as_str().unwrap().len(), 64);
        assert_eq!(ops.audit(5).unwrap()[0].item_id, Some(put.item.id));

        // The log says that someone searched and how it went, never what for.
        let query = ParsedQuery::parse("zebrafinch -dull");
        ops.search(&query, 5, 0, AgentAction::Search).unwrap();
        let row = &ops.audit(5).unwrap()[0];
        assert_eq!(row.action, "search");
        assert_eq!(row.detail.as_deref(), Some("0 results"));
    }

    /// A real one-pixel PNG, so a thumbnail is made.
    fn image_with_thumb() -> Vec<u8> {
        use base64::Engine;
        base64::engine::general_purpose::STANDARD
            .decode("iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNkYPhfDwAChwGA60e6kgAAAABJRU5ErkJggg==")
            .unwrap()
    }
}
