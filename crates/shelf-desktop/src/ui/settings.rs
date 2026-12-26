//! Settings: a few switches in plain words.

use rune::{El, Tx, col, el, row};
use shelf_store::HistoryRetention;

use super::{word_button, words};
use crate::qr::qr_display_px;
use crate::state::{ShelfState, ViewMode};
use crate::theme::{
    APART, BAR_HEIGHT, CONTROL_RADIUS, EDGE, HAIRLINE, Look, NEAR, RING, SETTING_HEIGHT,
    SETTINGS_WIDTH, SNUG, SWITCH_HEIGHT, SWITCH_WIDTH, TEXT_FADE, TIGHT, format_count, pill,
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
                ))
                .child(phones_section(s, look)),
        )
}

fn phones_section(s: &ShelfState, look: &Look) -> El {
    let p = look.p;
    let ready_hosts: Vec<_> = s.phone_hosts.iter().filter(|h| h.is_ready()).collect();
    let selected = s.selected_phone_host();
    let selected_ready = selected.filter(|h| h.is_ready());

    let mut section = col().key("phones-section").w_full().pb(NEAR);

    if let Some(host) = selected_ready {
        let pair_label = if s.phone_busy {
            "Pairing…"
        } else {
            "Pair a phone"
        };
        let mut pair_btn = word_button("pair-phone", pair_label, p.accent, look);
        if !s.phone_busy {
            pair_btn = pair_btn.on_press(ShelfState::pair_phone);
        }
        let header_value = row()
            .shrink()
            .gap(NEAR)
            .center_y()
            .child(
                words(host.host_name.as_str(), look.body(), p.secondary)
                    .shrink()
                    .truncate(),
            )
            .child(pair_btn);
        section = section.child(line("phones-header", "Phones", header_value, look));

        if ready_hosts.len() > 1 {
            let is_stack = s.view_mode == ViewMode::Stack;
            let mut switcher = if is_stack {
                col().key("phone-host-switcher").w_full().gap(SNUG).pb(SNUG)
            } else {
                row()
                    .key("phone-host-switcher")
                    .w_full()
                    .gap(SNUG)
                    .pb(SNUG)
                    .center_y()
            };
            for candidate in &ready_hosts {
                let active = s.phone_selected_target.as_ref() == Some(&candidate.target);
                let target = candidate.target.clone();
                let key = match &candidate.target {
                    crate::worker::PhoneHostTarget::Local => "phone-host-local".to_owned(),
                    crate::worker::PhoneHostTarget::Peer { endpoint_id, .. } => {
                        format!("phone-host-{endpoint_id}")
                    }
                };
                let mut btn = row()
                    .key(key)
                    .label(format!("Use {} for phone pairing", candidate.host_name))
                    .h(look.with_text(BAR_HEIGHT))
                    .px(TIGHT)
                    .radius(CONTROL_RADIUS)
                    .checked(active)
                    .focusable(true)
                    .press_on_return()
                    .hover_fill(p.control_hover)
                    .press_fill(p.control)
                    .on_press(move |st: &mut ShelfState, tx: &mut Tx| {
                        st.select_phone_host(target.clone(), tx);
                    })
                    .child(
                        words(
                            candidate.host_name.as_str(),
                            look.body(),
                            if active { p.text } else { p.secondary },
                        )
                        .shrink()
                        .truncate()
                        .a11y_hidden(),
                    );
                btn = if is_stack {
                    btn.w_full().center_y()
                } else {
                    btn.shrink().center()
                };
                if active {
                    btn = btn.fill(p.control);
                }
                switcher = switcher.child(btn);
            }
            section = section.child(switcher);
        }
    } else if s.phone_loading {
        section = section.child(line(
            "phones-header",
            "Phones",
            words("Checking…", look.body(), p.tertiary),
            look,
        ));
    } else {
        let refresh = word_button("phones-refresh", "Refresh", p.accent, look)
            .on_press(ShelfState::refresh_phone_pairing);
        let value = row()
            .shrink()
            .gap(NEAR)
            .center_y()
            .child(words("No phone inbox", look.body(), p.secondary))
            .child(refresh);
        let detail = s
            .phone_hosts
            .iter()
            .find_map(|h| {
                if h.inbox_running && h.public_url.is_none() {
                    Some(format!(
                        "{}: inbox running without an HTTPS public URL",
                        h.host_name
                    ))
                } else {
                    h.error.clone()
                }
            })
            .unwrap_or_else(|| "Run shelf inbox serve behind tailscale serve".to_owned());
        section = section
            .child(line("phones-header", "Phones", value, look))
            .child(words(detail, look.detail(), p.tertiary).w_full().pb(SNUG));
    }

    if let Some(err) = s.phone_error.as_deref() {
        section = section.child(
            words(err, look.detail(), p.secondary)
                .key("phone-error")
                .w_full()
                .pb(SNUG),
        );
    }

    if let Some(pairing) = s.phone_pairing.as_ref() {
        let px = qr_display_px(pairing.qr_side);
        let qr = el()
            .key("phone-pairing-qr")
            .role("img")
            .label("QR code for phone pairing link")
            .size(px, px)
            .shrink()
            .radius(CONTROL_RADIUS)
            .pixels(&pairing.qr_pixels)
            .image_filter(rune::ImageFilter::Nearest);
        let copy_label = if pairing.copied {
            "Copied"
        } else {
            "Copy link"
        };
        let actions = row()
            .gap(NEAR)
            .center_y()
            .child(
                word_button("phone-copy-link", copy_label, p.accent, look)
                    .on_press(ShelfState::copy_phone_pairing_url),
            )
            .child(
                word_button("phone-pairing-done", "Done", p.secondary, look)
                    .on_press(ShelfState::dismiss_phone_pairing),
            );
        let details = col()
            .w_full()
            .grow(1.0)
            .shrink()
            .gap(SNUG)
            .child(words("Scan with Shelf on Android", look.heading(), p.text).w_full())
            .child(
                words(
                    format!("{} on {}", pairing.device_name, pairing.host_name),
                    look.body(),
                    p.secondary,
                )
                .w_full()
                .shrink()
                .truncate(),
            )
            .child(
                words(
                    "Shown once. Disappears when you close Settings.",
                    look.detail(),
                    p.tertiary,
                )
                .w_full(),
            )
            .child(actions);
        let card = if s.view_mode == ViewMode::Stack {
            col()
                .key("phone-pairing-card")
                .w_full()
                .px(NEAR)
                .py(NEAR)
                .mb(SNUG)
                .gap(NEAR)
                .radius(CONTROL_RADIUS)
                .border(HAIRLINE, p.card_edge)
                .child(qr)
                .child(details)
        } else {
            row()
                .key("phone-pairing-card")
                .w_full()
                .px(NEAR)
                .py(NEAR)
                .mb(SNUG)
                .gap(APART)
                .center_y()
                .radius(CONTROL_RADIUS)
                .border(HAIRLINE, p.card_edge)
                .child(qr)
                .child(details)
        };
        section = section.child(card);
    }

    if let Some(host) = selected {
        for token in &host.tokens {
            let window_label = format_token_access(token);
            let target = host.target.clone();
            let token_id = token.id.clone();
            let revoke_key = format!("phone-revoke-{}", token.id);
            let revoke_btn = word_button(&revoke_key, "Revoke", p.secondary, look)
                .label(format!("Revoke {}", token.name))
                .on_press(move |st: &mut ShelfState, tx: &mut Tx| {
                    st.revoke_phone_token(target.clone(), token_id.clone(), tx);
                });
            let row_el = row()
                .key(format!("phone-token-{}", token.id))
                .w_full()
                .h(look.with_text(SETTING_HEIGHT))
                .gap(APART)
                .center_y()
                .child(
                    words(token.name.as_str(), look.body(), p.text)
                        .grow(1.0)
                        .shrink()
                        .truncate(),
                )
                .child(words(window_label, look.detail(), p.tertiary))
                .child(revoke_btn);
            section = section.child(row_el);
        }
    }

    section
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

fn format_token_access(token: &shelf_sync::InboxTokenSummary) -> String {
    if token.scope == "write-only" {
        return "Write only".to_owned();
    }
    let Some(secs) = token.max_age_secs else {
        return "Full archive".to_owned();
    };
    if secs == 86_400 {
        "24h window".to_owned()
    } else if secs > 0 && secs % 86_400 == 0 {
        format!("{}d window", secs / 86_400)
    } else if secs > 0 && secs % 3_600 == 0 {
        format!("{}h window", secs / 3_600)
    } else if secs > 0 && secs % 60 == 0 {
        format!("{}m window", secs / 60)
    } else {
        format!("{secs}s window")
    }
}

fn agent_reads_label(reads: u64) -> String {
    if reads == 1 {
        "1 read/1h".to_owned()
    } else {
        format!("{reads} reads/1h")
    }
}

#[cfg(test)]
mod tests {
    use shelf_sync::InboxTokenSummary;

    use super::format_token_access;

    fn tok(scope: &str, max_age_secs: Option<u64>) -> InboxTokenSummary {
        InboxTokenSummary {
            id: "tok_1".to_owned(),
            name: "Phone".to_owned(),
            scope: scope.to_owned(),
            created_at_ms: 0,
            revoked_at_ms: None,
            max_age_secs,
        }
    }

    #[test]
    fn format_token_access_handles_scopes_and_windows() {
        assert_eq!(format_token_access(&tok("write-only", None)), "Write only");
        assert_eq!(
            format_token_access(&tok("write-only", Some(86_400))),
            "Write only"
        );
        assert_eq!(
            format_token_access(&tok("read-write", None)),
            "Full archive"
        );
        assert_eq!(
            format_token_access(&tok("read-only", Some(3_600))),
            "1h window"
        );
        assert_eq!(
            format_token_access(&tok("read-write", Some(86_400))),
            "24h window"
        );
        assert_eq!(
            format_token_access(&tok("read-write", Some(604_800))),
            "7d window"
        );
        assert_eq!(
            format_token_access(&tok("read-write", Some(120))),
            "2m window"
        );
        assert_eq!(
            format_token_access(&tok("read-write", Some(90))),
            "90s window"
        );
        assert_eq!(
            format_token_access(&tok("read-write", Some(0))),
            "0s window"
        );
    }
}
