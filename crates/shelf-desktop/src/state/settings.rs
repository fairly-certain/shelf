//! Settings panel, retention confirmation, sync pairing, agent policy, and Sense toggles.

use rune::Tx;
use shelf_core::AgentPolicy;
use shelf_store::HistoryRetention;

use crate::worker::WorkerCommand;

use super::ShelfState;

impl ShelfState {
    /// Answers the device the person was shown, which need not be the first in line any more.
    pub(crate) fn answer_pairing(&mut self, endpoint_id: String, allow: bool) {
        self.pairing.retain(|p| p.endpoint_id != endpoint_id);
        self.send(WorkerCommand::AnswerPairing { endpoint_id, allow });
    }

    /// Opens the system page where Shelf can be allowed to press the paste keys.
    pub(crate) fn open_accessibility_settings(&mut self, tx: &mut Tx) {
        const PAGE: &str =
            "x-apple.systempreferences:com.apple.preference.security?Privacy_Accessibility";
        if tx.open_url(PAGE).is_ok() {
            self.dismiss_notice(tx);
        }
    }

    pub(crate) fn toggle_settings(&mut self, tx: &mut Tx) {
        self.settings_open = !self.settings_open;
        self.close_preview();
        if self.settings_open {
            self.last_status_refresh_ms
                .set(Some(self.clock.now_unix_ms()));
            self.pending_status_refresh.set(false);
            self.send(WorkerCommand::RefreshStatus);
            tx.focus("open-at-login", false);
        } else {
            self.cancel_retention_preview();
            tx.focus("search-input", false);
        }
    }

    pub(crate) fn toggle_login_item(&mut self, _tx: &mut Tx) {
        let next = !self.login_item_enabled;
        #[cfg(target_os = "linux")]
        let done = shelf_platform::linux::app::start_at_login(next);
        #[cfg(not(target_os = "linux"))]
        let done = rune::login_item::set_enabled(next).is_ok();
        if done {
            self.login_item_enabled = next;
        }
    }

    /// Formats the static 1-line status cue for the first active `shelf wait` subscriber.
    /// Avoids a stale frozen elapsed counter when the panel is idle (zero timer ticks).
    #[must_use]
    pub(crate) fn active_waiter_line(&self) -> Option<String> {
        let first = self.active_waiters.first()?;
        let raw_agent = first.agent.as_deref().unwrap_or("Agent");
        let agent = crate::model::sanitize_label(raw_agent);
        let label = first
            .label
            .as_deref()
            .map(crate::model::sanitize_label)
            .filter(|l| !l.is_empty());
        let who = match label {
            Some(l) => format!("{agent} ({l})"),
            None => agent,
        };
        if self.active_waiters.len() > 1 {
            Some(format!("{who} +{} waiting", self.active_waiters.len() - 1))
        } else {
            Some(format!("{who} waiting"))
        }
    }

    pub(crate) fn update_agent_policy(&mut self, edit: impl FnOnce(&mut AgentPolicy)) {
        edit(&mut self.agent_policy);
        self.send(WorkerCommand::UpdateAgentPolicy(self.agent_policy.clone()));
    }

    pub(crate) fn toggle_site_icons(&mut self, _tx: &mut Tx) {
        self.show_site_icons = !self.show_site_icons;
        self.send(WorkerCommand::ShowSiteIcons(self.show_site_icons));
        self.look_again();
    }

    pub(super) fn cancel_retention_preview(&mut self) {
        self.pending_retention_confirm = None;
        self.retention_preview_gen = self.retention_preview_gen.wrapping_add(1);
    }

    pub(crate) fn request_history_retention(&mut self, retention: HistoryRetention, _tx: &mut Tx) {
        if retention == self.history_retention {
            self.cancel_retention_preview();
            return;
        }
        self.pending_retention_confirm = None;
        self.retention_preview_gen = self.retention_preview_gen.wrapping_add(1);
        self.send(WorkerCommand::PreviewRetention {
            retention,
            generation: self.retention_preview_gen,
        });
    }

    pub(crate) fn confirm_history_retention(&mut self, _tx: &mut Tx) {
        let Some((retention, _)) = self.pending_retention_confirm.take() else {
            return;
        };
        self.retention_preview_gen = self.retention_preview_gen.wrapping_add(1);
        self.history_retention = retention;
        self.retention_gen = self.retention_gen.wrapping_add(1);
        self.send(WorkerCommand::ApplyRetention {
            retention,
            generation: self.retention_gen,
            confirmed: true,
            preview_gen: self.retention_preview_gen,
        });
    }

    pub(crate) fn cancel_history_retention(&mut self, _tx: &mut Tx) {
        self.cancel_retention_preview();
    }

    pub(crate) fn toggle_sense_ocr(&mut self, _tx: &mut Tx) {
        self.sense_ocr_enabled = !self.sense_ocr_enabled;
        self.sense_ocr_gen = self.sense_ocr_gen.wrapping_add(1);
        self.send(WorkerCommand::SetSenseOcrEnabled {
            enabled: self.sense_ocr_enabled,
            generation: self.sense_ocr_gen,
        });
    }

    pub(crate) fn toggle_sense_meaning_search(&mut self, _tx: &mut Tx) {
        self.sense_meaning_search = !self.sense_meaning_search;
        self.sense_meaning_gen = self.sense_meaning_gen.wrapping_add(1);
        if !self.sense_meaning_search {
            self.reset_meaning_results();
        }
        self.send(WorkerCommand::SetSenseMeaningSearch {
            enabled: self.sense_meaning_search,
            generation: self.sense_meaning_gen,
        });
    }

    pub(crate) fn clear_vector_index(&mut self, _tx: &mut Tx) {
        self.vectors_indexed = 0;
        self.reset_meaning_results();
        self.send(WorkerCommand::ClearVectorIndex);
    }
}
