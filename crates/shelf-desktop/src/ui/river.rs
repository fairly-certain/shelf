//! River mode: compact sliver cards with session dividers and a clickable activity sparkline.

use std::borrow::Cow;

use rune::{El, Tx, col, el, row};

use super::card::{build_card, meaning_divider, session_divider};
use super::{nothing_here, should_show_session_gap, words};
use crate::filters::FilterEvent;
use crate::state::ShelfState;
use crate::theme::{
    CARD_GAP, EDGE, Look, MEANING_DIVIDER_WIDTH, MICRO_GAP, NEAR, RING, RING_GAP,
    RIVER_BAR_BUCKET_WIDTH, RIVER_BAR_MAX_HEIGHT, RIVER_BAR_MIN_HEIGHT, RIVER_BAR_RADIUS,
    RIVER_BAR_WIDTH, RIVER_CARD_MAX_WIDTH, RIVER_CARD_MIN_WIDTH, RIVER_SPARKLINE_HEIGHT,
    SESSION_DIVIDER_WIDTH, SNUG, STRIP_FADE, format_count, format_session_gap,
};
use crate::time::civil_from_days;

pub(super) fn body(s: &ShelfState, look: Look) -> El {
    let content = if s.list.is_empty() {
        col()
            .key("empty")
            .w_full()
            .grow(1.0)
            .px(EDGE)
            .pt(EDGE)
            .gap(SNUG)
            .children(nothing_here(s, &look))
    } else {
        river_strip(s, look)
    };
    let mut wrap = col().key("river-root").w_full().grow(1.0).min_h(0.0);
    wrap = wrap.child(content);
    if !s.day_histogram.is_empty() {
        wrap = wrap.child(sparkline(s, &look));
    }
    wrap
}

fn compact_width(look: &Look, raw: f32) -> f32 {
    look.with_text(raw)
        .clamp(RIVER_CARD_MIN_WIDTH, RIVER_CARD_MAX_WIDTH)
}

fn river_strip(s: &ShelfState, look: Look) -> El {
    let around_ring = RING + RING_GAP;
    row()
        .key("strip")
        .role("listbox")
        .label("Clips")
        .w_full()
        .grow(1.0)
        .min_h(0.0)
        .mt(NEAR)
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
                    RIVER_CARD_MIN_WIDTH,
                    |st: &ShelfState, i| Cow::Owned(st.list.slots()[i].id.to_string()),
                    move |st: &ShelfState, i| river_card(st, i, look),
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
                    gap + compact_width(&look, slots[i].width.points)
                })
                .virtual_rows_version(s.list.order_version())
                .virtual_rows_append_only()
                .on_visible_rows(|st: &mut ShelfState, range| {
                    st.on_visible(range);
                    false
                }),
        )
}

fn river_card(s: &ShelfState, at: usize, look: Look) -> El {
    let slots = s.list.slots();
    let slot = &slots[at];
    let width = compact_width(&look, slot.width.points);
    let built = build_card(s, at, slot, width, look);
    let meaning_div = s.list.meaning_divider();
    if meaning_div == Some(at) {
        return row()
            .h_full()
            .gap(CARD_GAP)
            .center_y()
            .child(meaning_divider(&look))
            .child(built);
    }
    if meaning_div.is_some_and(|d| at > d) {
        return built;
    }
    if at > 0 && should_show_session_gap(slots[at - 1].recency_ms, slot.recency_ms) {
        let gap_label = format_session_gap(slots[at - 1].recency_ms, slot.recency_ms);
        return row()
            .h_full()
            .gap(CARD_GAP)
            .center_y()
            .child(session_divider(&gap_label, &look))
            .child(built);
    }
    built
}

fn iso_day(day: u32) -> String {
    let (year, month, dom) = civil_from_days(i64::from(day));
    format!("{year:04}-{month:02}-{dom:02}")
}

fn sparkline(s: &ShelfState, look: &Look) -> El {
    let p = look.p;
    let max_count = s
        .day_histogram
        .iter()
        .map(|&(_, c)| u32::from(c))
        .max()
        .unwrap_or(1)
        .max(1);
    let mut bars = row().key("sparkline-bars").gap(MICRO_GAP).center_y();
    for &(day, count) in s.day_histogram.iter().rev().take(28).rev() {
        let date = iso_day(day);
        let active = s.filters.day.as_deref() == Some(date.as_str());
        let ratio = (u32::from(count) as f32) / (max_count as f32);
        let bar_h = (RIVER_BAR_MIN_HEIGHT + ratio * (RIVER_BAR_MAX_HEIGHT - RIVER_BAR_MIN_HEIGHT))
            .max(RIVER_BAR_MIN_HEIGHT);
        let spoken = format!(
            "Filter to {date} ({} {})",
            format_count(u64::from(count)),
            if count == 1 { "clip" } else { "clips" }
        );
        bars = bars.child(
            col()
                .key(format!("day-{day}"))
                .label(spoken)
                .w(RIVER_BAR_BUCKET_WIDTH)
                .h(RIVER_SPARKLINE_HEIGHT)
                .justify_end()
                .items_center()
                .pb(SNUG)
                .focusable(true)
                .press_on_return()
                .hover_fill(p.control_hover)
                .on_press(move |st: &mut ShelfState, tx: &mut Tx| {
                    st.dispatch_filter(FilterEvent::ToggleDay(date.clone()), tx);
                })
                .child(
                    el().w(RIVER_BAR_WIDTH)
                        .h(bar_h)
                        .radius(RIVER_BAR_RADIUS)
                        .fill(if active {
                            p.spark_bar_active
                        } else {
                            p.spark_bar
                        })
                        .a11y_hidden(),
                ),
        );
    }
    row()
        .key("river-sparkline")
        .w_full()
        .h(RIVER_SPARKLINE_HEIGHT)
        .px(EDGE)
        .gap(NEAR)
        .center_y()
        .child(words("Activity", look.detail(), p.tertiary))
        .child(
            row()
                .grow(1.0)
                .shrink()
                .scroll_x()
                .scroll_edge_fade(STRIP_FADE)
                .child(bars),
        )
}
