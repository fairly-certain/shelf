//! Compact vertical Caret Stack view: single-line rows with the selected clip expanded inline.

use rune::{El, HasPopup, InputMode, ScrollSpec, Tx, col, el, row, text_input};
use shelf_protocol::ItemDetails;

use super::card::{address_highlighted, icon_of_ref, picture, swatch};
use super::{nothing_here, words};
use crate::menu::CardMenu;
use crate::model::{CardItem, file_names, isolate_ltr, sanitize_label};
use crate::state::{ShelfState, SpanSlot, SpanTarget};
use crate::theme::{
    APP_ICON, BAR_HEIGHT, CARD_GLOW_ALPHA, CARD_GLOW_HEIGHT, CARD_RADIUS, CHIP_HEIGHT,
    CONTROL_RADIUS, EDGE, HAIRLINE, INSET, Look, MICRO_GAP, NEAR, RING, RING_GAP, SEARCH_PAD, SNUG,
    STACK_CODE_LINES, STACK_EXPANDED_MAX_HEIGHT, STACK_ROW_HEIGHT, STACK_WIDTH, TEXT_FADE, TIGHT,
    swatch_wash,
};

pub(super) fn view(s: &ShelfState, look: &Look) -> El {
    let p = look.p;
    let body = if s.list.is_empty() {
        col()
            .key("empty")
            .w_full()
            .grow(1.0)
            .px(EDGE)
            .pt(EDGE)
            .gap(SNUG)
            .children(nothing_here(s, look))
    } else {
        stack_list(s, look)
    };
    col()
        .key("stack-outer")
        .w_full()
        .h_full()
        .items_center()
        .child(
            col()
                .key("stack-root")
                .w_full()
                .max_w(STACK_WIDTH)
                .h_full()
                .pt(NEAR)
                .pb(NEAR)
                .gap(NEAR)
                .child(stack_bar(s, look))
                .child(body),
        )
        .fill(p.panel.alpha(0.0))
}

fn stack_bar(s: &ShelfState, look: &Look) -> El {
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
        .placeholder("Search stack", p.tertiary)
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
                .on_press(|st: &mut ShelfState, tx: &mut Tx| {
                    st.clear_search(tx);
                    tx.focus("search-input", false);
                })
                .child(words("×", look.body(), p.secondary).a11y_hidden()),
        );
    }
    let next_mode = s.view_mode.next();
    let mode_btn = row()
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
        .child(words(s.view_mode.label(), look.detail_strong(), p.secondary).a11y_hidden());
    row()
        .key("bar")
        .w_full()
        .h(look.with_text(BAR_HEIGHT))
        .px(INSET)
        .gap(SNUG)
        .center_y()
        .child(well)
        .child(mode_btn)
}

fn stack_list(s: &ShelfState, look: &Look) -> El {
    let mut list = col()
        .key("stack-list")
        .role("listbox")
        .label("Clips")
        .w_full()
        .grow(1.0)
        .min_h(0.0)
        .px(INSET)
        .py(RING + RING_GAP)
        .gap(SNUG)
        .scroll(ScrollSpec::default())
        .scroll_edge_fade(TEXT_FADE);
    let slots = s.list.slots();
    let meaning_div = s.list.meaning_divider();
    for (at, slot) in slots.iter().enumerate() {
        let Some(item) = slot.card.as_deref() else {
            continue;
        };
        if meaning_div == Some(at) {
            list = list.child(meaning_row_divider(look));
        }
        let chosen = s.list.selected() == Some(slot.id);
        let row_el = if chosen {
            expanded_row(
                s,
                at,
                slot.id,
                slot.recency_ms,
                item,
                slot.spans.as_ref(),
                look,
            )
        } else {
            compact_row(s, at, slot.id, slot.recency_ms, item, look)
        };
        list = list.child(row_el);
    }
    list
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
        .a11y_hidden();
    if let Some(icon) = icon_of_ref(s, item, APP_ICON, look) {
        inner = inner.child(icon);
    } else {
        inner = inner.child(words(
            kind_glyph(&item.details),
            look.detail_strong(),
            p.tertiary,
        ));
    }
    inner = inner.child(
        words(line_text, look.body(), p.text)
            .grow(1.0)
            .shrink()
            .truncate(),
    );
    if item.is_agent {
        inner = inner.child(words("A", look.detail_strong(), p.secondary));
    }
    if let Some(machine) = item
        .remote_machine()
        .map(sanitize_label)
        .filter(|m| !m.is_empty())
    {
        inner = inner.child(
            words(isolate_ltr(&machine), look.detail(), p.tertiary)
                .shrink()
                .truncate(),
        );
    }
    inner = inner.child(words(&strings.age, look.detail(), p.tertiary));
    row()
        .key(id.to_string())
        .role("option")
        .label(strings.spoken.as_ref())
        .checked(false)
        .position_in_set(at + 1, s.list.len())
        .w_full()
        .radius(CONTROL_RADIUS)
        .fill(p.card)
        .border(HAIRLINE, p.card_edge)
        .focusable(true)
        .tab_index(-1)
        .no_focus_ring()
        .hover_fill(p.card_hover)
        .press_fill(p.card_press)
        .has_popup(HasPopup::Menu)
        .on_press(move |st: &mut ShelfState, tx: &mut Tx| st.click_card(id, tx))
        .on_secondary_press(move |st: &mut ShelfState, point, tx| {
            st.select(id, tx);
            st.open_menu(id, point, tx);
        })
        .child(inner)
}

fn expanded_row(
    s: &ShelfState,
    at: usize,
    id: shelf_protocol::ItemId,
    recency_ms: u64,
    item: &CardItem,
    spans: Option<&crate::model::SharedSpans>,
    look: &Look,
) -> El {
    let p = look.p;
    let place = s.whereabouts_of(item);
    let away = place.line();
    let strings = s.card_strings_cached(item, recency_ms, away.as_deref());
    let glow = match &item.details {
        ItemDetails::Colour(c) => swatch_wash(c, CARD_GLOW_ALPHA),
        _ => p.selected_wash,
    };
    let preview = match &item.details {
        ItemDetails::Colour(c) => {
            swatch(c, look).h(look.with_text(STACK_ROW_HEIGHT + STACK_ROW_HEIGHT))
        }
        ItemDetails::Image(_) => match item.thumb_hash.and_then(|h| s.thumbs.get(h)) {
            Some(img) => el()
                .w_full()
                .h(look.with_text(STACK_EXPANDED_MAX_HEIGHT))
                .child(picture(img, place.progress())),
            None => words("Image", look.body(), p.secondary).px(NEAR).py(SNUG),
        },
        ItemDetails::Link(link) => col()
            .w_full()
            .px(NEAR)
            .pt(SNUG)
            .gap(MICRO_GAP)
            .children(address_highlighted(link, &s.highlight_terms, look)),
        ItemDetails::File(files) => words(file_names(files).join(", "), look.body(), p.text)
            .px(NEAR)
            .pt(SNUG)
            .wrap_anywhere(),
        ItemDetails::Code(_) => {
            let text = first_lines(&item.excerpt, STACK_CODE_LINES);
            let mut body = words(text.as_str(), look.code(), p.text).wrap_anywhere();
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
            col().w_full().px(NEAR).pt(SNUG).pb(INSET).child(body)
        }
        ItemDetails::Text(meta) => {
            let is_mono = meta.token_hint.is_some();
            let text = first_lines(&item.excerpt, STACK_CODE_LINES);
            let style = if is_mono { look.code() } else { look.body() };
            let mut body = words(text.as_str(), style, p.text).wrap_anywhere();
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
            col().w_full().px(NEAR).pt(SNUG).pb(INSET).child(body)
        }
    };
    let mut from = row().grow(1.0).shrink().gap(SNUG).center_y().child(
        words(item.source.as_str(), look.detail(), p.secondary)
            .shrink()
            .truncate(),
    );
    if item.is_agent {
        from = from.child(words("A", look.detail_strong(), p.secondary));
    }
    let mut footer = row()
        .w_full()
        .px(NEAR)
        .pt(SNUG)
        .pb(NEAR)
        .gap(NEAR)
        .center_y()
        .child(from);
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
    if item.is_saved {
        footer = footer.child(words("★", look.detail(), p.star));
    }
    footer = footer.child(words(&strings.age, look.detail(), p.tertiary));

    col()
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
                        .max_h(look.with_text(STACK_EXPANDED_MAX_HEIGHT))
                        .scroll(ScrollSpec::default())
                        .scroll_edge_fade(TEXT_FADE)
                        .child(preview),
                )
                .child(footer)
                .child(
                    el().h(CARD_GLOW_HEIGHT)
                        .pin(Some(0.0), Some(0.0), None, Some(0.0))
                        .fill(glow),
                ),
        )
}

fn first_lines(text: &str, max_lines: usize) -> String {
    text.lines().take(max_lines).collect::<Vec<_>>().join("\n")
}

fn one_line_summary(item: &CardItem) -> String {
    match &item.details {
        ItemDetails::Colour(c) => c.to_hex(),
        ItemDetails::Image(m) => format!("{} {}×{}", m.format.label(), m.width, m.height),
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
