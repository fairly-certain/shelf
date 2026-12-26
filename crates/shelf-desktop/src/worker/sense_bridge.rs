//! Local OCR / semantic-embedding indexer wakeups, lazy `VectorIndex` lifecycle, and retention.

use shelf_cli::ops::UNDO_TIME_MS;
use shelf_core::{Page, ParsedQuery};
use shelf_protocol::{ActorKind, ClipItem, ContentKind, ItemId, ItemPresence};
use shelf_store::{DEFAULT_VECTOR_DIM, Unfinished, VectorIndex};

use crate::notice::UNDO_WINDOW_MS;

use super::{ERASE_GRACE_MS, HOUSEKEEP_MS, RETRY_MS, Worker, WorkerCommand, WorkerEvent};

/// Interval between recurring retention checks when a finite retention window is active.
pub(super) const RETENTION_CHECK_MS: u64 = 3_600_000;
/// Default OCR model identifier matching `shelf-sense` on the current platform.
#[cfg(target_os = "macos")]
pub(super) const DEFAULT_OCR_MODEL_NAME: &str = "apple-vision-accurate";
#[cfg(not(target_os = "macos"))]
pub(super) const DEFAULT_OCR_MODEL_NAME: &str = "pp-ocrv5-en-mobile";
/// Default OCR model revision matching `shelf-sense`.
pub(super) const DEFAULT_OCR_MODEL_VERSION: &str = "v1";
/// Default embedding model identifier matching `shelf-sense`.
pub(super) const DEFAULT_EMBED_MODEL_NAME: &str = "embeddinggemma-2-q4";
/// Default embedding model revision matching `shelf-sense`.
pub(super) const DEFAULT_EMBED_MODEL_VERSION: &str = "v1";

impl Worker {
    pub(super) fn wake_background_indexer(&mut self) {
        if let Some(retry_at) = self.background_indexer.maybe_spawn(
            &self.data_dir,
            self.sense_ocr_enabled,
            self.sense_meaning_search,
            self.clock.as_ref(),
        ) {
            self.deferred_sense_wake_ms = Some(
                self.deferred_sense_wake_ms
                    .map_or(retry_at, |cur| cur.min(retry_at)),
            );
        } else {
            self.deferred_sense_wake_ms = None;
        }
    }

    pub(super) fn maybe_wake_background_indexer_for_item(&mut self, item: &ClipItem) {
        let want_ocr = self.sense_ocr_enabled && item.kind == ContentKind::Image;
        let has_embed_text = !item.search_text.trim().is_empty()
            || item.title.as_deref().is_some_and(|t| !t.trim().is_empty());
        let want_embed = self.sense_meaning_search && (has_embed_text || want_ocr);
        if want_ocr || want_embed {
            self.wake_background_indexer();
        }
    }

    pub(super) fn maybe_wake_background_indexer_for_pending_work(&mut self) {
        if !self.sense_ocr_enabled && !self.sense_meaning_search {
            self.deferred_sense_wake_ms = None;
            return;
        }
        // Skip expensive SQLite + BLAKE3 pending-work scans while throttled or already running,
        // and schedule a single deferred check when the window expires.
        if let Some(retry_at) = self
            .background_indexer
            .retry_at_if_busy_or_throttled(self.clock.as_ref())
        {
            self.deferred_sense_wake_ms = Some(
                self.deferred_sense_wake_ms
                    .map_or(retry_at, |cur| cur.min(retry_at)),
            );
            return;
        }
        let has_pending_ocr = self.sense_ocr_enabled
            && self
                .store
                .list_unindexed_images(DEFAULT_OCR_MODEL_NAME, DEFAULT_OCR_MODEL_VERSION, None, 1)
                .is_ok_and(|rows| !rows.is_empty());
        let has_pending_embed = if !has_pending_ocr && self.sense_meaning_search {
            self.store
                .list_unindexed_vectors(
                    DEFAULT_EMBED_MODEL_NAME,
                    DEFAULT_EMBED_MODEL_VERSION,
                    DEFAULT_VECTOR_DIM,
                    None,
                    1,
                )
                .is_ok_and(|rows| !rows.is_empty())
        } else {
            false
        };
        if has_pending_ocr || has_pending_embed {
            self.wake_background_indexer();
        }
    }

    pub(super) fn ensure_vector_index_loaded(&mut self) {
        if !self.sense_meaning_search || self.vector_index.is_some() || self.vector_revision.0 == 0
        {
            return;
        }
        self.vector_index = VectorIndex::load_active(&self.store, None, None)
            .ok()
            .flatten();
    }

    pub(super) fn refresh_vector_index_if_changed(&mut self) {
        let Ok(rev) = self.store.vector_revision() else {
            return;
        };
        if !self.sense_meaning_search {
            self.vector_revision = rev;
            self.vector_index = None;
            return;
        }
        if rev == self.vector_revision {
            return;
        }
        self.vector_revision = rev;
        if rev.0 == 0 {
            self.vector_index = None;
        } else if self.vector_index.is_some() {
            // Only reload in place when already hot; otherwise keep idle RSS at zero until the
            // next meaning search loads it lazily.
            self.vector_index = VectorIndex::load_active(&self.store, None, None)
                .ok()
                .flatten();
        }
    }

    pub(super) fn prune_vector_index(&mut self, erased_ids: &[ItemId]) {
        if erased_ids.is_empty() {
            return;
        }
        let drop_index = if let Some(index) = self.vector_index.as_mut() {
            index.remove_ids(erased_ids);
            index.is_empty()
        } else {
            false
        };
        if drop_index {
            self.vector_index = None;
        }
        self.vector_revision = self.store.vector_revision().unwrap_or((0, 0));
    }

    pub(super) fn item_matches_meaning_filter(
        &self,
        item: &ClipItem,
        filter: &ParsedQuery,
    ) -> bool {
        let mut base = filter.clone();
        base.agent_only = false;
        base.human_only = false;
        base.away_only = false;
        base.sources = shelf_core::SourceFilter::default();
        base.device = None;
        if !shelf_store::item_matches_query(item, &base) {
            return false;
        }
        if let Some(device) = &filter.device {
            let needle = device.to_lowercase();
            let id_match = item.origin_device.as_str().to_lowercase().contains(&needle);
            let name_match = self
                .device_name(&item.origin_device)
                .is_some_and(|name| name.to_lowercase().contains(&needle));
            if !id_match && !name_match {
                return false;
            }
        }
        if filter.away_only && self.store.item_presence(item) == ItemPresence::Here {
            return false;
        }
        let need_prov = filter.agent_only
            || filter.human_only
            || filter.sources.agent
            || filter.sources.other_device;
        let (actor, received) = if need_prov {
            match self
                .store
                .get_item_provenances(&[item.id])
                .ok()
                .and_then(|mut m| m.remove(&item.id))
            {
                Some((actor, _, received)) => (actor, received),
                None => (None, false),
            }
        } else {
            (None, false)
        };
        let is_agent = actor.as_ref().is_some_and(|a| a.kind == ActorKind::Agent)
            || item.source_app.as_ref().is_some_and(|a| {
                a.bundle_id
                    .get(..6)
                    .is_some_and(|prefix| prefix.eq_ignore_ascii_case("agent."))
            });
        if filter.human_only && is_agent {
            return false;
        }
        if filter.agent_only && !is_agent {
            return false;
        }
        if filter.sources.any() {
            let has_web = item.source_url.as_deref().and_then(Page::parse).is_some();
            let is_other_device = received || item.origin_device != self.device_id;
            let matched = (filter.sources.web && has_web)
                || (filter.sources.agent && is_agent)
                || (filter.sources.other_device && is_other_device);
            if !matched {
                return false;
            }
        }
        true
    }

    /// Erases every deleted clip whose undo time is over.
    pub(super) fn erase_hidden(&mut self) {
        if let Some(at) = self.write_at {
            self.erase_at.push(at);
            return;
        }
        let clock = self.clock.as_ref();
        let ago = |ms| clock.now_unix_ms().saturating_sub(ms);
        let own = ago(UNDO_WINDOW_MS + ERASE_GRACE_MS);
        let is_due = |hidden: &&(u64, ItemId)| hidden.0 <= own;
        let due = self.hidden_here.iter().filter(is_due);
        let due: Vec<ItemId> = due.map(|hidden| hidden.1).collect();
        let reports = self
            .store
            .erase_hidden_of(&due, own, clock)
            .and_then(|own| {
                let others = self
                    .store
                    .erase_hidden_older_than(ago(UNDO_TIME_MS), clock)?;
                Ok((own, others))
            });
        let (own_erased, others_erased, unfinished) = match reports {
            Ok((own, others)) => (own.erased, others.erased, others.unfinished),
            Err(err) => {
                eprintln!("shelf-desktop: could not erase deleted clips ({err})");
                return;
            }
        };
        self.hidden_here.retain(|hidden| hidden.0 > own);
        if let Ok(Some(oldest)) = self.store.oldest_hidden_ms() {
            let at = oldest.saturating_add(UNDO_TIME_MS);
            if !self.erase_at.contains(&at) {
                self.erase_at.push(at);
            }
        }
        if own_erased > 0 || others_erased > 0 {
            if others_erased > 0 {
                self.refresh_vector_index_if_changed();
            } else {
                let erased_ids: Vec<ItemId> = due
                    .iter()
                    .copied()
                    .filter(|id| matches!(self.store.get_item(*id), Ok(None)))
                    .collect();
                self.prune_vector_index(&erased_ids);
            }
            if self.rebuild_mem_index().is_err() {
                self.read_later(WorkerCommand::RebuildIndex);
            }
            self.sync_soon();
        }
        if let Some(unfinished) = unfinished {
            // Traces stay queued in the store, so keep asking until they are gone.
            let wait = match unfinished {
                Unfinished::InUse => RETRY_MS,
                Unfinished::Failed(reason) => {
                    eprintln!("shelf-desktop: could not finish erasing ({reason})");
                    HOUSEKEEP_MS
                }
            };
            let again = self.clock.now_unix_ms().saturating_add(wait);
            if self.erase_at.iter().all(|at| *at > again) {
                self.erase_at.push(again);
            }
        }
    }

    pub(super) fn prune_expired_retention(&mut self, batch_limit: usize) {
        let now = self.clock.now_unix_ms();
        let Some(cutoff) = self.history_retention.cutoff_ms(now) else {
            self.next_retention_check_ms = None;
            return;
        };
        if let Some(at) = self.write_at {
            self.schedule_housekeep_earliest(at);
            return;
        }
        let report =
            match self
                .store
                .erase_expired_locally(cutoff, batch_limit, self.clock.as_ref())
            {
                Ok(report) => report,
                Err(err) => {
                    eprintln!("shelf-desktop: could not prune expired clips ({err})");
                    self.next_retention_check_ms = Some(now.saturating_add(RETENTION_CHECK_MS));
                    return;
                }
            };
        if report.erased > 0 {
            self.refresh_vector_index_if_changed();
            if self.rebuild_mem_index().is_err() {
                self.read_later(WorkerCommand::RebuildIndex);
            }
            self.out.send(WorkerEvent::StoreMutated);
        }
        let more_due = report.erased > 0
            && self
                .store
                .count_expired_for_retention(cutoff)
                .is_ok_and(|remaining| remaining > 0);
        if more_due {
            self.schedule_housekeep_earliest(now.saturating_add(RETRY_MS));
        } else if let Some(unfinished) = report.unfinished {
            let wait = match unfinished {
                Unfinished::InUse => RETRY_MS,
                Unfinished::Failed(reason) => {
                    eprintln!("shelf-desktop: could not finish retention erase ({reason})");
                    HOUSEKEEP_MS
                }
            };
            let again = now.saturating_add(wait);
            if self.erase_at.iter().all(|at| *at > again) {
                self.erase_at.push(again);
            }
            self.schedule_housekeep_earliest(again);
        } else {
            self.next_retention_check_ms = Some(now.saturating_add(RETENTION_CHECK_MS));
        }
    }
}
