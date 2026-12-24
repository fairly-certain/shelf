//! Core testable command handlers shared by the `shelf` CLI and `shelf mcp serve` stdio MCP server.

use std::path::{Path, PathBuf};
use std::str::FromStr;

use serde::{Deserialize, Serialize};
use shelf_core::{
    AgentAction, AgentAuditEntry, AgentPolicy, Clock, ParsedQuery, PrivacyPolicy, WireErrorCode,
    agent_source_app, classify::truncate_utf8,
};
use shelf_platform::{
    ClipboardBackend, ClipboardRepresentation, MAX_REPRESENTATION_BYTES, PasteInjectorBackend,
    SHELF_INTERNAL_UTI,
};
use shelf_protocol::{ClipItem, ContentKind, DeviceId, ItemDetails, ItemId};
use shelf_store::{
    IngestOptions, IngestOutcome, IngestSourceApp, RawRepresentation, ShelfStore, StoreStats,
    durable::write_atomic, ingest_clipboard_items,
};

use crate::ipc::{ShelfNotifyEvent, notify_listener};

/// Structured wire error returned by every CLI `--json` and MCP tool handler.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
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

impl std::fmt::Display for CmdError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "[{}] {}", self.code.as_str(), self.message)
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

/// Compact, token-safe summary of a [`ClipItem`] returned by `list`, `search`, and `latest`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ItemSummary {
    pub id: String,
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
    pub is_saved: bool,
    pub details: ItemDetails,
    pub representations: Vec<RepSummary>,
}

/// Compact representation descriptor inside [`ItemSummary`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RepSummary {
    pub uti: String,
    pub mime: String,
    pub byte_size: u64,
}

impl ItemSummary {
    /// Builds a bounded summary from a persisted [`ClipItem`].
    #[must_use]
    pub fn from_item(item: &ClipItem) -> Self {
        Self {
            id: item.id.to_string(),
            kind: item.kind,
            created_at_ms: item.created_at_ms,
            updated_at_ms: item.updated_at_ms,
            title: item.title.clone(),
            preview_text: item.preview_text.clone(),
            source_app: item.source_app.as_ref().map(|a| a.name.clone()),
            source_bundle_id: item.source_app.as_ref().map(|a| a.bundle_id.clone()),
            is_saved: item.is_saved,
            details: item.details.clone(),
            representations: item
                .representations
                .iter()
                .map(|r| RepSummary {
                    uti: r.uti.clone(),
                    mime: r.mime.clone(),
                    byte_size: r.byte_size,
                })
                .collect(),
        }
    }
}

/// Result of `shelf list` / `shelf search`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ListResult {
    pub total_active: u64,
    pub count: usize,
    pub items: Vec<ItemSummary>,
}

/// Result of `shelf get`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GetResult {
    pub item: ItemSummary,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub uti: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mime: Option<String>,
    pub byte_size: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    pub truncated: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub out_path: Option<String>,
}

/// Result of `shelf put`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PutResult {
    pub item: ItemSummary,
    pub deduplicated: bool,
    pub copied_to_clipboard: bool,
    pub listener_notified: bool,
}

/// Result of `shelf copy`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CopyResult {
    pub item_id: String,
    pub plain_only: bool,
    pub representations_written: usize,
    pub change_count: i64,
}

/// Result of `shelf status`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StatusResult {
    pub data_dir: String,
    pub stats: StoreStats,
    pub accessibility_granted: bool,
    pub clipboard_change_count: Option<i64>,
    pub agent_policy: AgentPolicy,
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
                drop(self.store.record_agent_audit(
                    &self.agent_name,
                    AgentAction::CaptureLive,
                    Some(item.id),
                    None,
                    self.clock,
                ));
                let _ = notify_listener(
                    &self.data_dir,
                    &ShelfNotifyEvent::ItemStored {
                        item_id: item.id,
                        copied_live: false,
                    },
                );
                Ok(Some(ItemSummary::from_item(&item)))
            }
            IngestOutcome::Empty
            | IngestOutcome::Unreadable { .. }
            | IngestOutcome::SkippedByPrivacy => Ok(None),
        }
    }

    /// Returns the newest item matching optional `kind` (optionally capturing live OS clipboard
    /// first when `live` is `true`).
    pub fn latest(
        &mut self,
        kind: Option<ContentKind>,
        live: bool,
    ) -> Result<ItemSummary, CmdError> {
        let policy = self.store.load_agent_policy()?;
        if !policy.allow_read {
            return Err(CmdError::new(
                WireErrorCode::PolicyDenied,
                "agent read access is disabled by policy",
            ));
        }
        if live {
            let _ = self.capture_live()?;
        }
        let Some(item) = self.store.latest_item(kind, Some(&policy))? else {
            return Err(CmdError::new(
                WireErrorCode::NotFound,
                "no matching clipboard items found",
            ));
        };
        drop(self.store.record_agent_audit(
            &self.agent_name,
            AgentAction::ReadLatest,
            Some(item.id),
            kind.map(ContentKind::as_str),
            self.clock,
        ));
        Ok(ItemSummary::from_item(&item))
    }

    /// Lists or searches items using [`ParsedQuery`] under [`AgentPolicy`].
    pub fn search(
        &mut self,
        query: &ParsedQuery,
        limit: usize,
        offset: usize,
        audit_action: AgentAction,
        raw_query_detail: Option<&str>,
    ) -> Result<ListResult, CmdError> {
        let policy = self.store.load_agent_policy()?;
        if !policy.allow_read {
            return Err(CmdError::new(
                WireErrorCode::PolicyDenied,
                "agent read access is disabled by policy",
            ));
        }
        let capped = limit.clamp(1, 200);
        let page = self
            .store
            .search_for_agent(query, &policy, capped, offset)?;
        drop(self.store.record_agent_audit(
            &self.agent_name,
            audit_action,
            None,
            raw_query_detail,
            self.clock,
        ));
        let items: Vec<ItemSummary> = page.items.iter().map(ItemSummary::from_item).collect();
        Ok(ListResult {
            total_active: self.store.count_items(Some(&policy))?,
            count: items.len(),
            items,
        })
    }

    /// Fetches full text or exports a binary representation to `out_path` for `target` (`"latest"`
    /// or UUID string).
    pub fn get(
        &mut self,
        target: &str,
        uti: Option<&str>,
        out_path: Option<&Path>,
        meta_only: bool,
        max_inline_override: Option<usize>,
    ) -> Result<GetResult, CmdError> {
        let policy = self.store.load_agent_policy()?;
        if !policy.allow_read {
            return Err(CmdError::new(
                WireErrorCode::PolicyDenied,
                "agent read access is disabled by policy",
            ));
        }
        let item = self.resolve_item(target, &policy)?;
        drop(self.store.record_agent_audit(
            &self.agent_name,
            AgentAction::Get,
            Some(item.id),
            out_path.and_then(|p| p.to_str()),
            self.clock,
        ));

        let summary = ItemSummary::from_item(&item);
        if meta_only {
            return Ok(GetResult {
                item: summary,
                uti: None,
                mime: None,
                byte_size: 0,
                text: None,
                truncated: false,
                out_path: None,
            });
        }

        let selected_rep = select_representation(&item, uti, out_path.is_some());
        let Some(rep) = selected_rep else {
            if let Some(requested) = uti {
                return Err(CmdError::new(
                    WireErrorCode::NotFound,
                    format!("representation {requested} not found on item {}", item.id),
                ));
            }
            // Fall back to `preview_text` when an item has no stored blob representations.
            let inline_cap = max_inline_override.unwrap_or(policy.max_inline_bytes);
            let truncated = item.preview_text.len() > inline_cap;
            return Ok(GetResult {
                item: summary,
                uti: Some("public.utf8-plain-text".to_owned()),
                mime: Some("text/plain".to_owned()),
                byte_size: u64::try_from(item.preview_text.len()).unwrap_or(u64::MAX),
                text: Some(truncate_utf8(&item.preview_text, inline_cap)),
                truncated,
                out_path: None,
            });
        };

        // Reject binary payloads BEFORE loading/decompressing from BlobStore when no `out_path`
        // was supplied, avoiding up to 64 MiB allocations just to return `SHELF_BLOB_TOO_LARGE`.
        if out_path.is_none() && !is_textual_mime(&rep.mime) {
            return Err(CmdError::new(
                WireErrorCode::BlobTooLarge,
                format!(
                    "binary representation ({}, {} bytes); pass --out / out_path to materialise to a file",
                    rep.mime, rep.byte_size
                ),
            ));
        }

        let Some(bytes) = self.store.blobs().get_blob(rep.blob_hash)? else {
            return Err(CmdError::new(
                WireErrorCode::NotFound,
                format!(
                    "blob {} not present locally (run `shelf sync fetch {}` if synced lazily from a peer)",
                    rep.blob_hash,
                    rep.blob_hash.to_hex()
                ),
            ));
        };

        if let Some(dest) = out_path {
            write_atomic(dest, &bytes).map_err(|e| {
                CmdError::new(
                    WireErrorCode::Internal,
                    format!("failed to write {}: {e}", dest.display()),
                )
            })?;
            return Ok(GetResult {
                item: summary,
                uti: Some(rep.uti.clone()),
                mime: Some(rep.mime.clone()),
                byte_size: u64::try_from(bytes.len()).unwrap_or(u64::MAX),
                text: None,
                truncated: false,
                out_path: Some(dest.to_string_lossy().into_owned()),
            });
        }

        let decoded = shelf_store::ingest::decode_text(&rep.uti, &bytes);
        let inline_cap = max_inline_override.unwrap_or(policy.max_inline_bytes);
        let truncated = decoded.len() > inline_cap;
        let text = truncate_utf8(&decoded, inline_cap);
        Ok(GetResult {
            item: summary,
            uti: Some(rep.uti.clone()),
            mime: Some(rep.mime.clone()),
            byte_size: u64::try_from(bytes.len()).unwrap_or(u64::MAX),
            text: Some(text),
            truncated,
            out_path: None,
        })
    }

    /// Adds text or a file payload onto Shelf (and optionally the live OS pasteboard when
    /// `copy_live` is `true`), tagged with agent provenance (`agent.<name>`).
    #[allow(clippy::too_many_arguments)]
    pub fn put(
        &mut self,
        text: Option<&str>,
        file_path: Option<&Path>,
        copy_live: bool,
        save: bool,
        title: Option<String>,
        uti_override: Option<&str>,
    ) -> Result<PutResult, CmdError> {
        let policy = self.store.load_agent_policy()?;
        if !policy.allow_put {
            return Err(CmdError::new(
                WireErrorCode::PolicyDenied,
                "agent put access is disabled by policy",
            ));
        }
        if copy_live && !policy.allow_live_clipboard_write {
            return Err(CmdError::new(
                WireErrorCode::PolicyDenied,
                "agent live clipboard writes are disabled by policy",
            ));
        }

        let rep = if let Some(path) = file_path {
            let meta = std::fs::metadata(path).map_err(|e| {
                CmdError::new(
                    WireErrorCode::InvalidArgument,
                    format!("cannot inspect {}: {e}", path.display()),
                )
            })?;
            if !meta.is_file() {
                return Err(CmdError::new(
                    WireErrorCode::InvalidArgument,
                    format!("{} is not a regular file", path.display()),
                ));
            }
            if meta.len() > u64::try_from(MAX_REPRESENTATION_BYTES).unwrap_or(u64::MAX) {
                return Err(CmdError::new(
                    WireErrorCode::BlobTooLarge,
                    format!(
                        "{} exceeds {} byte limit",
                        path.display(),
                        MAX_REPRESENTATION_BYTES
                    ),
                ));
            }
            let bytes = std::fs::read(path).map_err(|e| {
                CmdError::new(
                    WireErrorCode::InvalidArgument,
                    format!("cannot read {}: {e}", path.display()),
                )
            })?;
            let uti = uti_override
                .map(ToOwned::to_owned)
                .unwrap_or_else(|| infer_uti_from_path(path, &bytes));
            RawRepresentation { uti, bytes }
        } else if let Some(s) = text {
            if s.is_empty() {
                return Err(CmdError::new(
                    WireErrorCode::InvalidArgument,
                    "input text must not be empty",
                ));
            }
            RawRepresentation {
                uti: uti_override.unwrap_or("public.utf8-plain-text").to_owned(),
                bytes: s.as_bytes().to_vec(),
            }
        } else {
            return Err(CmdError::new(
                WireErrorCode::InvalidArgument,
                "provide text (stdin/--text) or --file <path>",
            ));
        };

        let provenance = agent_source_app(&self.agent_name);
        let source = IngestSourceApp {
            bundle_id: provenance.bundle_id,
            name: provenance.name,
            accent_argb: provenance.accent_argb,
            icon_png: None,
        };
        let pb_items = vec![vec![rep.clone()]];
        let outcome = ingest_clipboard_items(
            self.store,
            &pb_items,
            Some(&source),
            &PrivacyPolicy::default(),
            &self.device_id,
            self.clock,
            &IngestOptions {
                title_override: title,
                mark_saved: save,
                force_local_only: false,
                bypass_privacy_policy: true,
            },
        )?;

        let IngestOutcome::Stored {
            item, deduplicated, ..
        } = outcome
        else {
            return Err(CmdError::new(
                WireErrorCode::InvalidArgument,
                "payload could not be stored",
            ));
        };

        if copy_live {
            let live_rep = ClipboardRepresentation {
                uti: rep.uti,
                bytes: rep.bytes,
            };
            let _ = self.clipboard.write_representations(&[live_rep], true)?;
        }

        drop(self.store.record_agent_audit(
            &self.agent_name,
            AgentAction::Put,
            Some(item.id),
            Some(if copy_live { "copy=true" } else { "copy=false" }),
            self.clock,
        ));
        let notified = notify_listener(
            &self.data_dir,
            &ShelfNotifyEvent::ItemStored {
                item_id: item.id,
                copied_live: copy_live,
            },
        );

        Ok(PutResult {
            item: ItemSummary::from_item(&item),
            deduplicated,
            copied_to_clipboard: copy_live,
            listener_notified: notified,
        })
    }

    /// Promotes an existing Shelf item (`"latest"` or UUID) onto the live OS pasteboard with
    /// [`SHELF_INTERNAL_UTI`] so the watcher does not duplicate it.
    pub fn copy(&mut self, target: &str, plain_only: bool) -> Result<CopyResult, CmdError> {
        let policy = self.store.load_agent_policy()?;
        if !policy.allow_read || !policy.allow_live_clipboard_write {
            return Err(CmdError::new(
                WireErrorCode::PolicyDenied,
                "agent clipboard copy is disabled by policy",
            ));
        }
        let item = self.resolve_item(target, &policy)?;

        let mut reps_to_write = Vec::new();
        if plain_only {
            let text_bytes = if let Some(text_rep) = item
                .representations
                .iter()
                .find(|r| r.uti == "public.utf8-plain-text" || r.mime == "text/plain")
                && let Some(bytes) = self.store.blobs().get_blob(text_rep.blob_hash)?
            {
                bytes
            } else {
                item.preview_text.as_bytes().to_vec()
            };
            reps_to_write.push(ClipboardRepresentation {
                uti: "public.utf8-plain-text".to_owned(),
                bytes: text_bytes,
            });
        } else {
            for rep in &item.representations {
                if rep.uti == SHELF_INTERNAL_UTI {
                    continue;
                }
                if let Some(bytes) = self.store.blobs().get_blob(rep.blob_hash)? {
                    reps_to_write.push(ClipboardRepresentation {
                        uti: rep.uti.clone(),
                        bytes,
                    });
                }
            }
            if reps_to_write.is_empty() {
                reps_to_write.push(ClipboardRepresentation {
                    uti: "public.utf8-plain-text".to_owned(),
                    bytes: item.preview_text.as_bytes().to_vec(),
                });
            }
        }

        let written = reps_to_write.len();
        let change_count = self.clipboard.write_representations(&reps_to_write, true)?;
        drop(self.store.record_agent_audit(
            &self.agent_name,
            AgentAction::CopyToClipboard,
            Some(item.id),
            Some(if plain_only { "plain" } else { "rich" }),
            self.clock,
        ));
        let _ = notify_listener(
            &self.data_dir,
            &ShelfNotifyEvent::ClipboardCopied { item_id: item.id },
        );

        Ok(CopyResult {
            item_id: item.id.to_string(),
            plain_only,
            representations_written: written,
            change_count,
        })
    }

    /// Toggles the Saved / Starred flag on an item.
    pub fn set_saved(&mut self, target: &str, saved: bool) -> Result<ItemSummary, CmdError> {
        let policy = self.store.load_agent_policy()?;
        if !policy.allow_put {
            return Err(CmdError::new(
                WireErrorCode::PolicyDenied,
                "agent write access is disabled by policy",
            ));
        }
        let item = self.resolve_item(target, &policy)?;
        let _ = self.store.set_saved(item.id, saved, self.clock)?;
        drop(self.store.record_agent_audit(
            &self.agent_name,
            AgentAction::Save,
            Some(item.id),
            Some(if saved { "saved=true" } else { "saved=false" }),
            self.clock,
        ));
        let _ = notify_listener(
            &self.data_dir,
            &ShelfNotifyEvent::ItemSaved {
                item_id: item.id,
                is_saved: saved,
            },
        );
        let updated = self.store.get_item(item.id)?.unwrap_or(item);
        Ok(ItemSummary::from_item(&updated))
    }

    /// Tombstones (soft-deletes) an item.
    pub fn delete(&mut self, target: &str) -> Result<String, CmdError> {
        let policy = self.store.load_agent_policy()?;
        if !policy.allow_put {
            return Err(CmdError::new(
                WireErrorCode::PolicyDenied,
                "agent delete access is disabled by policy",
            ));
        }
        let item = self.resolve_item(target, &policy)?;
        let _ = self.store.erase_item(item.id, self.clock)?;
        drop(self.store.record_agent_audit(
            &self.agent_name,
            AgentAction::Delete,
            Some(item.id),
            None,
            self.clock,
        ));
        let _ = notify_listener(
            &self.data_dir,
            &ShelfNotifyEvent::ItemDeleted { item_id: item.id },
        );
        Ok(item.id.to_string())
    }

    /// Returns store health, Accessibility status, live clipboard generation, and active policy.
    pub fn status(&self) -> Result<StatusResult, CmdError> {
        Ok(StatusResult {
            data_dir: self.data_dir.to_string_lossy().into_owned(),
            stats: self.store.stats()?,
            accessibility_granted: self.injector.has_accessibility_permission(),
            clipboard_change_count: self.clipboard.change_count().ok(),
            agent_policy: self.store.load_agent_policy()?,
        })
    }

    /// Reads recent `agent_audit` records.
    pub fn audit(&self, limit: usize) -> Result<Vec<AgentAuditEntry>, CmdError> {
        Ok(self.store.recent_agent_audit(limit.clamp(1, 500))?)
    }

    fn resolve_item(&self, target: &str, policy: &AgentPolicy) -> Result<ClipItem, CmdError> {
        let trimmed = target.trim();
        if trimmed.eq_ignore_ascii_case("latest") {
            return self
                .store
                .latest_item(None, Some(policy))?
                .ok_or_else(|| CmdError::new(WireErrorCode::NotFound, "shelf is empty"));
        }
        let id = ItemId::from_str(trimmed).map_err(|_| {
            CmdError::new(
                WireErrorCode::InvalidArgument,
                format!("invalid item id (expected UUID or 'latest'): {trimmed}"),
            )
        })?;
        let Some(item) = self.store.get_item(id)? else {
            return Err(CmdError::new(
                WireErrorCode::NotFound,
                format!("item {id} not found"),
            ));
        };
        if item.deleted_at_ms.is_some() {
            return Err(CmdError::new(
                WireErrorCode::NotFound,
                format!("item {id} was deleted"),
            ));
        }
        if !policy.can_read_item(
            item.is_local_only,
            item.source_app.as_ref().map(|a| a.bundle_id.as_str()),
        ) {
            return Err(CmdError::new(
                WireErrorCode::PolicyDenied,
                "item is hidden from agent access by privacy policy",
            ));
        }
        Ok(item)
    }
}

fn select_representation<'a>(
    item: &'a ClipItem,
    requested_uti: Option<&str>,
    allow_binary_first: bool,
) -> Option<&'a shelf_protocol::RepresentationMeta> {
    if let Some(uti) = requested_uti {
        return item.representations.iter().find(|r| r.uti == uti);
    }
    if allow_binary_first && item.kind == ContentKind::Image {
        for preferred in [
            "public.png",
            "public.jpeg",
            "org.webmproject.webp",
            "public.webp",
            "com.compuserve.gif",
            "public.tiff",
            "public.svg-image",
        ] {
            if let Some(rep) = item.representations.iter().find(|r| r.uti == preferred) {
                return Some(rep);
            }
        }
    }
    for preferred in [
        "public.utf8-plain-text",
        "public.plain-text",
        "public.text",
        "public.url",
        "public.file-url",
        "public.html",
    ] {
        if let Some(rep) = item.representations.iter().find(|r| r.uti == preferred) {
            return Some(rep);
        }
    }
    item.representations.first()
}

fn is_textual_mime(mime: &str) -> bool {
    mime.starts_with("text/")
        || mime == "application/json"
        || mime == "image/svg+xml"
        || mime == "application/xml"
}

fn infer_uti_from_path(path: &Path, bytes: &[u8]) -> String {
    match path
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase)
        .as_deref()
    {
        Some("png") => "public.png".into(),
        Some("jpg" | "jpeg") => "public.jpeg".into(),
        Some("webp") => "public.webp".into(),
        Some("gif") => "com.compuserve.gif".into(),
        Some("tiff" | "tif") => "public.tiff".into(),
        Some("heic" | "heif") => "public.heic".into(),
        Some("svg") => "public.svg-image".into(),
        Some("html" | "htm") => "public.html".into(),
        Some("rtf") => "public.rtf".into(),
        _ => {
            if std::str::from_utf8(bytes).is_ok() {
                "public.utf8-plain-text".into()
            } else {
                "public.data".into()
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use shelf_core::FakeClock;
    use shelf_platform::{ActiveAppInfo, FakePlatform};
    use shelf_store::StoreConfig;

    #[test]
    fn put_copy_capture_get_and_policy_boundaries_work_end_to_end() {
        let dir = tempfile::tempdir().unwrap();
        let clock = FakeClock::new(1_766_586_000_000);
        let mut store = ShelfStore::open(
            &StoreConfig::new(dir.path().to_path_buf()),
            DeviceId::new("mac-test"),
        )
        .unwrap();
        let fake = FakePlatform::new();

        // 1. Agent puts code snippet AND promotes to live OS clipboard with internal marker.
        let put_res = {
            let mut ops = ShelfOps {
                store: &mut store,
                clipboard: &fake,
                injector: &fake,
                clock: &clock,
                data_dir: dir.path().to_path_buf(),
                device_id: DeviceId::new("mac-test"),
                agent_name: "claude-code".into(),
            };
            ops.put(
                Some("pub fn hello() -> i32 { 42 }"),
                None,
                true,
                true,
                None,
                None,
            )
            .unwrap()
        };
        assert_eq!(put_res.item.kind, ContentKind::Code);
        assert!(put_res.item.is_saved);
        assert!(put_res.copied_to_clipboard);
        assert_eq!(
            put_res.item.source_bundle_id.as_deref(),
            Some("agent.claude-code")
        );

        // 2. Live capture ignores our own internal marker write (zero loop!).
        {
            let mut ops = ShelfOps {
                store: &mut store,
                clipboard: &fake,
                injector: &fake,
                clock: &clock,
                data_dir: dir.path().to_path_buf(),
                device_id: DeviceId::new("mac-test"),
                agent_name: "watcher".into(),
            };
            assert!(ops.capture_live().unwrap().is_none());
        }

        // 3. Simulated user copy from Safari is captured live cleanly.
        clock.advance(2_000);
        fake.simulate_user_copy(
            vec![ClipboardRepresentation {
                uti: "public.utf8-plain-text".into(),
                bytes: b"https://fairlycertain.dev/docs".to_vec(),
            }],
            Some(ActiveAppInfo {
                bundle_id: "com.apple.Safari".into(),
                name: "Safari".into(),
                pid: 99,
                icon_png: None,
            }),
        );

        let latest = {
            let mut ops = ShelfOps {
                store: &mut store,
                clipboard: &fake,
                injector: &fake,
                clock: &clock,
                data_dir: dir.path().to_path_buf(),
                device_id: DeviceId::new("mac-test"),
                agent_name: "codex".into(),
            };
            ops.latest(None, true).unwrap()
        };
        assert_eq!(latest.kind, ContentKind::Link);
        assert_eq!(latest.source_app.as_deref(), Some("Safari"));

        // 4. Simulated password manager copy is silently skipped.
        clock.advance(2_000);
        fake.simulate_user_copy(
            vec![
                ClipboardRepresentation {
                    uti: "public.utf8-plain-text".into(),
                    bytes: b"top-secret-password".to_vec(),
                },
                ClipboardRepresentation {
                    uti: "org.nspasteboard.ConcealedType".into(),
                    bytes: Vec::new(),
                },
            ],
            Some(ActiveAppInfo {
                bundle_id: "com.apple.Passwords".into(),
                name: "Passwords".into(),
                pid: 100,
                icon_png: None,
            }),
        );
        {
            let mut ops = ShelfOps {
                store: &mut store,
                clipboard: &fake,
                injector: &fake,
                clock: &clock,
                data_dir: dir.path().to_path_buf(),
                device_id: DeviceId::new("mac-test"),
                agent_name: "codex".into(),
            };
            assert!(ops.capture_live().unwrap().is_none());
            let hits = ops
                .search(
                    &ParsedQuery::parse("top-secret-password"),
                    10,
                    0,
                    AgentAction::Search,
                    None,
                )
                .unwrap();
            assert!(hits.items.is_empty());
        }

        // 5. Audit log recorded operations cleanly.
        let audit = store.recent_agent_audit(20).unwrap();
        assert!(audit.len() >= 3);
    }

    #[test]
    fn binary_image_requires_out_path_and_materialises_cleanly() {
        let dir = tempfile::tempdir().unwrap();
        let clock = FakeClock::new(1_766_586_000_000);
        let mut store = ShelfStore::open(
            &StoreConfig::new(dir.path().to_path_buf()),
            DeviceId::new("mac-test"),
        )
        .unwrap();
        let fake = FakePlatform::new();

        let png_path = dir.path().join("sample.png");
        let mut png = vec![0u8; 24];
        png[..8].copy_from_slice(b"\x89PNG\r\n\x1a\n");
        png[16..20].copy_from_slice(&320u32.to_be_bytes());
        png[20..24].copy_from_slice(&240u32.to_be_bytes());
        write_atomic(&png_path, &png).unwrap();

        let put_res = {
            let mut ops = ShelfOps {
                store: &mut store,
                clipboard: &fake,
                injector: &fake,
                clock: &clock,
                data_dir: dir.path().to_path_buf(),
                device_id: DeviceId::new("mac-test"),
                agent_name: "vision-agent".into(),
            };
            ops.put(None, Some(&png_path), false, false, None, None)
                .unwrap()
        };
        assert_eq!(put_res.item.kind, ContentKind::Image);

        let out_file = dir.path().join("exported.png");
        let mut ops = ShelfOps {
            store: &mut store,
            clipboard: &fake,
            injector: &fake,
            clock: &clock,
            data_dir: dir.path().to_path_buf(),
            device_id: DeviceId::new("mac-test"),
            agent_name: "vision-agent".into(),
        };
        let err = ops
            .get(&put_res.item.id, None, None, false, None)
            .unwrap_err();
        assert_eq!(err.code, WireErrorCode::BlobTooLarge);

        let exported = ops
            .get(&put_res.item.id, None, Some(&out_file), false, None)
            .unwrap();
        assert_eq!(exported.byte_size, 24);
        assert_eq!(std::fs::read(&out_file).unwrap(), png);

        // Explicit missing UTI must return SHELF_NOT_FOUND rather than falling back to preview.
        let missing_uti = ops
            .get(&put_res.item.id, Some("public.rtf"), None, false, None)
            .unwrap_err();
        assert_eq!(missing_uti.code, WireErrorCode::NotFound);
    }

    #[test]
    fn agent_search_skips_newer_local_only_items_in_sql() {
        let dir = tempfile::tempdir().unwrap();
        let clock = FakeClock::new(1_766_586_000_000);
        let mut store = ShelfStore::open(
            &StoreConfig::new(dir.path().to_path_buf()),
            DeviceId::new("mac-test"),
        )
        .unwrap();
        let fake = FakePlatform::new();

        // Older readable item followed by a newer local-only item.
        let _ = ingest_clipboard_items(
            &mut store,
            &[vec![RawRepresentation {
                uti: "public.utf8-plain-text".into(),
                bytes: b"readable older item".to_vec(),
            }]],
            None,
            &PrivacyPolicy::default(),
            &DeviceId::new("mac-test"),
            &clock,
            &IngestOptions::default(),
        )
        .unwrap();
        clock.advance(5_000);
        let _ = ingest_clipboard_items(
            &mut store,
            &[vec![RawRepresentation {
                uti: "public.utf8-plain-text".into(),
                bytes: b"newer private item".to_vec(),
            }]],
            None,
            &PrivacyPolicy::default(),
            &DeviceId::new("mac-test"),
            &clock,
            &IngestOptions {
                force_local_only: true,
                ..Default::default()
            },
        )
        .unwrap();

        let mut ops = ShelfOps {
            store: &mut store,
            clipboard: &fake,
            injector: &fake,
            clock: &clock,
            data_dir: dir.path().to_path_buf(),
            device_id: DeviceId::new("mac-test"),
            agent_name: "reviewer".into(),
        };
        let latest = ops.latest(None, false).unwrap();
        assert_eq!(latest.preview_text, "readable older item");
        let list = ops
            .search(&ParsedQuery::default(), 10, 0, AgentAction::List, None)
            .unwrap();
        assert_eq!(list.total_active, 1);
        assert_eq!(list.count, 1);
    }
}
