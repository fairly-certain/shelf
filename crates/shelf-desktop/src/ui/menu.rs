//! A card's menu, drawn by Shelf where the system has no menu of its own (Linux, headless runs).

use rune::{El, ScrollSpec, Tx, col, el, row};

use super::words;
use crate::menu::{Action, CardMenu};
use crate::state::ShelfState;
use crate::theme::{
    BAR_HEIGHT, CONTROL_RADIUS, EDGE, HAIRLINE, Look, MENU_SHADOW_BLUR, MENU_SHADOW_Y, MENU_WIDTH,
    NEAR, SNUG,
};

/// The menu over everything else. A press anywhere outside it closes it.
pub(super) fn over(menu: &CardMenu, window: (f32, f32), look: &Look) -> Option<El> {
    let (x, y) = menu.drawn_at?;
    let (window_width, window_height) = window;
    let p = look.p;
    let max_w = (window_width - EDGE - EDGE).max(0.0);
    let width = look.with_text(MENU_WIDTH).min(max_w);
    let line = look.with_text(BAR_HEIGHT);
    let gap = SNUG + HAIRLINE + SNUG;
    let mut height = SNUG + SNUG;
    let mut list = col()
        .key("card-menu")
        .role("menu")
        .label("Clip")
        .a11y_modal()
        .w(width)
        .padding(SNUG)
        .radius(CONTROL_RADIUS + SNUG)
        .fill(p.menu)
        .border(HAIRLINE, p.panel_edge)
        .shadow(MENU_SHADOW_Y, MENU_SHADOW_BLUR, p.menu_shadow);
    for (at, &action) in menu.actions.iter().enumerate() {
        if at > 0 && action.starts_group() {
            height += gap;
            list = list.child(
                el().role("separator")
                    .w_full()
                    .h(HAIRLINE)
                    .my(SNUG)
                    .fill(p.card_edge),
            );
        }
        height += line;
        list = list.child(entry(action, menu.lit == Some(at), line, look));
    }
    let max_h = (window_height - SNUG - SNUG).max(0.0);
    let height = height.min(max_h);
    let list = list.max_h(height).scroll(ScrollSpec::default());
    let left = x.min((window_width - width - EDGE).max(EDGE)).max(EDGE);
    let top = y.min((window_height - height - SNUG).max(SNUG)).max(SNUG);
    Some(
        el().key("menu-backdrop")
            .label("Close the menu")
            .pin(Some(0.0), Some(0.0), Some(0.0), Some(0.0))
            .on_background_press(|st: &mut ShelfState, tx: &mut Tx| st.close_menu(tx))
            .child(list.pin(Some(left), Some(top), None, None)),
    )
}

fn entry(action: Action, lit: bool, height: f32, look: &Look) -> El {
    let p = look.p;
    let keys = action.keys().map(|k| k.menu_display());
    let mut line = row()
        .key(action.key())
        .role("menuitem")
        .label(action.title())
        .focusable(true)
        .w_full()
        .h(height)
        .px(NEAR)
        .gap(NEAR)
        .radius(CONTROL_RADIUS)
        .center_y()
        .hover_fill(p.control_hover)
        .press_fill(p.control)
        .on_press(move |_: &mut ShelfState, tx: &mut Tx| {
            tx.resolve_popup_menu(Some(action.title()));
        })
        .child(
            words(action.title(), look.body(), p.text)
                .grow(1.0)
                .shrink()
                .min_w(0.0)
                .truncate()
                .a11y_hidden(),
        );
    if lit {
        line = line.fill(p.control);
    }
    if let Some(keys) = keys {
        line = line.description(keys.clone()).child(
            words(keys, look.body(), p.secondary)
                .min_w(0.0)
                .shrink()
                .truncate()
                .a11y_hidden(),
        );
    }
    line
}
