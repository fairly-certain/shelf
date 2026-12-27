//! Compact vertical Caret Stack view: single-line rows with the selected clip expanded inline.

use std::borrow::Cow;

use rune::{
    Color, El, GrowthSpec, HasPopup, InputMode, LiveRegion, ScrollSpec, SurfaceFit, Tx, col, el,
    row, text_input,
};
use shelf_protocol::ItemDetails;

use super::card::{address_highlighted, icon_of_ref, picture, swatch};
use super::{filters, nothing_here, word_button, words};
use crate::filters::FilterEvent;
use crate::menu::CardMenu;
use crate::model::{CardItem, file_names, isolate_ltr, sanitize_label};
use crate::notice::Notice;
use crate::state::{ShelfState, SpanSlot, SpanTarget};
use crate::theme::{
    APP_ICON, APP_ICON_RADIUS, BADGE_DOT, BAR_HEIGHT, CARD_RADIUS, CHIP_HEIGHT,
    CODE_HANGING_INDENT_COLS, CONTROL_RADIUS, EDGE, HAIRLINE, INSET, Look, MICRO_GAP, NEAR, RING,
    RING_GAP, SCOPE_BAR_HEIGHT, SEARCH_PAD, SNUG, STACK_CARD_INSET, STACK_CODE_LINES,
    STACK_EXPANDED_MAX_HEIGHT, STACK_EXPANDED_SHARE, STACK_LEAD, STACK_ROW_HEIGHT, STACK_WIDTH,
    TEXT_FADE, TIGHT, pill, swatch_fill,
};

pub(super) fn view(s: &ShelfState, window_size: (f32, f32), look: &Look) -> El {
    let (window_width, window_height) = window_size;
    let p = look.p;
    let mut root = col()
        .key("stack-root")
        .w_full()
        .max_w(look.with_text(STACK_WIDTH))
        .h_full()
        .pt(NEAR)
        .pb(NEAR)
        .gap(NEAR)
        .child(stack_bar(s, window_width, look));

    if let Some(notice) = &s.notice {
        root = root.child(stack_notice(notice, look));
    } else if let Some(peer) = s.pairing.first() {
        root = root.child(stack_pairing(peer, look));
    } else {
        root = root.child(row().w_full().px(INSET).child(filters(s, look)));
        if s.filters.has_scopes() {
            root = root.child(stack_scopes(s, look));
        }
    }
    if let Some(waiter_line) = s.active_waiter_line() {
        root = root.child(
            col().w_full().px(INSET).child(
                words(waiter_line, look.detail(), p.tertiary)
                    .key("active-waiter")
                    .w_full()
                    .wrap(),
            ),
        );
    }

    let body = if s.preview_open
        && let Some(card) = s.list.selected_card()
    {
        super::preview::pane(s, card, true, look)
            .grow(1.0)
            .min_h(0.0)
    } else if s.list.is_empty() {
        col()
            .key("empty")
            .w_full()
            .grow(1.0)
            .px(EDGE)
            .pt(EDGE)
            .gap(SNUG)
            .children(nothing_here(s, look))
    } else {
        stack_list(s, window_height, *look)
    };
    col()
        .key("stack-outer")
        .w_full()
        .h_full()
        .items_center()
        .child(root.child(body))
}

fn stack_bar(s: &ShelfState, window_width: f32, look: &Look) -> El {
    let p = look.p;
    let mut input = text_input(&s.search_edit, look.body())
        .key("search-input")
        .py(look.with_text(SEARCH_PAD))
        .label("Search clips")
        .controls("stack-list")
        .grow(1.0)
        .shrink()
        .color(p.text)
        .single_line()
        .no_focus_ring()
        .input_mode(InputMode::Search)
        .placeholder("Search clips", p.tertiary)
        .on_edit(|st: &mut ShelfState| &mut st.search_edit)
        .on_input_change(ShelfState::search_if_edited);
    if let Some(action) = s.menu.as_ref().and_then(CardMenu::lit_action) {
        input = input.active_descendant(action.key());
    } else if let Some(id) = s.list.selected() {
        input = input.active_descendant(id.to_string());
    }
    let mut well = row()
        .key("search")
        .grow(1.0)
        .shrink()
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
    let mut bar = row()
        .key("bar")
        .w_full()
        .min_h(look.with_text(BAR_HEIGHT))
        .pl(INSET)
        .pr(INSET - NEAR)
        .gap(SNUG)
        .center_y()
        .child(well);
    if window_width >= look.with_text(STACK_WIDTH) {
        let next_mode = s.view_mode.next();
        bar = bar.child(
            row()
                .key("view-mode")
                .label(format!("Switch to {} view", next_mode.label()))
                .h(look.with_text(BAR_HEIGHT))
                .px(TIGHT)
                .radius(CONTROL_RADIUS)
                .center()
                .focusable(true)
                .press_on_return()
                .hover_fill(p.control_hover)
                .press_fill(p.control)
                .on_press(ShelfState::cycle_view_mode)
                .child(words(next_mode.label(), look.body(), p.secondary).a11y_hidden()),
        );
    }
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
    if s.settings_attention_page().is_some() {
        settings_btn = settings_btn.child(
            el().size(BADGE_DOT, BADGE_DOT)
                .radius(pill(BADGE_DOT))
                .fill(p.accent)
                .a11y_hidden(),
        );
    }
    bar.child(settings_btn)
}

fn stack_notice(notice: &Notice, look: &Look) -> El {
    let mut line = row()
        .key("notice")
        .w_full()
        .min_h(look.with_text(BAR_HEIGHT))
        .pl(INSET)
        .pr(INSET - NEAR)
        .gap(NEAR)
        .flex_wrap()
        .center_y()
        .child(
            words(notice.text(), look.body(), look.p.text)
                .grow(1.0)
                .shrink()
                .min_w(0.0)
                .wrap()
                .live_region(LiveRegion::Polite),
        );
    if let Some(action) = notice.action() {
        line = line.child(
            word_button("notice-action", action, look.p.accent, look)
                .on_press(ShelfState::open_accessibility_settings),
        );
    }
    line
}

fn stack_pairing(peer: &shelf_sync::PairingRequest, look: &Look) -> El {
    let answer = |key: &str, label: &str, color, allow| {
        let id = peer.endpoint_id.clone();
        word_button(key, label, color, look)
            .label(format!("{label} {}", peer.name))
            .on_press(move |st: &mut ShelfState| st.answer_pairing(id.clone(), allow))
    };
    col()
        .key("pairing")
        .w_full()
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
            .w_full()
            .px(INSET)
            .wrap()
            .live_region(LiveRegion::Polite),
        )
        .child(
            row()
                .w_full()
                .pl(INSET - NEAR)
                .pr(INSET)
                .flex_wrap()
                .gap(SNUG)
                .center_y()
                .child(answer("allow", "Allow", look.p.accent, true))
                .child(answer("refuse", "Refuse", look.p.secondary, false)),
        )
}

fn stack_scopes(s: &ShelfState, look: &Look) -> El {
    let p = look.p;
    let labels = s.filters.scope_labels().join(" · ");
    row()
        .key("stack-scopes")
        .w_full()
        .pl(INSET)
        .pr(INSET - NEAR)
        .gap(NEAR)
        .center_y()
        .child(
            words(labels, look.detail(), p.secondary)
                .grow(1.0)
                .shrink()
                .min_w(0.0)
                .wrap(),
        )
        .child(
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
        )
}

fn stack_list(s: &ShelfState, window_height: f32, look: Look) -> El {
    let row_h = look.with_text(STACK_ROW_HEIGHT);
    let heights_version = (
        s.list.order_version(),
        s.list.selected_index(),
        s.list.meaning_divider(),
        window_height.to_bits(),
    );
    col()
        .key("stack-list")
        .role("listbox")
        .label("Clips")
        .w_full()
        .grow(1.0)
        .min_h(0.0)
        .scroll(ScrollSpec::default())
        .scroll_edge_fade(TEXT_FADE)
        .child(
            col()
                .key("stack-rows")
                .w_full()
                .px(INSET)
                .py(RING + RING_GAP)
                .gap(MICRO_GAP)
                .growth(GrowthSpec::default())
                .virtual_rows(
                    s.list.len(),
                    row_h,
                    |st: &ShelfState, i| Cow::Owned(st.list.slots()[i].id.to_string()),
                    move |st: &ShelfState, i| stack_row(st, i, window_height, look),
                )
                .virtual_row_heights(move |st: &ShelfState, i| {
                    if st.list.meaning_divider() == Some(i) {
                        return None;
                    }
                    let slot = st.list.slots().get(i)?;
                    if st.list.selected() == Some(slot.id) && slot.card.is_some() {
                        return None;
                    }
                    Some(look.with_text(STACK_ROW_HEIGHT))
                })
                .virtual_row_heights_version(heights_version)
                .virtual_rows_version(s.list.order_version())
                .on_visible_rows(|st: &mut ShelfState, range| {
                    st.on_visible(range);
                    false
                }),
        )
}

fn stack_row(s: &ShelfState, at: usize, window_height: f32, look: Look) -> El {
    let slot = &s.list.slots()[at];
    let row_el = match slot.card.as_deref() {
        None => placeholder_row(s, at, slot.id, &look),
        Some(item) if s.list.selected() == Some(slot.id) => expanded_row(
            s,
            at,
            slot.id,
            slot.recency_ms,
            item,
            slot.spans.as_ref(),
            window_height,
            &look,
        ),
        Some(item) => compact_row(s, at, slot.id, slot.recency_ms, item, &look),
    };
    if s.list.meaning_divider() == Some(at) {
        col()
            .w_full()
            .child(meaning_row_divider(&look))
            .child(row_el)
    } else {
        row_el
    }
}

fn placeholder_row(s: &ShelfState, at: usize, id: shelf_protocol::ItemId, look: &Look) -> El {
    row()
        .key(id.to_string())
        .role("option")
        .label("Loading clip")
        .checked(s.list.selected() == Some(id))
        .position_in_set(at + 1, s.list.len())
        .w_full()
        .h(look.with_text(STACK_ROW_HEIGHT))
        .px(NEAR)
        .radius(CONTROL_RADIUS)
        .center_y()
        .child(words("Loading clip", look.detail(), look.p.tertiary).a11y_hidden())
}

fn meaning_row_divider(look: &Look) -> El {
    let p = look.p;
    row()
        .key("meaning-divider")
        .w_full()
        .py(SNUG)
        .gap(NEAR)
        .center_y()
        .a11y_hidden()
        .child(el().h(HAIRLINE).grow(1.0).fill(p.session_rule))
        .child(words("By meaning", look.detail(), p.tertiary))
        .child(el().h(HAIRLINE).grow(1.0).fill(p.session_rule))
}

fn leading_visual(s: &ShelfState, item: &CardItem, look: &Look) -> El {
    let side = look.with_text(STACK_LEAD);
    let inner = match &item.details {
        ItemDetails::Colour(c) => el()
            .size(side, side)
            .radius(APP_ICON_RADIUS)
            .fill(swatch_fill(c))
            .border(HAIRLINE, look.p.card_edge),
        ItemDetails::Image(_) => match item.thumb_hash.and_then(|h| s.thumbs.get(h)) {
            Some(img) => el()
                .size(side, side)
                .radius(APP_ICON_RADIUS)
                .clip_rounded(APP_ICON_RADIUS)
                .border(HAIRLINE, look.p.card_edge)
                .pixels_fit(img.pixels(), SurfaceFit::Fill),
            None => words(
                kind_glyph(&item.details),
                look.detail_strong(),
                look.p.secondary,
            ),
        },
        _ => icon_of_ref(s, item, APP_ICON, look).unwrap_or_else(|| {
            words(
                kind_glyph(&item.details),
                look.detail_strong(),
                look.p.secondary,
            )
        }),
    };
    row().w(side).h(side).center().child(inner)
}

fn right_hint(
    s: &ShelfState,
    id: shelf_protocol::ItemId,
    age: &str,
    look: &Look,
) -> (String, Color) {
    let keys = if cfg!(target_os = "macos") {
        "⌘"
    } else {
        "Ctrl "
    };
    match s.number_of(id) {
        Some(n) => (format!("{keys}{n}"), look.p.text),
        None => (age.to_owned(), look.p.secondary),
    }
}

fn compact_row(
    s: &ShelfState,
    at: usize,
    id: shelf_protocol::ItemId,
    recency_ms: u64,
    item: &CardItem,
    look: &Look,
) -> El {
    let p = look.p;
    let away = s.whereabouts_of(item).line();
    let strings = s.card_strings_cached(item, recency_ms, away.as_deref());
    let line_text = one_line_summary(item);
    let mut inner = row()
        .w_full()
        .h(look.with_text(STACK_ROW_HEIGHT))
        .px(NEAR)
        .gap(NEAR)
        .center_y()
        .a11y_hidden()
        .child(leading_visual(s, item, look))
        .child(
            words(line_text, look.body(), p.text)
                .grow(1.0)
                .shrink()
                .truncate(),
        );
    if let Some(away_text) = away.as_deref() {
        inner = inner.child(
            words(away_text, look.detail(), p.secondary)
                .shrink()
                .truncate(),
        );
    } else {
        if item.is_agent {
            inner = inner.child(words("Agent", look.detail_strong(), p.secondary));
        }
        if let Some(machine) = item
            .remote_machine()
            .map(sanitize_label)
            .filter(|m| !m.is_empty())
        {
            inner = inner.child(
                words(isolate_ltr(&machine), look.detail(), p.secondary)
                    .shrink()
                    .truncate(),
            );
        }
    }
    if item.is_saved {
        inner = inner.child(words("★", look.detail(), p.star));
    }
    let (hint, hint_color) = right_hint(s, id, &strings.age, look);
    inner = inner.child(words(hint, look.detail(), hint_color));
    row()
        .key(id.to_string())
        .role("option")
        .label(strings.spoken.as_ref())
        .checked(false)
        .position_in_set(at + 1, s.list.len())
        .w_full()
        .radius(CONTROL_RADIUS)
        .focusable(true)
        .tab_index(-1)
        .no_focus_ring()
        .hover_fill(p.control_hover)
        .press_fill(p.control)
        .has_popup(HasPopup::Menu)
        .on_press(move |st: &mut ShelfState, tx: &mut Tx| st.click_card(id, tx))
        .on_secondary_press(move |st: &mut ShelfState, point, tx| {
            st.select(id, tx);
            st.open_menu(id, point, tx);
        })
        .child(inner)
}

#[allow(clippy::too_many_arguments)]
fn expanded_row(
    s: &ShelfState,
    at: usize,
    id: shelf_protocol::ItemId,
    recency_ms: u64,
    item: &CardItem,
    spans: Option<&crate::model::SharedSpans>,
    window_height: f32,
    look: &Look,
) -> El {
    let p = look.p;
    let place = s.whereabouts_of(item);
    let away = place.line();
    let strings = s.card_strings_cached(item, recency_ms, away.as_deref());
    let preview_cap = look
        .with_text(STACK_EXPANDED_MAX_HEIGHT)
        .min(window_height * STACK_EXPANDED_SHARE);
    let preview = match &item.details {
        ItemDetails::Colour(c) => swatch(c, look).h(look
            .with_text(STACK_ROW_HEIGHT + STACK_ROW_HEIGHT)
            .min(preview_cap)),
        ItemDetails::Image(_) => {
            let thumb = || item.thumb_hash.and_then(|h| s.thumbs.get(h));
            match s.preview_image.as_ref().or_else(thumb) {
                Some(img) => el()
                    .w_full()
                    .h(preview_cap)
                    .child(picture(img, place.progress())),
                None => words("Image", look.body(), p.secondary)
                    .px(STACK_CARD_INSET)
                    .pt(STACK_CARD_INSET)
                    .pb(SNUG),
            }
        }
        ItemDetails::Link(link) => col()
            .w_full()
            .px(STACK_CARD_INSET)
            .pt(STACK_CARD_INSET)
            .pb(SNUG)
            .gap(MICRO_GAP)
            .children(address_highlighted(link, &s.highlight_terms, look)),
        ItemDetails::File(files) => words(file_names(files).join(", "), look.body(), p.text)
            .px(STACK_CARD_INSET)
            .pt(STACK_CARD_INSET)
            .pb(SNUG)
            .dir_by_paragraph()
            .wrap_anywhere(),
        ItemDetails::Code(_) => {
            let text = first_lines(&item.excerpt, STACK_CODE_LINES);
            let mut body = words(text.as_str(), look.code(), p.text)
                .wrap_anywhere()
                .hanging_indent_leading_whitespace(CODE_HANGING_INDENT_COLS);
            if let Some(merged) = s.merged_spans_cached(
                SpanTarget {
                    id,
                    recency_ms,
                    slot: SpanSlot::StackExpanded,
                },
                &text,
                spans,
                true,
                look,
            ) {
                body = body.spans_shared(merged);
            }
            col()
                .w_full()
                .px(STACK_CARD_INSET)
                .pt(STACK_CARD_INSET)
                .pb(SNUG)
                .child(body)
        }
        ItemDetails::Text(meta) => {
            let is_mono = meta.token_hint.is_some();
            let text = first_lines(&item.excerpt, STACK_CODE_LINES);
            let style = if is_mono { look.code() } else { look.body() };
            let mut body = words(text.as_str(), style, p.text)
                .dir_by_paragraph()
                .wrap_anywhere();
            if let Some(merged) = s.merged_spans_cached(
                SpanTarget {
                    id,
                    recency_ms,
                    slot: SpanSlot::StackExpanded,
                },
                &text,
                None,
                is_mono,
                look,
            ) {
                body = body.spans_shared(merged);
            }
            col()
                .w_full()
                .px(STACK_CARD_INSET)
                .pt(STACK_CARD_INSET)
                .pb(SNUG)
                .child(body)
        }
    };
    let mut from = row().grow(1.0).shrink().gap(SNUG).center_y();
    if let Some(away_text) = away.as_deref() {
        from = from.child(words(away_text, look.detail(), p.text).shrink().truncate());
    } else {
        if let Some(icon) = icon_of_ref(s, item, APP_ICON, look) {
            from = from.child(icon);
        }
        from = from.child(
            words(item.source.as_str(), look.detail(), p.secondary)
                .shrink()
                .truncate(),
        );
        if item.is_agent {
            from = from.child(words("Agent", look.detail_strong(), p.secondary));
        }
    }
    let mut footer = row()
        .w_full()
        .px(STACK_CARD_INSET)
        .pt(SNUG)
        .pb(STACK_CARD_INSET)
        .gap(NEAR)
        .center_y()
        .child(from);
    if away.is_none() {
        if let Some(machine) = item
            .remote_machine()
            .map(sanitize_label)
            .filter(|m| !m.is_empty())
        {
            footer = footer.child(
                words(isolate_ltr(&machine), look.detail(), p.tertiary)
                    .shrink()
                    .truncate(),
            );
        } else if let Some(ctx) = strings.context_label.as_deref() {
            footer = footer.child(
                words(isolate_ltr(&sanitize_label(ctx)), look.detail(), p.tertiary)
                    .shrink()
                    .truncate(),
            );
        } else if let Some(fact) = strings.micro_fact.as_ref() {
            footer = footer.child(words(fact, look.detail(), p.tertiary).shrink().truncate());
        }
    }
    if item.is_saved {
        footer = footer.child(words("★", look.detail(), p.star));
    }
    let (hint, hint_color) = right_hint(s, id, &strings.age, look);
    footer = footer.child(words(hint, look.detail(), hint_color));

    let card = col()
        .key(id.to_string())
        .role("option")
        .label(strings.spoken.as_ref())
        .checked(true)
        .position_in_set(at + 1, s.list.len())
        .w_full()
        .radius(CARD_RADIUS)
        .fill(p.card_selected)
        .border(HAIRLINE, p.card_edge)
        .outline(RING, RING_GAP, p.ring)
        .focusable(true)
        .tab_index(-1)
        .no_focus_ring()
        .has_popup(HasPopup::Menu)
        .on_press(move |st: &mut ShelfState, tx: &mut Tx| st.click_card(id, tx))
        .on_secondary_press(move |st: &mut ShelfState, point, tx| {
            st.select(id, tx);
            st.open_menu(id, point, tx);
        })
        .child(
            col()
                .w_full()
                .clip_rounded(CARD_RADIUS)
                .a11y_hidden()
                .child(
                    col()
                        .w_full()
                        .max_h(preview_cap)
                        .scroll(ScrollSpec::default())
                        .scroll_edge_fade(TEXT_FADE)
                        .child(preview),
                )
                .child(footer),
        );
    col().w_full().py(SNUG).child(card)
}

fn first_lines(text: &str, max_lines: usize) -> String {
    text.lines().take(max_lines).collect::<Vec<_>>().join("\n")
}

fn one_line_summary(item: &CardItem) -> String {
    match &item.details {
        ItemDetails::Colour(c) => c.to_hex(),
        ItemDetails::Image(m) => format!("Image · {} × {}", m.width, m.height),
        ItemDetails::File(files) => file_names(files).join(", "),
        ItemDetails::Link(link) => link
            .title
            .as_deref()
            .filter(|t| !t.trim().is_empty())
            .unwrap_or(&link.url)
            .to_owned(),
        ItemDetails::Text(_) | ItemDetails::Code(_) => item
            .excerpt
            .lines()
            .find(|l| !l.trim().is_empty())
            .unwrap_or(&item.excerpt)
            .trim()
            .to_owned(),
    }
}

const fn kind_glyph(details: &ItemDetails) -> &'static str {
    match details {
        ItemDetails::Code(_) => "</>",
        ItemDetails::Link(_) => "↗",
        ItemDetails::Image(_) => "◫",
        ItemDetails::File(_) => "▤",
        ItemDetails::Colour(_) => "●",
        ItemDetails::Text(_) => "¶",
    }
}
