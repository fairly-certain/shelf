//! What Shelf draws: one bar for finding, one strip of clips, and a preview above them.

mod card;
mod menu;
mod preview;
mod river;
mod settings;
mod stack;

use std::borrow::Cow;

use rune::{
    Color, Cx, El, InputMode, IntoTextStr, LiveRegion, Mods, SystemMaterial, TextStyle, Tx, col,
    row, text, text_input,
};

use crate::filters::{ActorScope, FilterEvent, SourceBit, TimeScope, format_day_label};
use crate::menu::CardMenu;
use crate::model::FilterTab;
use crate::notice::Notice;
use crate::state::{Panel, ShelfState, ViewMode};
use crate::theme::{
    APART, BADGE_DOT, BAR_HEIGHT, CARD_GAP, CARD_READING_WIDTH, CHIP_HEIGHT, CHIP_PAD_X,
    CONTROL_RADIUS, DIVIDER_HEIGHT, EDGE, HAIRLINE, Look, MEANING_DIVIDER_WIDTH, NEAR,
    PANEL_RADIUS, PREVIEW_ROOM, RING, RING_GAP, SCOPE_BAR_HEIGHT, SEARCH_PAD, SEARCH_SHARE,
    SEARCH_WIDTH, SESSION_DIVIDER_WIDTH, SESSION_GAP_MS, SHELF_HEIGHT, SNUG, STRIP_FADE, TIGHT,
    format_count, format_span, pill,
};

pub(super) const fn should_show_session_gap(prev_ms: u64, curr_ms: u64) -> bool {
    prev_ms > 0 && curr_ms > 0 && prev_ms.saturating_sub(curr_ms) >= SESSION_GAP_MS
}

fn words(content: impl IntoTextStr, style: TextStyle, color: Color) -> El {
    text(content).font(style).color(color)
}

/// A word that can be pressed.
fn word_button(key: &str, label: &str, color: Color, look: &Look) -> El {
    row()
        .key(key)
        .label(label)
        .h(look.with_text(BAR_HEIGHT))
        .px(NEAR)
        .radius(CONTROL_RADIUS)
        .center()
        .focusable(true)
        .press_on_return()
        .hover_fill(look.p.control_hover)
        .press_fill(look.p.control)
        .child(words(label, look.body(), color).a11y_hidden())
}

/// A compact pill-style scope toggle inside Row 2 (`scope-bar`).
fn scope_button(key: &str, label: &str, active: bool, look: &Look) -> El {
    let p = look.p;
    let color = if active { p.accent } else { p.secondary };
    let style = if active {
        look.detail_strong()
    } else {
        look.detail()
    };
    let mut btn = row()
        .key(key)
        .label(label)
        .h(look.with_text(SCOPE_BAR_HEIGHT))
        .px(CHIP_PAD_X)
        .radius(CONTROL_RADIUS)
        .center()
        .focusable(true)
        .press_on_return()
        .hover_fill(p.control_hover)
        .press_fill(p.control)
        .child(words(label, style, color).a11y_hidden());
    if active {
        btn = btn.fill(p.control).border(HAIRLINE, p.accent);
    }
    btn
}

fn scope_divider(look: &Look) -> El {
    rune::el()
        .w(HAIRLINE)
        .h(look.with_text(DIVIDER_HEIGHT))
        .mx(SNUG)
        .fill(look.p.session_rule)
        .a11y_hidden()
}

pub(crate) fn view(s: &ShelfState, cx: &mut Cx<ShelfState>) -> El {
    // Clicking a button leaves the caret in the search box, so typing always searches.
    cx.keyboard_focus_only();
    let look = Look::read(cx);
    let p = look.p;
    let mut panel = col()
        .key("shelf-root")
        .w_full()
        .h_full()
        .justify_end()
        .radius(PANEL_RADIUS)
        .fill(p.panel)
        .border(HAIRLINE, p.panel_edge)
        // Selecting, searching and opening things land on the next frame. Nothing here fades.
        .instant_changes();
    if look.see_through {
        panel = panel.system_material(SystemMaterial::Popover);
    }
    if s.panel == Panel::NoticeBar {
        return panel.justify_center().child(notice_bar(s, &look));
    }
    if s.view_mode == ViewMode::Stack && !s.settings_open {
        return panel.justify_start().child(stack::view(s, &look));
    }

    let previewed = s.preview_open.then(|| s.list.selected_card()).flatten();
    let room = cx.window_height() - SHELF_HEIGHT;
    let has_room = room >= PREVIEW_ROOM;
    let mut shelf = col()
        .key("shelf")
        .w_full()
        .h(SHELF_HEIGHT)
        .pt(APART)
        .pb(APART - RING - RING_GAP);
    if let Some(card) = previewed
        && has_room
    {
        let pane_h = s
            .desired_preview_pane_height(card, look.with_text(1.0))
            .min(room);
        panel = panel.child(preview::pane(s, card, &look).h(pane_h).pt(EDGE));
    }
    shelf = if s.settings_open {
        shelf
            .child(settings::bar(&look))
            .child(settings::body(s, &look))
    } else if let Some(card) = previewed
        && !has_room
    {
        shelf
            .child(bar(s, &look))
            .child(preview::pane(s, card, &look).grow(1.0).pt(APART - RING))
    } else if s.view_mode == ViewMode::River {
        shelf
            .child(bar(s, &look))
            .child(scope_bar(s, &look))
            .child(river::body(s, look))
    } else {
        shelf
            .child(bar(s, &look))
            .child(scope_bar(s, &look))
            .child(strip(s, look))
    };
    panel = panel.child(shelf);
    if let Some(menu) = &s.menu {
        panel = panel.children(menu::over(menu, cx.window_size(), &look));
    }
    panel
}

/// The one line shown after the shelf has gone.
fn notice_bar(s: &ShelfState, look: &Look) -> El {
    let mut bar = row().key("notice-bar").w_full().px(EDGE).center_y();
    if let Some(notice) = &s.notice {
        bar = bar.child(notice_line(notice, look));
    }
    bar
}

fn notice_line(notice: &Notice, look: &Look) -> El {
    let mut line = row()
        .key("notice")
        .grow(1.0)
        .shrink()
        .center_y()
        .gap(NEAR)
        .child(
            words(notice.text(), look.body(), look.p.text)
                .live_region(LiveRegion::Polite)
                .shrink()
                .truncate(),
        );
    if let Some(action) = notice.action() {
        line = line.child(
            word_button("notice-action", action, look.p.accent, look)
                .on_press(ShelfState::open_accessibility_settings),
        );
    }
    line
}

/// A device asking to share this history.
fn pairing_line(peer: &shelf_sync::PairingRequest, look: &Look) -> El {
    let answer = |key: &str, label: &str, color, allow| {
        let id = peer.endpoint_id.clone();
        word_button(key, label, color, look)
            .label(format!("{label} {}", peer.name))
            .on_press(move |st: &mut ShelfState| st.answer_pairing(id.clone(), allow))
    };
    row()
        .key("pairing")
        .grow(1.0)
        .shrink()
        .center_y()
        .gap(SNUG)
        .child(
            words(
                format!(
                    "{} wants to share clips. Its code is {}.",
                    peer.name, peer.code
                ),
                look.body(),
                look.p.text,
            )
            .live_region(LiveRegion::Polite)
            .shrink()
            .truncate(),
        )
        .child(answer("allow", "Allow", look.p.accent, true))
        .child(answer("refuse", "Refuse", look.p.secondary, false))
}

fn bar(s: &ShelfState, look: &Look) -> El {
    let p = look.p;
    let search = search_well(s, "strip", look);

    // A message takes the filters' place for as long as it lasts, so nothing else has to move.
    let middle = if let Some(notice) = &s.notice {
        notice_line(notice, look)
    } else if let Some(peer) = s.pairing.first() {
        pairing_line(peer, look)
    } else {
        filters(s, look)
    };
    let mut right = row().shrink().gap(SNUG).center_y();
    if let Some(summary) = result_summary(s) {
        right = right.child(
            words(summary, look.detail(), p.tertiary)
                .shrink()
                .truncate(),
        );
    }
    let next_mode = s.view_mode.next();
    let mode_label = format!("Switch to {} view", next_mode.label());
    let mode_btn = row()
        .key("view-mode")
        .label(mode_label)
        .h(look.with_text(BAR_HEIGHT))
        .px(TIGHT)
        .radius(CONTROL_RADIUS)
        .center()
        .focusable(true)
        .press_on_return()
        .hover_fill(p.control_hover)
        .press_fill(p.control)
        .on_press(ShelfState::cycle_view_mode)
        .child(words(s.view_mode.label(), look.body(), p.secondary).a11y_hidden());
    let needs_attention = !s.accessibility_granted || !s.pairing.is_empty();
    let mut settings_btn = row()
        .key("settings")
        .label("Settings")
        .h(look.with_text(BAR_HEIGHT))
        .px(NEAR)
        .gap(SNUG)
        .radius(CONTROL_RADIUS)
        .center()
        .focusable(true)
        .press_on_return()
        .hover_fill(p.control_hover)
        .press_fill(p.control)
        .on_press(ShelfState::toggle_settings)
        .child(words("Settings", look.body(), p.secondary).a11y_hidden());
    if needs_attention {
        settings_btn = settings_btn.child(
            rune::el()
                .size(BADGE_DOT, BADGE_DOT)
                .radius(pill(BADGE_DOT))
                .fill(p.accent)
                .a11y_hidden(),
        );
    }
    right = right.child(mode_btn).child(settings_btn);
    row()
        .key("bar")
        .w_full()
        .h(look.with_text(BAR_HEIGHT))
        // Words that can be pressed have room around them. Take it back at the right edge.
        .pl(EDGE)
        .pr(EDGE - NEAR)
        .gap(NEAR)
        .center_y()
        .child(search)
        .child(middle)
        .child(right)
}

pub(super) fn search_well(s: &ShelfState, controls: &'static str, look: &Look) -> El {
    let p = look.p;
    let placeholder = match s.total_active {
        0 => "Search".to_owned(),
        1 => "Search 1 clip".to_owned(),
        n => format!("Search {} clips", format_count(n)),
    };
    let mut input = text_input(&s.search_edit, look.body())
        .key("search-input")
        .py(look.with_text(SEARCH_PAD))
        .label("Search clips")
        .controls(controls)
        .grow(1.0)
        .shrink()
        .color(p.text)
        .single_line()
        .no_focus_ring()
        .input_mode(InputMode::Search)
        .placeholder(placeholder, p.tertiary)
        .on_edit(|st: &mut ShelfState| &mut st.search_edit)
        .on_input_change(ShelfState::search_if_edited);
    let menu_entry = s.menu.as_ref().and_then(CardMenu::lit_action);
    if let Some(action) = menu_entry {
        input = input.active_descendant(action.key());
    } else if let Some(id) = s.list.selected() {
        input = input.active_descendant(id.to_string());
    }
    let mut well = row()
        .key("search")
        .w(look.with_text(SEARCH_WIDTH))
        .max_w_frac(SEARCH_SHARE)
        .h(look.with_text(BAR_HEIGHT))
        .pl(NEAR)
        .pr(SNUG)
        .gap(SNUG)
        .radius(CONTROL_RADIUS)
        .fill(p.search_well)
        .border(HAIRLINE, p.card_edge)
        .center_y()
        .child(words("⌕", look.body(), p.tertiary).a11y_hidden())
        .child(input);
    if !s.search_edit.text.is_empty() {
        well = well.child(
            row()
                .key("clear-search")
                .label("Clear search")
                .size(look.with_text(CHIP_HEIGHT), look.with_text(CHIP_HEIGHT))
                .radius(CONTROL_RADIUS)
                .center()
                .focusable(true)
                .press_on_return()
                .hover_fill(p.control_hover)
                .press_fill(p.control)
                .on_press(|st: &mut ShelfState, tx: &mut Tx| {
                    st.clear_search(tx);
                    tx.focus("search-input", false);
                })
                .child(words("×", look.body(), p.secondary).a11y_hidden()),
        );
    }
    well
}

fn result_summary(s: &ShelfState) -> Option<String> {
    if s.filters.is_narrowed() {
        let matched = s.match_count.unwrap_or_else(|| s.list.len()) as u64;
        let mut out = if s.total_active > 0 {
            format!(
                "{} of {}",
                format_count(matched),
                format_count(s.total_active)
            )
        } else {
            format_count(matched)
        };
        if let (Some(oldest), Some(newest)) = (s.match_oldest_ms, s.match_newest_ms) {
            out.push_str(" · ");
            out.push_str(&format_span(oldest, newest));
        }
        Some(out)
    } else if s.total_active > 0 {
        Some(format_count(s.total_active))
    } else {
        None
    }
}

fn filters(s: &ShelfState, look: &Look) -> El {
    let p = look.p;
    let mut tabs = row()
        .key("filters")
        .role("tablist")
        .label("Show")
        .center_y();
    for tab in FilterTab::visible_tabs(s.saved_count, s.filters.kind) {
        let chosen = s.filters.kind == tab;
        let color = if chosen { p.text } else { p.secondary };
        let mut word = word_button(tab.label(), tab.label(), color, look)
            .role("tab")
            .checked(chosen)
            // Tab steps through these already.
            .tab_index(-1)
            .on_press(move |st: &mut ShelfState, tx: &mut Tx| {
                st.dispatch_filter(FilterEvent::SetKind(tab), tx);
            });
        if chosen {
            word = word.fill(p.control);
        }
        tabs = tabs.child(word);
    }
    row()
        .key("filter-scroll")
        .grow(1.0)
        .shrink()
        .scroll_x()
        .scroll_edge_fade(STRIP_FADE)
        .center_y()
        .child(tabs)
}

fn scope_bar(s: &ShelfState, look: &Look) -> El {
    let p = look.p;
    let f = &s.filters;
    let mut scopes = row().key("scope-filters").gap(SNUG).center_y();

    // Time group.
    scopes = scopes
        .child(
            scope_button("scope-today", "Today", f.time == TimeScope::Today, look).on_press(
                |st: &mut ShelfState, tx: &mut Tx| {
                    st.dispatch_filter(FilterEvent::ToggleTime(TimeScope::Today), tx);
                    tx.focus("search-input", false);
                },
            ),
        )
        .child(
            scope_button("scope-week", "7 days", f.time == TimeScope::Week, look).on_press(
                |st: &mut ShelfState, tx: &mut Tx| {
                    st.dispatch_filter(FilterEvent::ToggleTime(TimeScope::Week), tx);
                    tx.focus("search-input", false);
                },
            ),
        );

    scopes = scopes.child(scope_divider(look));

    // Mutually exclusive actor scope (AND predicate).
    scopes = scopes
        .child(
            scope_button("scope-me", "Me", f.actor == ActorScope::Me, look).on_press(
                |st: &mut ShelfState, tx: &mut Tx| {
                    st.dispatch_filter(FilterEvent::ToggleActor(ActorScope::Me), tx);
                    tx.focus("search-input", false);
                },
            ),
        )
        .child(
            scope_button("scope-agents", "Agents", f.actor == ActorScope::Agent, look).on_press(
                |st: &mut ShelfState, tx: &mut Tx| {
                    st.dispatch_filter(FilterEvent::ToggleActor(ActorScope::Agent), tx);
                    tx.focus("search-input", false);
                },
            ),
        );

    scopes = scopes.child(scope_divider(look));

    // Source union group (OR predicate, strictly Web and Other device).
    scopes = scopes.child(
        scope_button("scope-web", "Web", f.sources.contains(SourceBit::Web), look).on_press(
            |st: &mut ShelfState, tx: &mut Tx| {
                st.dispatch_filter(FilterEvent::ToggleSource(SourceBit::Web), tx);
                tx.focus("search-input", false);
            },
        ),
    );
    let show_other_device = !s.peers.is_empty()
        || s.has_other_device_clips
        || f.sources.contains(SourceBit::OtherDevice);
    if show_other_device {
        scopes = scopes.child(
            scope_button(
                "scope-other-device",
                "Other device",
                f.sources.contains(SourceBit::OtherDevice),
                look,
            )
            .on_press(|st: &mut ShelfState, tx: &mut Tx| {
                st.dispatch_filter(FilterEvent::ToggleSource(SourceBit::OtherDevice), tx);
                tx.focus("search-input", false);
            }),
        );
    }

    // Current app toggle.
    let app_name = f
        .app
        .as_deref()
        .or(s.invoked_app_name.as_deref())
        .filter(|a| !a.is_empty());
    if let Some(app) = app_name {
        let app_owned = app.to_owned();
        let active = f
            .app
            .as_deref()
            .is_some_and(|cur| cur.eq_ignore_ascii_case(app));
        let label = format!("In {app}");
        scopes = scopes.child(scope_divider(look)).child(
            scope_button("scope-app", &label, active, look).on_press(
                move |st: &mut ShelfState, tx: &mut Tx| {
                    st.dispatch_filter(FilterEvent::ToggleApp(app_owned.clone()), tx);
                    tx.focus("search-input", false);
                },
            ),
        );
    }

    // Active River day pill.
    if let Some(day) = f.day.clone() {
        let short = format_day_label(&day);
        let text_label = format!("{short} ×");
        let spoken = format!("Remove date filter {short}");
        scopes = scopes.child(scope_divider(look)).child(
            scope_button("scope-day", &text_label, true, look)
                .label(spoken)
                .on_press(move |st: &mut ShelfState, tx: &mut Tx| {
                    st.dispatch_filter(FilterEvent::ToggleDay(day.clone()), tx);
                    tx.focus("search-input", false);
                }),
        );
    }

    let mut row_el = row()
        .key("scope-bar")
        .w_full()
        .h(look.with_text(SCOPE_BAR_HEIGHT))
        .mt(SNUG)
        .pl(EDGE)
        .pr(EDGE - NEAR)
        .gap(NEAR)
        .center_y()
        .child(
            row()
                .key("scope-scroll")
                .grow(1.0)
                .shrink()
                .scroll_x()
                .scroll_edge_fade(STRIP_FADE)
                .center_y()
                .child(scopes),
        );
    if let Some(waiter_line) = s.active_waiter_line() {
        row_el = row_el.child(
            words(waiter_line, look.detail(), p.tertiary)
                .key("active-waiter")
                .shrink()
                .truncate(),
        );
    }
    if f.is_narrowed() {
        row_el = row_el.child(
            row()
                .key("scope-reset")
                .label("Reset filters")
                .h(look.with_text(SCOPE_BAR_HEIGHT))
                .px(NEAR)
                .radius(CONTROL_RADIUS)
                .center()
                .focusable(true)
                .press_on_return()
                .hover_fill(p.control_hover)
                .press_fill(p.control)
                .on_press(|st: &mut ShelfState, tx: &mut Tx| {
                    st.dispatch_filter(FilterEvent::ResetAll, tx);
                    tx.focus("search-input", false);
                })
                .child(words("Reset", look.detail(), p.secondary).a11y_hidden()),
        );
    }
    row_el
}

fn strip(s: &ShelfState, look: Look) -> El {
    let around_ring = RING + RING_GAP;
    if s.list.is_empty() {
        return col()
            .key("empty")
            .w_full()
            .grow(1.0)
            .px(EDGE)
            .pt(EDGE)
            .gap(SNUG)
            .children(nothing_here(s, &look));
    }
    row()
        .key("strip")
        .role("listbox")
        .label("Clips")
        .w_full()
        .grow(1.0)
        .min_h(0.0)
        .mt(APART - NEAR)
        .scroll_x()
        .scroll_x_wheel(true)
        .scroll_margin(EDGE + STRIP_FADE)
        .scroll_edge_fade(STRIP_FADE)
        .child(
            row()
                .key("cards")
                .h_full()
                .px(EDGE)
                .py(around_ring)
                .gap(CARD_GAP)
                .virtual_cols(
                    s.list.len(),
                    CARD_READING_WIDTH,
                    |st: &ShelfState, i| Cow::Owned(st.list.slots()[i].id.to_string()),
                    move |st: &ShelfState, i| card::card(st, i, look),
                )
                .virtual_row_heights(move |st: &ShelfState, i| {
                    let slots = st.list.slots();
                    let meaning_div = st.list.meaning_divider();
                    let gap = if meaning_div == Some(i) {
                        look.with_text(MEANING_DIVIDER_WIDTH) + CARD_GAP
                    } else if meaning_div.is_some_and(|d| i > d) {
                        0.0
                    } else if i > 0
                        && should_show_session_gap(slots[i - 1].recency_ms, slots[i].recency_ms)
                    {
                        SESSION_DIVIDER_WIDTH + CARD_GAP
                    } else {
                        0.0
                    };
                    gap + look.card_width(slots[i].width)
                })
                .virtual_rows_version(s.list.order_version())
                .virtual_rows_append_only()
                .on_visible_rows(|st: &mut ShelfState, range| {
                    st.on_visible(range);
                    false
                }),
        )
}

/// What to say when there is nothing to show, and the way back.
fn nothing_here(s: &ShelfState, look: &Look) -> Vec<El> {
    let typed = s.filters.text.trim();
    let labels = s.filters.summary_labels();
    let (say, way_out) = if s.is_opening() {
        (
            "Opening your history".to_owned(),
            "The first time after an update, this can take a minute.",
        )
    } else if typed.is_empty() && labels.is_empty() {
        (
            "Nothing copied yet".to_owned(),
            "Copy something anywhere and it shows up here.",
        )
    } else if typed.is_empty() {
        let way = if s.filters.has_scopes() {
            "Esc clears filters."
        } else {
            "Esc shows everything."
        };
        (format!("Nothing matching {}", labels.join(" · ")), way)
    } else if labels.is_empty() {
        (
            format!("Nothing found for “{typed}”"),
            "Esc clears the search.",
        )
    } else {
        (
            format!(
                "Nothing found for “{typed}” matching {}",
                labels.join(" · ")
            ),
            "Esc clears the search.",
        )
    };
    vec![
        words(say, look.body(), look.p.text)
            .live_region(LiveRegion::Polite)
            .truncate(),
        words(way_out, look.body(), look.p.tertiary),
    ]
}

/// Holding ⌘ shows which number pastes which card.
pub(crate) fn on_modifiers(s: &mut ShelfState, mods: Mods, _tx: &mut Tx) {
    let show = mods.cmd && !mods.shift && !mods.alt;
    if show != s.numbers_shown() {
        s.show_numbers(show);
    }
}
