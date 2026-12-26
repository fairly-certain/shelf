//! Settings: a few switches in plain words.

use rune::{El, Tx, col, el, row};
use shelf_store::HistoryRetention;

use super::{word_button, words};
use crate::state::{ShelfState, ViewMode};
use crate::theme::{
    APART, BAR_HEIGHT, CONTROL_RADIUS, EDGE, Look, NEAR, RING, SETTING_HEIGHT, SETTINGS_WIDTH,
    SNUG, SWITCH_HEIGHT, SWITCH_WIDTH, TEXT_FADE, TIGHT, format_count, pill,
};

pub(super) fn bar(look: &Look) -> El {
    let p = look.p;
    let opens = if cfg!(target_os = "macos") {
        "⌘⇧B opens Shelf"
    } else {
        "Ctrl+Shift+B opens Shelf"
    };
    row()
        .key("bar")
        .w_full()
        .h(look.with_text(BAR_HEIGHT))
        .pl(EDGE)
        .pr(EDGE - NEAR)
        .gap(APART)
        .center_y()
        .child(words("Settings", look.heading(), p.text).role("heading"))
        .child(words(opens, look.body(), p.tertiary))
        .child(el().grow(1.0))
        .child(word_button("done", "Done", p.accent, look).on_press(ShelfState::toggle_settings))
}

pub(super) fn body(s: &ShelfState, look: &Look) -> El {
    let p = look.p;
    let agents = &s.agent_policy;
    let adds = agents.allow_put && agents.allow_live_clipboard_write;
    col()
        .key("settings-list")
        .w_full()
        .grow(1.0)
        .min_h(0.0)
        .scroll(rune::ScrollSpec::default())
        .scroll_edge_fade(TEXT_FADE)
        .child(
            col()
                .w_full()
                .max_w(look.with_text(SETTINGS_WIDTH))
                .px(EDGE)
                .pt(NEAR)
                .child(setting(
                    "open-at-login",
                    "Open Shelf when you log in",
                    s.login_item_enabled,
                    look,
                    ShelfState::toggle_login_item,
                    None,
                ))
                .child(setting(
                    "site-icons",
                    "Show website icons",
                    s.show_site_icons,
                    look,
                    ShelfState::toggle_site_icons,
                    // One request without a page, a cookie or a name is still a request.
                    Some("Asks each site you copy from"),
                ))
                .child(setting(
                    "agents-read",
                    "Agents can read your clips",
                    agents.allow_read,
                    look,
                    |st, _| st.update_agent_policy(|p| p.allow_read = !p.allow_read),
                    None,
                ))
                .child(setting(
                    "agents-add",
                    "Agents can add clips and use the clipboard",
                    adds,
                    look,
                    move |st, _| {
                        st.update_agent_policy(|p| {
                            p.allow_put = !adds;
                            p.allow_live_clipboard_write = !adds;
                        });
                    },
                    None,
                ))
                .child(line(
                    "agent-activity",
                    "Agent activity (last hour)",
                    words(
                        agent_reads_label(s.agent_reads_1h),
                        look.body(),
                        p.secondary,
                    ),
                    look,
                ))
                .child(pasting(s, look))
                .child(view_mode_row(s, look))
                .child(history_retention_row(s, look))
                .children(retention_confirm_row(s, look))
                .child(setting(
                    "sense-ocr",
                    "Read text in screenshots",
                    s.sense_ocr_enabled,
                    look,
                    ShelfState::toggle_sense_ocr,
                    Some("Runs on mains power"),
                ))
                .child(sense_meaning_row(s, look))
                .child(line(
                    "other-computers",
                    "Shares clips with",
                    words(peers(s), look.body(), p.secondary),
                    look,
                )),
        )
}

fn view_mode_row(s: &ShelfState, look: &Look) -> El {
    let p = look.p;
    let mut group = row().gap(SNUG).center_y();
    for mode in [ViewMode::Strip, ViewMode::Stack] {
        let active = s.view_mode == mode;
        let key = format!("layout-{}", mode.label().to_lowercase());
        let label = format!("{} layout", mode.label());
        let mut btn = row()
            .key(key)
            .label(label)
            .h(look.with_text(BAR_HEIGHT))
            .px(TIGHT)
            .radius(CONTROL_RADIUS)
            .center()
            .checked(active)
            .focusable(true)
            .press_on_return()
            .hover_fill(p.control_hover)
            .press_fill(p.control)
            .on_press(move |st: &mut ShelfState, tx: &mut Tx| st.set_view_mode(mode, tx))
            .child(
                words(
                    mode.label(),
                    look.body(),
                    if active { p.text } else { p.secondary },
                )
                .a11y_hidden(),
            );
        if active {
            btn = btn.fill(p.control);
        }
        group = group.child(btn);
    }
    line("view-layout", "Layout (⌘\\)", group, look)
}

fn history_retention_row(s: &ShelfState, look: &Look) -> El {
    let p = look.p;
    let selected = s
        .pending_retention_confirm
        .map_or(s.history_retention, |(target, _)| target);
    let mut group = row().gap(SNUG).center_y();
    for option in HistoryRetention::ALL {
        let active = selected == option;
        let key = format!("retention-{}", option.as_str());
        let label = format!("Keep history for {}", option.label());
        let mut btn = row()
            .key(key)
            .label(label)
            .h(look.with_text(BAR_HEIGHT))
            .px(TIGHT)
            .radius(CONTROL_RADIUS)
            .center()
            .checked(active)
            .focusable(true)
            .press_on_return()
            .hover_fill(p.control_hover)
            .press_fill(p.control)
            .on_press(move |st: &mut ShelfState, tx: &mut Tx| {
                st.request_history_retention(option, tx);
            })
            .child(
                words(
                    option.label(),
                    look.body(),
                    if active { p.text } else { p.secondary },
                )
                .a11y_hidden(),
            );
        if active {
            btn = btn.fill(p.control);
        }
        group = group.child(btn);
    }
    if s.view_mode == ViewMode::Stack {
        return col()
            .key("history-retention")
            .w_full()
            .py(SNUG)
            .gap(SNUG)
            .child(words("Keep history", look.body(), p.text))
            .child(group);
    }
    line("history-retention", "Keep history", group, look)
}

fn retention_confirm_row(s: &ShelfState, look: &Look) -> Option<El> {
    let (retention, count) = s.pending_retention_confirm?;
    let p = look.p;
    let noun = if count == 1 { "clip" } else { "clips" };
    let message = format!(
        "Erase {} {noun} older than {} on this computer? Starred clips stay.",
        format_count(count),
        retention.label()
    );
    let cancel = word_button("retention-cancel", "Cancel", p.secondary, look)
        .on_press(ShelfState::cancel_history_retention);
    let erase = word_button("retention-erase", "Erase", p.accent, look)
        .mr(-NEAR)
        .on_press(ShelfState::confirm_history_retention);
    if s.view_mode == ViewMode::Stack {
        return Some(
            col()
                .key("retention-confirm")
                .w_full()
                .py(SNUG)
                .gap(SNUG)
                .child(words(message, look.detail(), p.secondary))
                .child(
                    row()
                        .w_full()
                        .justify_end()
                        .gap(NEAR)
                        .child(cancel)
                        .child(erase),
                ),
        );
    }
    Some(
        row()
            .key("retention-confirm")
            .w_full()
            .min_h(look.with_text(SETTING_HEIGHT))
            .py(SNUG)
            .gap(NEAR)
            .center_y()
            .child(
                words(message, look.detail(), p.secondary)
                    .grow(1.0)
                    .shrink(),
            )
            .child(cancel)
            .child(erase),
    )
}

fn sense_meaning_row(s: &ShelfState, look: &Look) -> El {
    let p = look.p;
    let also =
        (s.vectors_indexed > 0).then(|| format!("{} indexed", format_count(s.vectors_indexed)));
    let (wide, high) = (look.with_text(SWITCH_WIDTH), look.with_text(SWITCH_HEIGHT));
    let knob = high - RING - RING;
    let on = s.sense_meaning_search;
    let mut track = row()
        .size(wide, high)
        .px(RING)
        .radius(pill(high))
        .center_y()
        .fill(if on { p.switch_on } else { p.switch_off });
    if on {
        track = track.justify_end();
    }
    let track = track.child(el().size(knob, knob).radius(pill(knob)).fill(p.knob));
    let mut value = row().shrink().gap(APART).center_y().a11y_hidden();
    if let Some(ref text) = also {
        value = value.child(
            words(text.as_str(), look.body(), p.tertiary)
                .shrink()
                .truncate(),
        );
    }
    let switch = row()
        .key("sense-meaning")
        .grow(1.0)
        .shrink()
        .h(look.with_text(SETTING_HEIGHT))
        .gap(APART)
        .center_y()
        .role("switch")
        .description(also.unwrap_or_default())
        .label("Search by meaning")
        .checked(on)
        .focusable(true)
        .press_on_return()
        .radius(SNUG)
        .on_press(ShelfState::toggle_sense_meaning_search)
        .child(
            words("Search by meaning", look.body(), p.text)
                .grow(1.0)
                .shrink()
                .truncate(),
        )
        .child(value.child(track));
    let mut outer = row()
        .key("sense-meaning-row")
        .w_full()
        .h(look.with_text(SETTING_HEIGHT))
        .gap(NEAR)
        .center_y()
        .child(switch);
    if s.vectors_indexed > 0 {
        outer = outer.child(
            word_button("clear-vectors", "Clear", p.secondary, look)
                .mr(-NEAR)
                .label("Clear search index")
                .on_press(ShelfState::clear_vector_index),
        );
    }
    outer
}

fn peers(s: &ShelfState) -> String {
    if s.peers.is_empty() {
        return "No other computer".to_owned();
    }
    let each: Vec<String> = s
        .peers
        .iter()
        .map(|peer| match &peer.trouble {
            Some(trouble) => format!("{}: {trouble}", peer.name),
            None if s.sync_active => peer.name.clone(),
            None => format!("{}, but sharing did not start", peer.name),
        })
        .collect();
    each.join(", ")
}

/// Whether Shelf may press the paste keys. Only the system can change it, so this is not a switch.
fn pasting(s: &ShelfState, look: &Look) -> El {
    let p = look.p;
    let now = if s.accessibility_granted {
        words("On", look.body(), p.secondary)
    } else if cfg!(target_os = "macos") {
        // The word lines up with the values above. The button's own room hangs past the edge.
        word_button("allow-paste", "Allow", p.accent, look)
            .mr(-NEAR)
            .label("Allow pasting straight into apps")
            .on_press(ShelfState::open_accessibility_settings)
    } else {
        words(
            "No. Shelf copies, you press Ctrl+V",
            look.body(),
            p.secondary,
        )
    };
    line("direct-paste", "Paste straight into apps", now, look)
}

fn line(key: &str, name: &str, value: El, look: &Look) -> El {
    row()
        .key(key)
        .w_full()
        .h(look.with_text(SETTING_HEIGHT))
        .gap(APART)
        .center_y()
        .child(
            words(name, look.body(), look.p.text)
                .grow(1.0)
                .shrink()
                .truncate(),
        )
        .child(value)
}

fn setting(
    key: &str,
    name: &str,
    on: bool,
    look: &Look,
    flip: impl Fn(&mut ShelfState, &mut Tx) + 'static,
    // What it does that its name does not say.
    also: Option<&'static str>,
) -> El {
    let p = look.p;
    let (wide, high) = (look.with_text(SWITCH_WIDTH), look.with_text(SWITCH_HEIGHT));
    let knob = high - RING - RING;
    let mut track = row()
        .size(wide, high)
        .px(RING)
        .radius(pill(high))
        .center_y()
        .fill(if on { p.switch_on } else { p.switch_off });
    if on {
        track = track.justify_end();
    }
    let track = track.child(el().size(knob, knob).radius(pill(knob)).fill(p.knob));
    let mut value = row().shrink().gap(APART).center_y().a11y_hidden();
    if let Some(also) = also {
        value = value.child(words(also, look.body(), p.tertiary).shrink().truncate());
    }
    line(key, name, value.child(track), look)
        .role("switch")
        .description(also.unwrap_or_default())
        .label(name)
        .checked(on)
        .focusable(true)
        .press_on_return()
        .radius(SNUG)
        .on_press(flip)
}

fn agent_reads_label(reads: u64) -> String {
    if reads == 1 {
        "1 read/1h".to_owned()
    } else {
        format!("{reads} reads/1h")
    }
}
