//! Clipboard capture ingest, deferred write queue, paste-back loading, and preview helpers.

use std::collections::VecDeque;
use std::path::Path;
use std::sync::Arc;
use std::time::UNIX_EPOCH;

use shelf_cli::content::{NotReady, for_clipboard, plain_text_of};
use shelf_core::Page;
use shelf_platform::{
    ClipboardRepresentation, ClipboardSnapshot, MissingReason, WindowContext, resolve_git_context,
};
use shelf_protocol::{
    ClipEvent, ClipEventKind, ClipItem, ContentKind, ImageMeta, ItemDetails, ItemId, SourceContext,
};
use shelf_store::{
    IngestOptions, IngestOutcome, IngestSourceApp, RawRepresentation, SOURCE_URL_UTI, ShelfStore,
    StoreError, WallTime, copied_from, ingest_clipboard_items,
};

use crate::model::highlight_code;
use crate::notice::UNDO_WINDOW_MS;
use crate::theme::{format_when, in_a_sentence};

use super::{
    Content, Copied, ERASE_GRACE_MS, MAX_PREFETCH_BYTES, NotKept, RETRY_MS, Worker, WorkerCommand,
    WorkerEvent, Write,
};

/// Copies held while another program has the history. The person is told of any more.
const MAX_WAITING_COPIES: usize = 32;
/// Maximum decompressed text bytes read for quick preview.
const MAX_PREVIEW_TEXT_BYTES: usize = 64 * 1024;
/// Maximum raw image bytes read for quick preview. Larger ones show their thumbnail.
const MAX_PREVIEW_IMAGE_BYTES: u64 = 8 * 1024 * 1024;
/// Slack allowed between file mtime and `updated_at_ms` when reporting staleness.
const STALE_MTIME_SLACK_MS: u64 = 1_000;

impl Worker {
    pub(super) fn write(&mut self, write: Write) {
        self.unwritten.push_back(write);
        if self.write_at.is_none() {
            self.write_waiting();
        }
    }

    pub(super) fn write_waiting(&mut self) {
        let was_late = self.write_at.take().is_some();
        while let Some(write) = self.unwritten.pop_front() {
            match self.try_write(&write) {
                Ok(()) => {}
                // SQLite has already waited a few seconds.
                Err(StoreError::Busy) => {
                    self.unwritten.push_front(write);
                    self.write_at = Some(self.clock.now_unix_ms().saturating_add(RETRY_MS));
                    return;
                }
                Err(err) => self.out.send(match (write, err) {
                    (Write::Keep(_), StoreError::DiskFull) => {
                        WorkerEvent::NotKept(NotKept::DiskFull)
                    }
                    (Write::Keep(_), err) => WorkerEvent::NotKept(NotKept::Other(err.to_string())),
                    (_, err) => WorkerEvent::NotSaved(err.to_string()),
                }),
            }
        }
        if was_late {
            self.out.send(WorkerEvent::StoreMutated);
        }
    }

    fn try_write(&mut self, write: &Write) -> Result<(), StoreError> {
        let clock = Arc::clone(&self.clock);
        match write {
            Write::Keep(copied) => self.keep(copied)?,
            Write::Used(id) => {
                if self.store.mark_used(*id, clock.as_ref())? {
                    drop(self.store.record_event(&ClipEvent {
                        at_ms: clock.now_unix_ms(),
                        item_id: Some(*id),
                        kind: ClipEventKind::CopiedOut,
                        app_bundle_id: None,
                        app_name: None,
                        detail: None,
                    }));
                    if let Ok(Some(item)) = self.store.get_item(*id) {
                        let ctx = self.store.get_item_context(*id).ok().flatten();
                        self.upsert_mem_index(&item, ctx.as_ref());
                    }
                    self.sync_soon();
                }
            }
            Write::Star { id, saved } => {
                if self.store.set_saved(*id, *saved, clock.as_ref())? {
                    self.mem_index
                        .write()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .set_saved(*id, *saved);
                    self.sync_soon();
                } else {
                    self.out.send(WorkerEvent::Gone(*id));
                }
            }
            // A clip that is gone already is what the person wanted.
            Write::Hide(id) => {
                if self.store.hide_item(*id, clock.as_ref())? {
                    self.mem_index
                        .write()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .remove(*id);
                    let now = clock.now_unix_ms();
                    self.hidden_here.push((now, *id));
                    self.erase_at.push(now + UNDO_WINDOW_MS + ERASE_GRACE_MS);
                }
            }
            Write::Restore(id) => {
                // Nothing to do is fine for a clip that never went, but not for one that is gone.
                let restored = self.store.restore_item(*id)?;
                if restored {
                    if let Ok(Some(item)) = self.store.get_item(*id) {
                        let ctx = self.store.get_item_context(*id).ok().flatten();
                        self.upsert_mem_index(&item, ctx.as_ref());
                    }
                } else if self.store.get_item(*id)?.is_none() {
                    self.out.send(WorkerEvent::Gone(*id));
                }
            }
        }
        Ok(())
    }

    pub(super) fn ingest(&mut self, snap: ClipboardSnapshot) {
        if snap.is_internal || snap.is_concealed {
            return;
        }
        let app = snap.source_app.as_ref().map(|a| a.name.clone());
        // Formats that are normally empty are not worth a word. These three lose something.
        let lost = snap.missing.iter().find_map(|m| match m.reason {
            MissingReason::TooLarge { .. } => Some(NotKept::TooLarge),
            MissingReason::TimedOut => Some(NotKept::TooSlow { app: app.clone() }),
            MissingReason::Denied => Some(NotKept::Denied),
            MissingReason::NotProvided => None,
        });
        let mut items: Vec<Vec<RawRepresentation>> = snap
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
        // The store records an offered format without bytes as unreadable.
        for missing in snap.missing {
            if let Some(item) = items.get_mut(missing.item_index) {
                item.push(RawRepresentation {
                    uti: missing.uti,
                    bytes: Vec::new(),
                });
            }
        }
        // Preserve browser document_url from Accessibility context when pasteboard lacks source-url.
        if copied_from(&items).is_none()
            && let Some(url) = snap
                .window_context
                .as_ref()
                .and_then(|ctx| ctx.document_url.as_deref())
            && Page::parse(url).is_some()
            && let Some(first) = items.first_mut()
        {
            first.push(RawRepresentation {
                uti: SOURCE_URL_UTI.to_owned(),
                bytes: url.as_bytes().to_vec(),
            });
        }
        let source_app = snap.source_app.map(|a| IngestSourceApp {
            bundle_id: a.bundle_id,
            name: a.name,
            accent_argb: None,
            icon_png: a.icon_png,
        });
        let copied = Copied {
            items,
            source_app,
            window_context: snap.window_context,
            lost,
        };
        let is_copy = |write: &&Write| matches!(write, Write::Keep(_));
        if self.unwritten.iter().filter(is_copy).count() < MAX_WAITING_COPIES {
            self.write(Write::Keep(Box::new(copied)));
        } else {
            self.out.send(WorkerEvent::NotKept(NotKept::Busy));
        }
    }

    fn keep(&mut self, copied: &Copied) -> Result<(), StoreError> {
        // Without it, a copy from an app the person told Shelf to ignore would be stored.
        let privacy = self.store.load_privacy_policy()?;
        let outcome = ingest_clipboard_items(
            &mut self.store,
            &copied.items,
            copied.source_app.as_ref(),
            &privacy,
            &self.device_id,
            self.clock.as_ref(),
            &IngestOptions {
                defer_thumbnail: true,
                ..Default::default()
            },
        )?;
        let trouble = match outcome {
            IngestOutcome::Stored {
                item, deduplicated, ..
            } => {
                let ctx = copied
                    .window_context
                    .as_ref()
                    .map(source_context_from_window)
                    .filter(|c| !c.is_empty());
                if let Some(ref ctx) = ctx {
                    drop(self.store.set_item_context(item.id, ctx));
                }
                if !deduplicated {
                    self.maybe_wake_background_indexer_for_item(&item);
                } else if item.kind == ContentKind::Image {
                    self.maybe_wake_background_indexer_for_pending_work();
                }
                self.drain_and_broadcast_events();
                self.upsert_mem_index(&item, ctx.as_ref());
                if matches!(
                    &item.details,
                    ItemDetails::Image(ImageMeta {
                        thumb_hash: None,
                        ..
                    })
                ) && let Some(raw_image) = extract_raw_image(&copied.items)
                {
                    drop(self.inbox.send(WorkerCommand::MakeThumbnail {
                        id: item.id,
                        raw_image,
                    }));
                }
                // By this copy alone. The clip may have come from elsewhere before.
                if let Some(page) = copied_from(&copied.items).as_deref().and_then(Page::parse) {
                    self.want_site_icon(page, true);
                }
                self.sync_soon();
                self.out.send(WorkerEvent::ClipCaptured {
                    id: item.id,
                    created_at_ms: item.created_at_ms,
                });
                self.out.send(WorkerEvent::StoreMutated);
                copied.lost.clone()
            }
            IngestOutcome::Unreadable { .. } => {
                Some(copied.lost.clone().unwrap_or_else(|| NotKept::Nothing {
                    app: copied.source_app.as_ref().map(|a| a.name.clone()),
                }))
            }
            IngestOutcome::Empty | IngestOutcome::SkippedByPrivacy => None,
        };
        if let Some(trouble) = trouble {
            self.out.send(WorkerEvent::NotKept(trouble));
        }
        Ok(())
    }

    pub(super) fn load_prefetch_content(
        &self,
        id: ItemId,
    ) -> Option<Vec<Vec<ClipboardRepresentation>>> {
        let item = self.store.get_item(id).ok()??;
        if item.deleted_at_ms.is_some() {
            return None;
        }
        let total_bytes: u64 = item.representations.iter().map(|r| r.byte_size).sum();
        if total_bytes > MAX_PREFETCH_BYTES {
            return None;
        }
        for_clipboard(&self.store, &item, false).ok()
    }

    /// Everything needed to put `id` on the clipboard, or why that cannot be done.
    pub(super) fn load_content(&self, id: ItemId, plain_only: bool) -> Content {
        let Ok(Some(item)) = self.store.get_item(id) else {
            return Content::Gone;
        };
        if item.deleted_at_ms.is_some() {
            return Content::Gone;
        }
        match for_clipboard(&self.store, &item, plain_only) {
            Ok(items) => Content::Ready(items),
            Err(NotReady::NoPlainText) => Content::NoPlainText,
            Err(NotReady::NotHere | NotReady::Store(_)) => Content::NotHere,
        }
    }

    pub(super) fn load_preview(&mut self, id: ItemId) {
        let Ok(Some(item)) = self.store.get_item(id) else {
            self.highlighter.shrink_idle();
            return;
        };
        let ctx = self.store.get_item_context(id).ok().flatten();
        let trail = self.store.item_trail(id).unwrap_or_default();
        let staleness = compute_staleness(&item, ctx.as_ref());
        self.out.send(WorkerEvent::PreviewContextLoaded {
            id,
            trail,
            staleness,
        });

        if item.kind == ContentKind::Image {
            let full = item
                .representations
                .iter()
                .find(|r| {
                    matches!(
                        r.mime.as_str(),
                        "image/png" | "image/jpeg" | "image/webp" | "image/gif"
                    ) && r.byte_size <= MAX_PREVIEW_IMAGE_BYTES
                })
                .and_then(|r| self.store.content(id, r.blob_hash).ok().flatten());
            let thumb = || match item.details {
                ItemDetails::Image(ref meta) => meta
                    .thumb_hash
                    .and_then(|h| self.store.blobs().get_thumb(h).ok().flatten()),
                _ => None,
            };
            if let Some(bytes) = full.or_else(thumb) {
                self.out.send(WorkerEvent::FullImagePreviewLoaded {
                    id,
                    bytes: Arc::from(bytes),
                });
            }
            self.highlighter.shrink_idle();
            return;
        }

        let Some(rep) = plain_text_of(&item.representations) else {
            self.highlighter.shrink_idle();
            return;
        };
        let Ok(Some((bytes, truncated))) =
            self.store
                .content_prefix(id, rep.blob_hash, MAX_PREVIEW_TEXT_BYTES)
        else {
            self.highlighter.shrink_idle();
            return;
        };
        let mut text = shelf_store::ingest::decode_text(&rep.uti, &bytes);
        if truncated {
            text.push_str("\n\nOnly the first 64 KB is shown here. Pasting uses all of it.");
        }
        let code = if let ItemDetails::Code(ref meta) = item.details {
            Some(highlight_code(&text, meta.language, &mut self.highlighter))
        } else {
            None
        };
        self.out
            .send(WorkerEvent::FullTextPreviewLoaded { id, text, code });
        self.highlighter.shrink_idle();
    }
}

fn source_context_from_window(win: &WindowContext) -> SourceContext {
    let (mut git_repo, mut git_branch) = (win.git_repo.clone(), win.git_branch.clone());
    if (git_repo.is_none() || git_branch.is_none())
        && let Some(ref path) = win.document_path
    {
        let (resolved_repo, resolved_branch) = resolve_git_context(Path::new(path));
        if git_repo.is_none() {
            git_repo = resolved_repo;
        }
        if git_branch.is_none() {
            git_branch = resolved_branch;
        }
    }
    SourceContext {
        window_title: win.window_title.clone(),
        document_path: win.document_path.clone(),
        git_repo,
        git_branch,
        page_title: None,
    }
}

pub(super) fn extract_raw_image(items: &[Vec<RawRepresentation>]) -> Option<Vec<u8>> {
    let mut best: Option<(u8, &RawRepresentation)> = None;
    for pb_item in items {
        for rep in pb_item {
            if rep.bytes.is_empty() {
                continue;
            }
            let prio = match rep.uti.as_str() {
                "public.png" => 7,
                "public.jpeg" => 6,
                "org.webmproject.webp" | "public.webp" => 5,
                "com.compuserve.gif" => 4,
                "public.tiff" => 3,
                "public.heic" | "public.heif" => 2,
                "com.apple.uikit.image" => 1,
                _ => 0,
            };
            if prio > 0 && best.is_none_or(|(p, _)| prio > p) {
                best = Some((prio, rep));
            }
        }
    }
    best.map(|(_, rep)| rep.bytes.clone())
}

fn compute_staleness(item: &ClipItem, ctx: Option<&SourceContext>) -> Option<String> {
    let path_str = match &item.details {
        ItemDetails::File(meta) => meta.entries.first().map(|e| e.path.as_str()),
        _ => ctx.and_then(|c| c.document_path.as_deref()),
    };
    if let Some(path_str) = path_str {
        let path = Path::new(path_str);
        match std::fs::metadata(path) {
            Err(_) => return Some("File moved".to_owned()),
            Ok(meta) => {
                if let Some(modified_ms) = meta
                    .modified()
                    .ok()
                    .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                    .and_then(|d| u64::try_from(d.as_millis()).ok())
                    && modified_ms > item.updated_at_ms.saturating_add(STALE_MTIME_SLACK_MS)
                {
                    return Some("Edited since copied".to_owned());
                }
            }
        }
        if let Some(orig_branch) = ctx.and_then(|c| c.git_branch.as_deref()) {
            let (_, current_branch) = resolve_git_context(path);
            if let Some(cur) = current_branch
                && cur != orig_branch
            {
                return Some(format!("Branch changed ({orig_branch} -> {cur})"));
            }
        }
    }
    None
}

/// When a clip was copied. One that was used again since says so, because its card shows how long ago
/// that was.
pub(crate) fn copied(first: WallTime, last: WallTime, now: WallTime) -> String {
    let when = format_when(first, now);
    if when == format_when(last, now) {
        when
    } else {
        format!("First copied {}", in_a_sentence(&when))
    }
}

/// Whether a newer search is already waiting, which makes this one's answer worthless.
pub(super) fn is_overtaken(cmd: &WorkerCommand, waiting: &VecDeque<WorkerCommand>) -> bool {
    let WorkerCommand::Query { generation, .. } = cmd else {
        return false;
    };
    waiting
        .iter()
        .any(|w| matches!(w, WorkerCommand::Query { generation: g, .. } if g > generation))
}

pub(super) fn counts(store: &ShelfStore) -> Option<(u64, u64)> {
    store
        .stats()
        .ok()
        .map(|s| (s.active_items, s.tombstoned_items))
}
