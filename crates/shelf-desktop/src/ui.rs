//! What Shelf draws: one bar for finding, one strip of clips, and a preview above them.

mod card;
mod menu;
mod preview;
mod settings;

use std::borrow::Cow;
use std::rc::Rc;

use rune::{
    Color, Cx, El, InputMode, IntoTextStr, LiveRegion, Mods, Span, SystemMaterial, TextStyle, Tx,
    col, row, text, text_input,
};

use crate::menu::CardMenu;
use crate::model::{FilterTab, SharedSpans};
use crate::notice::Notice;
use crate::state::{Panel, ShelfState};
use crate::theme::{
    APART, BAR_HEIGHT, CARD_GAP, CARD_READING_WIDTH, CONTROL_RADIUS, EDGE, HAIRLINE, Look, NEAR,
    PANEL_RADIUS, PREVIEW_ROOM, RING, RING_GAP, SEARCH_PAD, SEARCH_SHARE, SEARCH_WIDTH,
    SHELF_HEIGHT, SNUG, STRIP_FADE, format_count,
};

fn words(content: impl IntoTextStr, style: TextStyle, color: Color) -> El {
    text(content).font(style).color(color)
}

/// The syntax colours for this theme, or none.
fn spans_for(spans: Option<&SharedSpans>, dark: bool) -> Rc<[Span]> {
    spans.map_or_else(
        || Rc::from([]),
        |(on_dark, on_light)| Rc::clone(if dark { on_dark } else { on_light }),
    )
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

    let previewed = s.preview_open.then(|| s.list.selected_card()).flatten();
    let has_room = cx.window_height() - SHELF_HEIGHT >= PREVIEW_ROOM;
    let mut shelf = col()
        .key("shelf")
        .w_full()
        .h(SHELF_HEIGHT)
        .pt(APART)
        .pb(APART - RING - RING_GAP);
    if let Some(card) = previewed
        && has_room
    {
        panel = panel.child(preview::pane(s, card, &look).pt(EDGE));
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
            .child(preview::pane(s, card, &look).pt(APART - RING))
    } else {
        shelf.child(bar(s, &look)).child(strip(s, look))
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
    let placeholder = match s.total_active {
        0 => "Search".to_owned(),
        1 => "Search 1 clip".to_owned(),
        n => format!("Search {} clips", format_count(n)),
    };
    let mut input = text_input(&s.search_edit, look.body())
        .key("search-input")
        .py(look.with_text(SEARCH_PAD))
        .label("Search clips")
        .controls("strip")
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
    let mut search = row()
        .key("search")
        .w(look.with_text(SEARCH_WIDTH))
        .max_w_frac(SEARCH_SHARE)
        .center_y()
        .child(input);
    if !s.search_edit.text.is_empty() {
        search = search.child(
            word_button("clear-search", "Clear", p.secondary, look).on_press(
                |st: &mut ShelfState, tx: &mut Tx| {
                    st.clear_search(tx);
                    tx.focus("search-input", false);
                },
            ),
        );
    }

    // A message takes the filters' place for as long as it lasts, so nothing else has to move.
    let middle = if let Some(notice) = &s.notice {
        notice_line(notice, look)
    } else if let Some(peer) = s.pairing.first() {
        pairing_line(peer, look)
    } else {
        filters(s, look)
    };
    row()
        .key("bar")
        .w_full()
        .h(look.with_text(BAR_HEIGHT))
        // Words that can be pressed have room around them. Take it back at the right edge.
        .pl(EDGE)
        .pr(EDGE - NEAR)
        .gap(APART)
        .center_y()
        .child(search)
        .child(middle)
        .child(
            word_button("settings", "Settings", p.secondary, look)
                .on_press(ShelfState::toggle_settings),
        )
}

fn filters(s: &ShelfState, look: &Look) -> El {
    let p = look.p;
    let mut tabs = row().key("filters").role("tablist").label("Show");
    for &tab in FilterTab::ALL {
        let chosen = s.active_filter == tab;
        let color = if chosen { p.text } else { p.secondary };
        let mut word = word_button(tab.label(), tab.label(), color, look)
            .role("tab")
            .checked(chosen)
            // Tab steps through these already.
            .tab_index(-1)
            .on_press(move |st: &mut ShelfState, tx: &mut Tx| st.set_filter(tab, tx));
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
        .child(tabs)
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
                    look.card_width(st.list.slots()[i].width)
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
    let filter = s.active_filter;
    let typed = s.search_edit.text.trim();
    let (say, way_out) = match (typed.is_empty(), filter) {
        _ if s.is_opening() => (
            "Opening your history".to_owned(),
            "The first time after an update, this can take a minute.",
        ),
        (true, FilterTab::All) => (
            "Nothing copied yet".to_owned(),
            "Copy something anywhere and it shows up here.",
        ),
        (true, _) => (
            format!("Nothing under {}", filter.label()),
            "Esc shows everything.",
        ),
        (false, FilterTab::All) => (
            format!("Nothing found for “{typed}”"),
            "Esc clears the search.",
        ),
        (false, _) => (
            format!("Nothing found for “{typed}” under {}", filter.label()),
            "Esc clears the search. Tab looks under something else.",
        ),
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
