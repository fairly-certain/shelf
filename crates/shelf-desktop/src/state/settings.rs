//! Settings panel, retention confirmation, sync pairing, phone pairing, agent policy, and Sense toggles.

use rune::Tx;
use shelf_core::AgentPolicy;
use shelf_store::HistoryRetention;

use crate::worker::{PhoneHostTarget, PhoneHostView, WorkerCommand, next_default_phone_name};

use super::{PendingPhoneRevoke, SettingsPage, ShelfState};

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
        self.close_preview(tx);
        if self.settings_open {
            if let Some(page) = self.settings_attention_page() {
                self.settings_page = page;
            }
            self.last_status_refresh_ms
                .set(Some(self.clock.now_unix_ms()));
            self.pending_status_refresh.set(false);
            self.send(WorkerCommand::RefreshStatus);
            self.refresh_phone_pairing(tx);
            tx.focus(self.settings_page.key(), true);
        } else {
            self.cancel_retention_preview();
            self.pending_phone_revoke = None;
            self.clear_phone_pairing();
            if let Some(id) = self.list.selected() {
                tx.scroll_into_view_in(self.list_scroll_key(), id.to_string());
            }
            tx.focus("search-input", false);
        }
    }

    pub(super) fn set_settings_page_with_ring(
        &mut self,
        page: SettingsPage,
        ring: bool,
        tx: &mut Tx,
    ) {
        if self.settings_page != page {
            self.settings_page = page;
            self.cancel_retention_preview();
            self.pending_phone_revoke = None;
            self.clear_phone_pairing();
        }
        tx.focus(page.key(), ring);
    }

    pub(crate) fn set_settings_page(&mut self, page: SettingsPage, tx: &mut Tx) {
        self.set_settings_page_with_ring(page, false, tx);
    }

    /// First interactive control key on the active Settings page, reflecting dynamic Devices state.
    #[must_use]
    pub(crate) fn first_settings_control_key(&self) -> Option<String> {
        match self.settings_page {
            SettingsPage::General => Some("layout-strip".to_owned()),
            SettingsPage::History => Some("retention-1w".to_owned()),
            SettingsPage::Agents => Some("agents-read".to_owned()),
            SettingsPage::Devices => {
                if self.phone_pairing.is_some() {
                    Some("phone-copy-link".to_owned())
                } else if !self.pairing.is_empty() {
                    Some("allow".to_owned())
                } else if self.phone_hosts.iter().filter(|h| h.is_ready()).count() > 1 {
                    let first_ready = self.phone_hosts.iter().find(|h| h.is_ready())?;
                    Some(match &first_ready.target {
                        PhoneHostTarget::Local => "phone-host-local".to_owned(),
                        PhoneHostTarget::Peer { endpoint_id, .. } => {
                            format!("phone-host-{endpoint_id}")
                        }
                    })
                } else if self
                    .selected_phone_host()
                    .is_some_and(PhoneHostView::is_ready)
                {
                    Some("pair-phone".to_owned())
                } else if !self.phone_loading {
                    Some("phones-refresh".to_owned())
                } else {
                    None
                }
            }
        }
    }

    /// Wipes the one-time phone pairing secret and transient UI state, invalidating any in-flight
    /// mint/revoke action from the previous Settings session or selected host.
    pub(crate) fn clear_phone_pairing(&mut self) {
        self.phone_action_gen = self.phone_action_gen.wrapping_add(1);
        self.phone_pairing = None;
        self.pending_phone_revoke = None;
        self.phone_busy = false;
        self.phone_error = None;
    }

    pub(crate) fn dismiss_phone_pairing(&mut self, _tx: &mut Tx) {
        self.phone_pairing = None;
    }

    pub(crate) fn refresh_phone_pairing(&mut self, _tx: &mut Tx) {
        self.phone_refresh_gen = self.phone_refresh_gen.wrapping_add(1);
        self.phone_pending_targets.clear();
        self.phone_loading = true;
        self.phone_error = None;
        self.send(WorkerCommand::RefreshPhonePairing {
            refresh_gen: self.phone_refresh_gen,
        });
    }

    pub(crate) fn select_phone_host(&mut self, target: PhoneHostTarget, _tx: &mut Tx) {
        if self.phone_selected_target.as_ref() != Some(&target) {
            self.clear_phone_pairing();
            self.phone_selected_target = Some(target);
        }
    }

    #[must_use]
    pub(crate) fn selected_phone_host(&self) -> Option<&PhoneHostView> {
        let target = self.phone_selected_target.as_ref()?;
        self.phone_hosts.iter().find(|h| &h.target == target)
    }

    pub(crate) fn pair_phone(&mut self, _tx: &mut Tx) {
        if self.phone_busy {
            return;
        }
        let Some(host) = self.selected_phone_host().filter(|h| h.is_ready()) else {
            return;
        };
        let target = host.target.clone();
        let name = next_default_phone_name(&host.tokens);
        self.phone_action_gen = self.phone_action_gen.wrapping_add(1);
        self.phone_refresh_gen = self.phone_refresh_gen.wrapping_add(1);
        self.phone_pending_targets.clear();
        self.phone_loading = false;
        self.phone_busy = true;
        self.pending_phone_revoke = None;
        self.phone_error = None;
        self.send(WorkerCommand::MintPhoneToken {
            action_gen: self.phone_action_gen,
            target,
            name,
        });
    }

    pub(crate) fn copy_phone_pairing_url(&mut self, _tx: &mut Tx) {
        let Some(url) = self.phone_pairing.as_ref().map(|p| p.setup_url.clone()) else {
            return;
        };
        match self.desktop.write_concealed_plain_text(&url) {
            Ok(()) => {
                if let Some(pairing) = self.phone_pairing.as_mut() {
                    pairing.copied = true;
                }
                self.phone_error = None;
            }
            Err(msg) => {
                if let Some(pairing) = self.phone_pairing.as_mut() {
                    pairing.copied = false;
                }
                self.phone_error = Some(format!("Could not copy pairing link: {msg}"));
            }
        }
    }

    pub(crate) fn request_revoke_phone_token(
        &mut self,
        target: PhoneHostTarget,
        token_id: String,
        token_name: String,
        _tx: &mut Tx,
    ) {
        if self.phone_busy {
            return;
        }
        self.pending_phone_revoke = Some(PendingPhoneRevoke {
            target,
            token_id,
            token_name,
        });
    }

    pub(crate) fn cancel_revoke_phone_token(&mut self, _tx: &mut Tx) {
        self.pending_phone_revoke = None;
    }

    pub(crate) fn confirm_revoke_phone_token(&mut self, tx: &mut Tx) {
        if self.phone_busy {
            return;
        }
        let Some(pending) = self.pending_phone_revoke.take() else {
            return;
        };
        self.revoke_phone_token(pending.target, pending.token_id, tx);
    }

    pub(crate) fn revoke_phone_token(
        &mut self,
        target: PhoneHostTarget,
        token_id: String,
        _tx: &mut Tx,
    ) {
        if self.phone_busy {
            return;
        }
        if self
            .pending_phone_revoke
            .as_ref()
            .is_some_and(|p| p.target == target && p.token_id == token_id)
        {
            self.pending_phone_revoke = None;
        }
        if self
            .phone_pairing
            .as_ref()
            .is_some_and(|p| p.target == target && p.token_id == token_id)
        {
            self.phone_pairing = None;
        }
        self.phone_action_gen = self.phone_action_gen.wrapping_add(1);
        self.phone_refresh_gen = self.phone_refresh_gen.wrapping_add(1);
        self.phone_pending_targets.clear();
        self.phone_loading = false;
        self.phone_busy = true;
        self.pending_phone_revoke = None;
        self.phone_error = None;
        self.send(WorkerCommand::RevokePhoneToken {
            action_gen: self.phone_action_gen,
            target,
            token_id,
        });
    }

    /// Prefers `Local` if ready, else the first ready paired `Peer`, keeping an existing ready
    /// selection stable as remaining peers answer.
    pub(super) fn auto_select_phone_host(&mut self) {
        let current_is_ready = self.phone_selected_target.as_ref().is_some_and(|sel| {
            self.phone_hosts
                .iter()
                .any(|h| &h.target == sel && h.is_ready())
        });
        if current_is_ready {
            return;
        }
        if let Some(local) = self
            .phone_hosts
            .iter()
            .find(|h| h.target == PhoneHostTarget::Local && h.is_ready())
        {
            self.phone_selected_target = Some(local.target.clone());
            return;
        }
        if let Some(peer) = self.phone_hosts.iter().find(|h| h.is_ready()) {
            self.phone_selected_target = Some(peer.target.clone());
            return;
        }
        let current_exists = self
            .phone_selected_target
            .as_ref()
            .is_some_and(|sel| self.phone_hosts.iter().any(|h| &h.target == sel));
        if !current_exists {
            self.phone_selected_target = self.phone_hosts.first().map(|h| h.target.clone());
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
