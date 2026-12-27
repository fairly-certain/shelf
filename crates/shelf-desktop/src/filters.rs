//! Pure, orthogonal filter state machine for Shelf's desktop top bar and search pipeline.
//!
//! Every filter dimension (`kind`, `time`, `actor`, `sources`, `app`, `text`) lives in its
//! own typed field. Clicking pills never mutates `text`, and `compile()` is the single conversion
//! path used by both `MemIndex` (UI thread) and SQLite (`ShelfWorker`).
//!
//! `actor` (`ActorScope`) is mutually exclusive and compiles as an AND predicate (`human_only` or
//! `agent_only`), while `sources` (`SourceMask`) composes via OR union strictly for `Web` and
//! `OtherDevice`. That keeps `Me + Other device` meaning human copies from the other computer and
//! `Agents + Other device` meaning remote agent clips.

use shelf_core::{LocalTime, ParsedQuery, SourceFilter};

use crate::model::FilterTab;

/// Mutually exclusive quick temporal scope pills.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum TimeScope {
    #[default]
    Any,
    Today,
    Week,
}

impl TimeScope {
    #[must_use]
    pub(crate) const fn label(self) -> Option<&'static str> {
        match self {
            Self::Any => None,
            Self::Today => Some("Today"),
            Self::Week => Some("7 days"),
        }
    }
}

/// Mutually exclusive actor origin scope, compiled as an AND predicate.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum ActorScope {
    #[default]
    Any,
    Me,
    Agent,
}

impl ActorScope {
    #[must_use]
    pub(crate) const fn label(self) -> Option<&'static str> {
        match self {
            Self::Any => None,
            Self::Me => Some("Me"),
            Self::Agent => Some("Agents"),
        }
    }
}

/// Individual source-origin bits that compose via logical OR union.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SourceBit {
    Web,
    OtherDevice,
}

impl SourceBit {
    const fn mask(self) -> u8 {
        match self {
            Self::Web => 1 << 0,
            Self::OtherDevice => 1 << 1,
        }
    }

    #[must_use]
    pub(crate) const fn label(self) -> &'static str {
        match self {
            Self::Web => "Web",
            Self::OtherDevice => "Other device",
        }
    }
}

/// Compact bitset of enabled source-origin filters (`Web`, `OtherDevice`).
/// Empty means no source restriction.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) struct SourceMask(u8);

impl SourceMask {
    /// Flips `bit` using pure XOR — idempotent and never creates duplicates.
    pub(crate) const fn toggle(&mut self, bit: SourceBit) {
        self.0 ^= bit.mask();
    }

    #[must_use]
    pub(crate) const fn contains(self, bit: SourceBit) -> bool {
        (self.0 & bit.mask()) != 0
    }

    #[must_use]
    pub(crate) const fn is_empty(self) -> bool {
        self.0 == 0
    }

    pub(crate) const fn clear(&mut self) {
        self.0 = 0;
    }

    /// Converts all enabled bits into a logical OR [`SourceFilter`].
    #[must_use]
    pub(crate) const fn to_source_filter(self) -> SourceFilter {
        SourceFilter {
            web: self.contains(SourceBit::Web),
            agent: false,
            other_device: self.contains(SourceBit::OtherDevice),
        }
    }
}

/// Single source of truth for Shelf's active filters and typed search text.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(crate) struct FilterState {
    pub(crate) kind: FilterTab,
    pub(crate) time: TimeScope,
    pub(crate) actor: ActorScope,
    pub(crate) sources: SourceMask,
    /// Exact app name with spaces preserved (for example `"Brave Browser"` or `"T3 Code"`).
    pub(crate) app: Option<String>,
    /// Strictly what the person typed in the search box.
    pub(crate) text: String,
}

/// Every user interaction that can update [`FilterState`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum FilterEvent {
    SetKind(FilterTab),
    StepKind {
        forward: bool,
        saved_count: usize,
    },
    ToggleTime(TimeScope),
    ToggleActor(ActorScope),
    ToggleSource(SourceBit),
    ToggleApp(String),
    SyncText(String),
    ClearText,
    #[cfg_attr(
        not(test),
        expect(
            dead_code,
            reason = "part of FilterEvent API; tested in filters::tests"
        )
    )]
    ResetScopes,
    ResetAll,
    StepBackEsc,
}

/// Outcome of pressing Escape against [`FilterState`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum EscStep {
    Handled,
    ClosePanel,
}

/// Result returned by [`FilterState::apply`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct FilterTransition {
    pub(crate) changed: bool,
    pub(crate) esc: Option<EscStep>,
}

impl FilterState {
    /// Applies a single [`FilterEvent`] and reports whether state changed and any Escape outcome.
    pub(crate) fn apply(&mut self, event: FilterEvent) -> FilterTransition {
        let before = self.clone();
        let mut esc = None;
        match event {
            FilterEvent::SetKind(tab) => {
                if tab != FilterTab::All && self.kind == tab {
                    self.kind = FilterTab::All;
                } else {
                    self.kind = tab;
                }
            }
            FilterEvent::StepKind {
                forward,
                saved_count,
            } => {
                self.kind = if forward {
                    self.kind.next_in(saved_count)
                } else {
                    self.kind.prev_in(saved_count)
                };
            }
            FilterEvent::ToggleTime(scope) => {
                if self.time == scope {
                    self.time = TimeScope::Any;
                } else {
                    self.time = scope;
                }
            }
            FilterEvent::ToggleActor(actor) => {
                if self.actor == actor {
                    self.actor = ActorScope::Any;
                } else {
                    self.actor = actor;
                }
            }
            FilterEvent::ToggleSource(bit) => {
                self.sources.toggle(bit);
            }
            FilterEvent::ToggleApp(name) => {
                let trimmed = name.trim();
                if !trimmed.is_empty() {
                    if self
                        .app
                        .as_deref()
                        .is_some_and(|cur| cur.eq_ignore_ascii_case(trimmed))
                    {
                        self.app = None;
                    } else {
                        self.app = Some(trimmed.to_owned());
                    }
                }
            }
            FilterEvent::SyncText(text) => {
                self.text = text;
            }
            FilterEvent::ClearText => {
                self.text.clear();
            }
            FilterEvent::ResetScopes => {
                self.clear_scopes();
            }
            FilterEvent::ResetAll => {
                *self = Self::default();
            }
            FilterEvent::StepBackEsc => {
                if !self.text.is_empty() {
                    self.text.clear();
                    esc = Some(EscStep::Handled);
                } else if self.has_scopes() {
                    self.clear_scopes();
                    esc = Some(EscStep::Handled);
                } else if self.kind != FilterTab::All {
                    self.kind = FilterTab::All;
                    esc = Some(EscStep::Handled);
                } else {
                    esc = Some(EscStep::ClosePanel);
                }
            }
        }
        FilterTransition {
            changed: *self != before,
            esc,
        }
    }

    fn clear_scopes(&mut self) {
        self.time = TimeScope::Any;
        self.actor = ActorScope::Any;
        self.sources.clear();
        self.app = None;
    }

    /// Returns `true` when any Row 2 scope filter (`time`, `actor`, `sources`, `app`) is active.
    #[must_use]
    pub(crate) fn has_scopes(&self) -> bool {
        self.time != TimeScope::Any
            || self.actor != ActorScope::Any
            || !self.sources.is_empty()
            || self.app.is_some()
    }

    /// Returns `true` when any filter, scope, or non-whitespace search text narrows results.
    #[must_use]
    pub(crate) fn is_narrowed(&self) -> bool {
        self.kind != FilterTab::All || self.has_scopes() || !self.text.trim().is_empty()
    }

    /// Short human-readable labels for active Row 2 scope filters (excluding `kind`).
    #[must_use]
    pub(crate) fn scope_labels(&self) -> Vec<String> {
        let mut labels = Vec::new();
        if let Some(time) = self.time.label() {
            labels.push(time.to_owned());
        }
        if let Some(actor) = self.actor.label() {
            labels.push(actor.to_owned());
        }
        for bit in [SourceBit::Web, SourceBit::OtherDevice] {
            if self.sources.contains(bit) {
                labels.push(bit.label().to_owned());
            }
        }
        if let Some(app) = &self.app {
            labels.push(format!("In {app}"));
        }
        labels
    }

    /// Short human-readable labels for active non-text filters, for empty-state messaging.
    #[must_use]
    pub(crate) fn summary_labels(&self) -> Vec<String> {
        let mut labels = Vec::new();
        if self.kind != FilterTab::All {
            labels.push(self.kind.label().to_owned());
        }
        labels.extend(self.scope_labels());
        labels
    }

    /// Compiles this filter state and its typed query text into a [`ParsedQuery`].
    #[must_use]
    pub(crate) fn compile(&self, local: &LocalTime<'_>) -> ParsedQuery {
        let mut parsed = ParsedQuery::parse_local(&self.text, local);
        if self.kind == FilterTab::Saved {
            parsed.saved_only = true;
        } else if parsed.kind.is_none() {
            parsed.kind = self.kind.content_kind();
        }
        if parsed.after_ms.is_none() {
            match self.time {
                TimeScope::Any => {}
                TimeScope::Today => {
                    parsed.after_ms = ParsedQuery::parse_local("after:today", local).after_ms;
                }
                TimeScope::Week => {
                    parsed.after_ms = ParsedQuery::parse_local("after:7d", local).after_ms;
                }
            }
        }
        // ActorScope is mutually exclusive and compiles as AND predicates; explicit typed
        // `from:me` / `from:agent` in `text` wins over the pill.
        if !parsed.human_only && !parsed.agent_only {
            match self.actor {
                ActorScope::Any => {}
                ActorScope::Me => parsed.human_only = true,
                ActorScope::Agent => parsed.agent_only = true,
            }
        }
        parsed.sources = parsed.sources.union(self.sources.to_source_filter());
        if parsed.app.is_none()
            && let Some(app) = &self.app
        {
            parsed.app = Some(app.to_ascii_lowercase());
        }
        parsed
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW_MS: u64 = 1_766_586_000_000; // 2025-12-24T14:20:00Z

    fn local<'a>(now_ms: u64, offset_fn: &'a dyn Fn(i64) -> i64) -> LocalTime<'a> {
        LocalTime {
            now_ms,
            utc_offset_at: offset_fn,
        }
    }

    #[test]
    fn source_mask_toggles_via_xor_and_builds_union_without_agent() {
        let mut mask = SourceMask::default();
        assert!(mask.is_empty());
        mask.toggle(SourceBit::Web);
        assert!(mask.contains(SourceBit::Web));
        assert!(!mask.contains(SourceBit::OtherDevice));
        mask.toggle(SourceBit::OtherDevice);
        let sf = mask.to_source_filter();
        assert!(sf.web && !sf.agent && sf.other_device);
        // Toggling again turns off cleanly with no duplicates.
        mask.toggle(SourceBit::Web);
        assert!(!mask.contains(SourceBit::Web));
        assert!(mask.contains(SourceBit::OtherDevice));
        mask.clear();
        assert!(mask.is_empty());
    }

    #[test]
    fn actor_scope_is_mutually_exclusive_and_ands_with_sources() {
        let zero = |_s: i64| 0i64;
        let loc = local(NOW_MS, &zero);

        let mut state = FilterState::default();
        assert_eq!(state.actor, ActorScope::Any);

        // Me toggles on.
        assert!(
            state
                .apply(FilterEvent::ToggleActor(ActorScope::Me))
                .changed
        );
        assert_eq!(state.actor, ActorScope::Me);
        state.apply(FilterEvent::ToggleSource(SourceBit::OtherDevice));

        let parsed = state.compile(&loc);
        assert!(parsed.human_only);
        assert!(!parsed.agent_only);
        assert!(parsed.sources.other_device);
        assert!(!parsed.sources.agent);
        assert_eq!(state.summary_labels(), vec!["Me", "Other device"]);

        // Switching to Agent replaces Me cleanly.
        assert!(
            state
                .apply(FilterEvent::ToggleActor(ActorScope::Agent))
                .changed
        );
        assert_eq!(state.actor, ActorScope::Agent);
        let parsed = state.compile(&loc);
        assert!(!parsed.human_only);
        assert!(parsed.agent_only);
        assert!(parsed.sources.other_device);
        assert_eq!(state.summary_labels(), vec!["Agents", "Other device"]);

        // Clicking active Agent toggles back to Any.
        assert!(
            state
                .apply(FilterEvent::ToggleActor(ActorScope::Agent))
                .changed
        );
        assert_eq!(state.actor, ActorScope::Any);
        let parsed = state.compile(&loc);
        assert!(!parsed.human_only);
        assert!(!parsed.agent_only);
        assert!(parsed.sources.other_device);

        // Typed token overrides actor pill identically.
        state.apply(FilterEvent::ToggleActor(ActorScope::Me));
        state.apply(FilterEvent::SyncText("from:agent".to_owned()));
        let parsed = state.compile(&loc);
        assert!(!parsed.human_only);
        assert!(parsed.agent_only);
    }

    #[test]
    fn set_kind_and_step_kind_behave_cleanly() {
        let mut state = FilterState::default();
        assert!(!state.is_narrowed());

        let t = state.apply(FilterEvent::SetKind(FilterTab::Code));
        assert!(t.changed);
        assert_eq!(state.kind, FilterTab::Code);
        assert!(state.is_narrowed());

        // Clicking an already-active non-All tab resets to All.
        let t = state.apply(FilterEvent::SetKind(FilterTab::Code));
        assert!(t.changed);
        assert_eq!(state.kind, FilterTab::All);

        // Clicking All while already All is a no-op.
        let t = state.apply(FilterEvent::SetKind(FilterTab::All));
        assert!(!t.changed);

        // StepKind cycles forward and backward respecting saved_count.
        state.apply(FilterEvent::StepKind {
            forward: true,
            saved_count: 2,
        });
        assert_eq!(state.kind, FilterTab::Saved);
        state.apply(FilterEvent::StepKind {
            forward: false,
            saved_count: 2,
        });
        assert_eq!(state.kind, FilterTab::All);
        state.apply(FilterEvent::StepKind {
            forward: true,
            saved_count: 0,
        });
        assert_eq!(state.kind, FilterTab::Code);
    }

    #[test]
    fn time_and_day_scopes_toggle_and_mutually_exclude() {
        let mut state = FilterState::default();
        assert!(
            state
                .apply(FilterEvent::ToggleTime(TimeScope::Today))
                .changed
        );
        assert_eq!(state.time, TimeScope::Today);

        // Switching to Week replaces Today cleanly.
        assert!(
            state
                .apply(FilterEvent::ToggleTime(TimeScope::Week))
                .changed
        );
        assert_eq!(state.time, TimeScope::Week);

        // Toggling active Week turns it off.
        assert!(
            state
                .apply(FilterEvent::ToggleTime(TimeScope::Week))
                .changed
        );
        assert_eq!(state.time, TimeScope::Any);
    }

    #[test]
    fn app_names_with_spaces_toggle_case_insensitively_without_touching_text() {
        let mut state = FilterState {
            text: "invoice".to_owned(),
            ..FilterState::default()
        };
        assert!(
            state
                .apply(FilterEvent::ToggleApp("Brave Browser".to_owned()))
                .changed
        );
        assert_eq!(state.app.as_deref(), Some("Brave Browser"));
        assert_eq!(state.text, "invoice");

        // Case-insensitive toggle off.
        assert!(
            state
                .apply(FilterEvent::ToggleApp("brave browser".to_owned()))
                .changed
        );
        assert_eq!(state.app, None);
        assert_eq!(state.text, "invoice");

        // Switching to another spaced app name.
        state.apply(FilterEvent::ToggleApp("T3 Code".to_owned()));
        assert_eq!(state.app.as_deref(), Some("T3 Code"));
        let zero = |_s: i64| 0i64;
        let compiled = state.compile(&local(NOW_MS, &zero));
        assert_eq!(compiled.app.as_deref(), Some("t3 code"));
        assert_eq!(compiled.highlight_terms(), vec!["invoice"]);
    }

    #[test]
    fn compiles_today_actor_and_sources_without_mutating_text() {
        let mut state = FilterState::default();
        state.apply(FilterEvent::ToggleTime(TimeScope::Today));
        state.apply(FilterEvent::ToggleActor(ActorScope::Agent));
        state.apply(FilterEvent::ToggleSource(SourceBit::Web));
        state.apply(FilterEvent::ToggleSource(SourceBit::OtherDevice));
        assert_eq!(state.text, "");

        let zero = |_s: i64| 0i64;
        let loc = local(NOW_MS, &zero);
        let parsed = state.compile(&loc);
        assert_eq!(
            parsed.after_ms,
            ParsedQuery::parse_local("after:today", &loc).after_ms
        );
        assert!(parsed.before_ms.is_none());
        assert!(parsed.agent_only);
        assert!(!parsed.human_only);
        assert!(parsed.sources.web);
        assert!(!parsed.sources.agent);
        assert!(parsed.sources.other_device);
        assert_eq!(
            state.summary_labels(),
            vec!["Today", "Agents", "Web", "Other device"]
        );
    }

    #[test]
    fn compiles_typed_overrides_and_saved_tab() {
        let zero = |_s: i64| 0i64;
        let loc = local(NOW_MS, &zero);

        let mut state = FilterState::default();
        // Explicit typed `app:`, `type:`, and `from:agent` win over defaults while sources union.
        state.apply(FilterEvent::SetKind(FilterTab::Links));
        state.apply(FilterEvent::ToggleApp("Zed".to_owned()));
        state.apply(FilterEvent::ToggleSource(SourceBit::Web));
        state.apply(FilterEvent::SyncText(
            "type:code app:safari from:agent".to_owned(),
        ));
        let parsed = state.compile(&loc);
        assert_eq!(parsed.kind, Some(shelf_protocol::ContentKind::Code));
        assert_eq!(parsed.app.as_deref(), Some("safari"));
        assert!(parsed.sources.web);
        assert!(parsed.agent_only);

        // Saved tab sets saved_only.
        state.apply(FilterEvent::SetKind(FilterTab::Saved));
        let parsed = state.compile(&loc);
        assert!(parsed.saved_only);
    }

    #[test]
    fn week_scope_matches_after_7d() {
        let zero = |_s: i64| 0i64;
        let loc = local(NOW_MS, &zero);
        let mut state = FilterState::default();
        state.apply(FilterEvent::ToggleTime(TimeScope::Week));
        let parsed = state.compile(&loc);
        assert_eq!(
            parsed.after_ms,
            ParsedQuery::parse_local("after:7d", &loc).after_ms
        );
        assert_eq!(state.summary_labels(), vec!["7 days"]);
    }

    #[test]
    fn esc_unwinds_text_then_scopes_then_kind_then_closes_panel() {
        let mut state = FilterState::default();
        state.apply(FilterEvent::SetKind(FilterTab::Images));
        state.apply(FilterEvent::ToggleTime(TimeScope::Today));
        state.apply(FilterEvent::ToggleActor(ActorScope::Me));
        state.apply(FilterEvent::ToggleSource(SourceBit::Web));
        state.apply(FilterEvent::ToggleApp("Brave Browser".to_owned()));
        state.apply(FilterEvent::SyncText("diagram".to_owned()));

        // 1. Clears text first.
        let t = state.apply(FilterEvent::StepBackEsc);
        assert_eq!(t.esc, Some(EscStep::Handled));
        assert!(t.changed);
        assert_eq!(state.text, "");
        assert!(state.has_scopes());
        assert_eq!(state.kind, FilterTab::Images);

        // 2. Clears scopes next, keeping kind.
        let t = state.apply(FilterEvent::StepBackEsc);
        assert_eq!(t.esc, Some(EscStep::Handled));
        assert!(t.changed);
        assert!(!state.has_scopes());
        assert_eq!(state.actor, ActorScope::Any);
        assert_eq!(state.kind, FilterTab::Images);

        // 3. Resets kind to All.
        let t = state.apply(FilterEvent::StepBackEsc);
        assert_eq!(t.esc, Some(EscStep::Handled));
        assert!(t.changed);
        assert_eq!(state.kind, FilterTab::All);

        // 4. Closes panel once nothing remains.
        let t = state.apply(FilterEvent::StepBackEsc);
        assert_eq!(t.esc, Some(EscStep::ClosePanel));
        assert!(!t.changed);
    }

    #[test]
    fn reset_scopes_and_reset_all_and_clear_text() {
        let mut state = FilterState::default();
        state.apply(FilterEvent::SetKind(FilterTab::Code));
        state.apply(FilterEvent::ToggleTime(TimeScope::Week));
        state.apply(FilterEvent::ToggleActor(ActorScope::Agent));
        state.apply(FilterEvent::ToggleApp("Zed".to_owned()));
        state.apply(FilterEvent::SyncText("search".to_owned()));

        state.apply(FilterEvent::ResetScopes);
        assert!(!state.has_scopes());
        assert_eq!(state.actor, ActorScope::Any);
        assert_eq!(state.kind, FilterTab::Code);
        assert_eq!(state.text, "search");

        state.apply(FilterEvent::ClearText);
        assert_eq!(state.text, "");
        assert_eq!(state.kind, FilterTab::Code);

        state.apply(FilterEvent::ToggleTime(TimeScope::Today));
        state.apply(FilterEvent::ResetAll);
        assert_eq!(state, FilterState::default());
        assert!(!state.is_narrowed());
    }

    #[test]
    fn scope_labels_omits_kind_and_preserves_scope_order() {
        let mut state = FilterState::default();
        assert!(state.scope_labels().is_empty());

        state.apply(FilterEvent::SetKind(FilterTab::Code));
        assert!(state.scope_labels().is_empty());
        assert_eq!(state.summary_labels(), vec!["Code"]);

        state.apply(FilterEvent::ToggleTime(TimeScope::Week));
        state.apply(FilterEvent::ToggleActor(ActorScope::Agent));
        state.apply(FilterEvent::ToggleSource(SourceBit::Web));
        state.apply(FilterEvent::ToggleSource(SourceBit::OtherDevice));
        state.apply(FilterEvent::ToggleApp("Brave Browser".to_owned()));

        assert_eq!(
            state.scope_labels(),
            vec![
                "7 days",
                "Agents",
                "Web",
                "Other device",
                "In Brave Browser"
            ]
        );
        assert_eq!(
            state.summary_labels(),
            vec![
                "Code",
                "7 days",
                "Agents",
                "Web",
                "Other device",
                "In Brave Browser"
            ]
        );
    }
}
