//! Settings: one category rail beside a single detail canvas, switching to top tabs when narrow.

use rune::{El, FocusGroupAxis, Tx, col, el, row};
use shelf_store::HistoryRetention;

use super::{word_button, words};
use crate::qr::qr_display_px;
use crate::state::{SettingsPage, ShelfState, ViewMode};
use crate::theme::{
    APART, BADGE_DOT, BAR_HEIGHT, CARD_RADIUS, CONTROL_RADIUS, EDGE, HAIRLINE, INSET, Look,
    MICRO_GAP, NEAR, RING, SETTING_HEIGHT, SETTINGS_BAR_GAP, SETTINGS_BLOCK_WIDTH, SETTINGS_GAP,
    SETTINGS_RAIL_FROM, SETTINGS_RAIL_WIDTH, SNUG, SWITCH_HEIGHT, SWITCH_WIDTH, TEXT_FADE, TIGHT,
    format_count, pill,
};

pub(super) fn view(s: &ShelfState, window_width: f32, look: &Look) -> El {
    let use_rail = window_width >= look.with_text(SETTINGS_RAIL_FROM);
    s.set_settings_rail_mode(use_rail);

    if use_rail {
        col()
            .key("settings-shell")
            .w_full()
            .h_full()
            .items_center()
            .px(EDGE)
            .pt(APART)
            .pb(SETTINGS_BAR_GAP)
            .child(
                col()
                    .w_full()
                    .max_w(look.with_text(SETTINGS_BLOCK_WIDTH))
                    .grow(1.0)
                    .min_h(0.0)
                    .gap(SETTINGS_BAR_GAP)
                    .child(wide_header(look))
                    .child(
                        row()
                            .w_full()
                            .grow(1.0)
                            .min_h(0.0)
                            .gap(SETTINGS_GAP)
                            .child(rail(s, look))
                            .child(canvas(s, true, look)),
                    ),
            )
    } else {
        col()
            .key("settings-shell")
            .w_full()
            .h_full()
            .pt(NEAR)
            .pb(SETTINGS_BAR_GAP)
            .gap(SETTINGS_BAR_GAP)
            .child(compact_header(s, look))
            .child(canvas(s, false, look))
    }
}

fn wide_header(look: &Look) -> El {
    let p = look.p;
    row()
        .key("bar")
        .w_full()
        .h(look.with_text(BAR_HEIGHT))
        .pr(INSET - NEAR)
        .center_y()
        .child(words("Settings", look.heading(), p.text).role("heading"))
        .child(el().grow(1.0))
        .child(word_button("done", "Done", p.accent, look).on_press(ShelfState::toggle_settings))
}

fn compact_header(s: &ShelfState, look: &Look) -> El {
    let p = look.p;
    if s.settings_page == SettingsPage::Devices && s.phone_pairing.is_some() {
        return row()
            .key("bar")
            .w_full()
            .min_h(look.with_text(BAR_HEIGHT))
            .pl(INSET - NEAR)
            .pr(INSET - NEAR)
            .gap(NEAR)
            .center_y()
            .child(
                word_button("phone-pairing-back", "‹ Devices", p.accent, look)
                    .on_press(ShelfState::dismiss_phone_pairing),
            )
            .child(el().grow(1.0))
            .child(
                word_button("done", "Done", p.accent, look).on_press(ShelfState::toggle_settings),
            );
    }

    let attention = s.settings_attention_page();
    let mut tabs = row()
        .key("settings-tabs")
        .role("tablist")
        .label("Settings")
        .grow(1.0)
        .shrink()
        .flex_wrap()
        .gaps(MICRO_GAP, SNUG)
        .center_y();
    for page in SettingsPage::ALL {
        let active = s.settings_page == page;
        let mut tab = row()
            .key(page.key())
            .role("tab")
            .label(page.label())
            .h(look.with_text(BAR_HEIGHT))
            .px(TIGHT)
            .gap(SNUG)
            .radius(CONTROL_RADIUS)
            .center()
            .checked(active)
            .focusable(true)
            .press_on_return()
            .hover_fill(p.control_hover)
            .press_fill(p.control)
            .on_press(move |st: &mut ShelfState, tx: &mut Tx| st.set_settings_page(page, tx))
            .child(
                words(
                    page.label(),
                    look.body(),
                    if active { p.text } else { p.secondary },
                )
                .a11y_hidden(),
            );
        if active {
            tab = tab.fill(p.control);
        }
        if attention == Some(page) {
            tab = tab.child(attention_dot(look));
        }
        tabs = tabs.child(tab);
    }

    row()
        .key("bar")
        .w_full()
        .min_h(look.with_text(BAR_HEIGHT))
        .pl(INSET)
        .pr(INSET - NEAR)
        .gap(NEAR)
        .items_start()
        .child(tabs)
        .child(word_button("done", "Done", p.accent, look).on_press(ShelfState::toggle_settings))
}

fn rail(s: &ShelfState, look: &Look) -> El {
    let p = look.p;
    let attention = s.settings_attention_page();
    let mut col_el = col()
        .key("settings-rail")
        .role("tablist")
        .label("Settings")
        .w(look.with_text(SETTINGS_RAIL_WIDTH))
        .shrink()
        .gap(MICRO_GAP);
    for page in SettingsPage::ALL {
        let active = s.settings_page == page;
        let mut tab = row()
            .key(page.key())
            .role("tab")
            .label(page.label())
            .w_full()
            .min_h(look.with_text(BAR_HEIGHT))
            .px(NEAR)
            .py(SNUG)
            .gap(SNUG)
            .radius(CONTROL_RADIUS)
            .center_y()
            .checked(active)
            .focusable(true)
            .press_on_return()
            .hover_fill(p.control_hover)
            .press_fill(p.control)
            .on_press(move |st: &mut ShelfState, tx: &mut Tx| st.set_settings_page(page, tx))
            .child(
                words(
                    page.label(),
                    look.body(),
                    if active { p.text } else { p.secondary },
                )
                .grow(1.0)
                .shrink()
                .a11y_hidden(),
            );
        if active {
            tab = tab.fill(p.control);
        }
        if attention == Some(page) {
            tab = tab.child(attention_dot(look));
        }
        col_el = col_el.child(tab);
    }
    col_el
}

fn attention_dot(look: &Look) -> El {
    el().size(BADGE_DOT, BADGE_DOT)
        .radius(pill(BADGE_DOT))
        .fill(look.p.accent)
        .a11y_hidden()
}

fn canvas(s: &ShelfState, use_rail: bool, look: &Look) -> El {
    let inner = match s.settings_page {
        SettingsPage::General => page_scroll(general_page(s, look)),
        SettingsPage::History => page_scroll(history_page(s, look)),
        SettingsPage::Agents => page_scroll(agents_page(s, look)),
        SettingsPage::Devices => {
            if let Some(pairing) = s.phone_pairing.as_ref() {
                phone_pairing_canvas(s, pairing, use_rail, look)
            } else {
                page_scroll(devices_page(s, look))
            }
        }
    };
    let card = card_box(inner, look);
    if use_rail {
        col()
            .key("settings-canvas")
            .grow(1.0)
            .shrink()
            .min_h(0.0)
            .child(card)
    } else {
        col()
            .key("settings-canvas")
            .w_full()
            .grow(1.0)
            .min_h(0.0)
            .px(INSET)
            .child(card)
    }
}

fn card_box(inner: El, look: &Look) -> El {
    let p = look.p;
    col()
        .w_full()
        .grow(1.0)
        .min_h(0.0)
        .fill(p.card)
        .radius(CARD_RADIUS)
        .clip_rounded(CARD_RADIUS)
        .border(HAIRLINE, p.card_edge)
        .child(inner)
}

fn page_scroll(content: El) -> El {
    col()
        .key("settings-list")
        .w_full()
        .grow(1.0)
        .min_h(0.0)
        .scroll(rune::ScrollSpec::default())
        .scroll_edge_fade(TEXT_FADE)
        .child(col().w_full().py(NEAR).child(content))
}

fn divider(look: &Look) -> El {
    el().w_full()
        .px(INSET)
        .child(el().w_full().h(HAIRLINE).fill(look.p.card_edge))
}

fn section_heading(title: &str, look: &Look) -> El {
    row()
        .w_full()
        .px(INSET)
        .pt(NEAR)
        .pb(SNUG)
        .child(words(title, look.heading(), look.p.text).role("heading"))
}

fn label_block(name: &str, also: Option<&str>, look: &Look) -> El {
    let p = look.p;
    let mut b = col()
        .shrink()
        .min_w(0.0)
        .gap(MICRO_GAP)
        .child(words(name, look.body(), p.text).w_full().wrap());
    if let Some(also) = also
        && !also.is_empty()
    {
        b = b.child(words(also, look.detail(), p.tertiary).w_full().wrap());
    }
    b
}

fn general_page(s: &ShelfState, look: &Look) -> El {
    let p = look.p;
    let opens_shortcut = if cfg!(target_os = "macos") {
        "⌘⇧B"
    } else {
        "Ctrl+Shift+B"
    };
    col()
        .w_full()
        .child(view_mode_row(s, look))
        .child(divider(look))
        .child(read_only_row(
            "open-shelf-shortcut",
            "Open Shelf",
            words(opens_shortcut, look.body(), p.secondary),
            false,
            look,
        ))
        .child(divider(look))
        .child(switch_row(
            "open-at-login",
            "Open Shelf when you log in",
            s.login_item_enabled,
            look,
            ShelfState::toggle_login_item,
            None,
        ))
        .child(divider(look))
        .child(pasting_row(s, look))
        .child(divider(look))
        .child(switch_row(
            "site-icons",
            "Show website icons",
            s.show_site_icons,
            look,
            ShelfState::toggle_site_icons,
            // One request without a page, a cookie or a name is still a request.
            Some("Asks each site you copy from"),
        ))
}

fn history_page(s: &ShelfState, look: &Look) -> El {
    col()
        .w_full()
        .child(history_retention_row(s, look))
        .children(retention_confirm_row(s, look))
        .child(divider(look))
        .child(switch_row(
            "sense-ocr",
            "Read text in screenshots",
            s.sense_ocr_enabled,
            look,
            ShelfState::toggle_sense_ocr,
            Some("Runs on mains power"),
        ))
        .child(divider(look))
        .child(sense_meaning_row(s, look))
}

fn agents_page(s: &ShelfState, look: &Look) -> El {
    let p = look.p;
    let agents = &s.agent_policy;
    col()
        .w_full()
        .child(switch_row(
            "agents-read",
            "Read your clips",
            agents.allow_read,
            look,
            |st, _| st.update_agent_policy(|pol| pol.allow_read = !pol.allow_read),
            None,
        ))
        .child(divider(look))
        .child(switch_row(
            "agents-add",
            "Add clips",
            agents.allow_put,
            look,
            |st, _| st.update_agent_policy(|pol| pol.allow_put = !pol.allow_put),
            None,
        ))
        .child(divider(look))
        .child(switch_row(
            "agents-clipboard",
            "Replace your clipboard",
            agents.allow_live_clipboard_write,
            look,
            |st, _| {
                st.update_agent_policy(|pol| {
                    pol.allow_live_clipboard_write = !pol.allow_live_clipboard_write;
                });
            },
            None,
        ))
        .child(divider(look))
        .child(read_only_row(
            "agent-activity",
            "Reads in the last hour",
            words(format_count(s.agent_reads_1h), look.body(), p.secondary),
            false,
            look,
        ))
}

fn devices_page(s: &ShelfState, look: &Look) -> El {
    let p = look.p;
    let mut content = col().w_full();

    if !s.pairing.is_empty() {
        for (idx, peer) in s.pairing.iter().enumerate() {
            if idx > 0 {
                content = content.child(divider(look));
            }
            content = content.child(pending_pairing_row(peer, idx == 0, look));
        }
        content = content.child(divider(look));
    }

    content = content.child(section_heading("Computers", look));
    if s.peers.is_empty() {
        content = content.child(
            row()
                .w_full()
                .min_h(look.with_text(SETTING_HEIGHT))
                .px(INSET)
                .py(NEAR)
                .center_y()
                .child(words("No other computer", look.body(), p.secondary).w_full()),
        );
    } else {
        for (idx, peer) in s.peers.iter().enumerate() {
            if idx > 0 {
                content = content.child(divider(look));
            }
            let status = match &peer.trouble {
                Some(trouble) => trouble.as_str(),
                None if s.sync_active => "Sharing",
                None => "Sharing did not start",
            };
            content = content.child(
                row()
                    .w_full()
                    .min_h(look.with_text(SETTING_HEIGHT))
                    .px(INSET)
                    .py(NEAR)
                    .flex_wrap()
                    .justify_between()
                    .gaps(MICRO_GAP, APART)
                    .center_y()
                    .child(words(peer.name.as_str(), look.body(), p.text).shrink())
                    .child(words(status, look.detail(), p.secondary).shrink()),
            );
        }
    }

    content = content.child(divider(look));
    content = content.child(phones_section(s, look));
    content
}

fn pending_pairing_row(peer: &shelf_sync::PairingRequest, first: bool, look: &Look) -> El {
    let p = look.p;
    let row_key = if first {
        "pairing".to_owned()
    } else {
        format!("pairing-{}", peer.endpoint_id)
    };
    let allow_key = if first {
        "allow".to_owned()
    } else {
        format!("allow-{}", peer.endpoint_id)
    };
    let refuse_key = if first {
        "refuse".to_owned()
    } else {
        format!("refuse-{}", peer.endpoint_id)
    };
    let answer = |key: &str, label: &str, color, allow| {
        let id = peer.endpoint_id.clone();
        word_button(key, label, color, look)
            .label(format!("{label} {}", peer.name))
            .on_press(move |st: &mut ShelfState| st.answer_pairing(id.clone(), allow))
    };

    col()
        .key(row_key)
        .w_full()
        .py(NEAR)
        .gap(SNUG)
        .child(
            words(
                format!("{} wants to share clips", peer.name),
                look.body(),
                p.text,
            )
            .w_full()
            .px(INSET)
            .wrap_anywhere(),
        )
        .child(
            words(peer.code.as_str(), look.code(), p.text)
                .w_full()
                .px(INSET)
                .wrap(),
        )
        .child(
            row()
                .w_full()
                .pl(INSET)
                .pr(INSET - NEAR)
                .flex_wrap()
                .justify_end()
                .gaps(SNUG, NEAR)
                .center_y()
                .child(answer(&refuse_key, "Refuse", p.secondary, false))
                .child(answer(&allow_key, "Allow", p.accent, true)),
        )
}

fn phone_host_key(target: &crate::worker::PhoneHostTarget) -> String {
    match target {
        crate::worker::PhoneHostTarget::Local => "phone-host-local".to_owned(),
        crate::worker::PhoneHostTarget::Peer { endpoint_id, .. } => {
            format!("phone-host-{endpoint_id}")
        }
    }
}

fn busy_word_button(
    key: &str,
    label: &str,
    active_color: rune::Color,
    busy: bool,
    look: &Look,
) -> El {
    if busy {
        row()
            .key(key)
            .label(label)
            .h(look.with_text(BAR_HEIGHT))
            .px(NEAR)
            .radius(CONTROL_RADIUS)
            .center()
            .child(words(label, look.body(), look.p.tertiary).a11y_hidden())
    } else {
        word_button(key, label, active_color, look)
    }
}

fn phones_section(s: &ShelfState, look: &Look) -> El {
    let p = look.p;
    let ready_hosts: Vec<_> = s.phone_hosts.iter().filter(|h| h.is_ready()).collect();
    let selected = s.selected_phone_host();
    let selected_ready = selected.filter(|h| h.is_ready());

    let mut section = col().key("phones-section").w_full();

    if selected_ready.is_some() {
        let pair_label = if s.phone_busy {
            "Pairing…"
        } else {
            "Pair a phone"
        };
        let mut pair_btn = busy_word_button("pair-phone", pair_label, p.accent, s.phone_busy, look);
        if !s.phone_busy {
            pair_btn = pair_btn.on_press(ShelfState::pair_phone);
        }
        section = section.child(
            row()
                .key("phones-header")
                .w_full()
                .min_h(look.with_text(SETTING_HEIGHT))
                .pl(INSET)
                .pr(INSET - NEAR)
                .py(TIGHT)
                .flex_wrap()
                .justify_between()
                .gaps(SNUG, APART)
                .center_y()
                .child(words("Phones", look.heading(), p.text).role("heading"))
                .child(pair_btn),
        );

        if ready_hosts.len() > 1 {
            let active_key = s
                .phone_selected_target
                .as_ref()
                .map(phone_host_key)
                .unwrap_or_default();
            let mut switcher = row()
                .key("phone-host-switcher")
                .role("radiogroup")
                .label("Pair with")
                .focus_group()
                .focus_group_axis(FocusGroupAxis::Horizontal)
                .focus_group_active(active_key)
                .min_w(0.0)
                .max_w_full()
                .shrink()
                .flex_wrap()
                .gaps(MICRO_GAP, SNUG)
                .center_y();
            for candidate in &ready_hosts {
                let active = s.phone_selected_target.as_ref() == Some(&candidate.target);
                let target = candidate.target.clone();
                let key = phone_host_key(&candidate.target);
                let mut btn = row()
                    .key(key)
                    .role("radio")
                    .label(format!("Use {} for phone pairing", candidate.host_name))
                    .h(look.with_text(BAR_HEIGHT))
                    .max_w_full()
                    .min_w(0.0)
                    .shrink()
                    .px(TIGHT)
                    .radius(CONTROL_RADIUS)
                    .center()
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
                if active {
                    btn = btn.fill(p.control);
                }
                switcher = switcher.child(btn);
            }
            section = section.child(
                row()
                    .w_full()
                    .min_h(look.with_text(SETTING_HEIGHT))
                    .px(INSET)
                    .py(NEAR)
                    .flex_wrap()
                    .justify_between()
                    .gaps(NEAR, APART)
                    .center_y()
                    .child(words("Pair with", look.body(), p.text))
                    .child(switcher),
            );
        }
    } else if s.phone_loading {
        section = section.child(
            row()
                .key("phones-header")
                .w_full()
                .min_h(look.with_text(SETTING_HEIGHT))
                .px(INSET)
                .py(TIGHT)
                .flex_wrap()
                .justify_between()
                .gaps(SNUG, APART)
                .center_y()
                .child(words("Phones", look.heading(), p.text).role("heading"))
                .child(words("Checking…", look.body(), p.tertiary)),
        );
    } else {
        let refresh = word_button("phones-refresh", "Refresh", p.accent, look)
            .on_press(ShelfState::refresh_phone_pairing);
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
            .child(
                row()
                    .key("phones-header")
                    .w_full()
                    .min_h(look.with_text(SETTING_HEIGHT))
                    .pl(INSET)
                    .pr(INSET - NEAR)
                    .py(TIGHT)
                    .flex_wrap()
                    .justify_between()
                    .gaps(SNUG, APART)
                    .center_y()
                    .child(words("Phones", look.heading(), p.text).role("heading"))
                    .child(
                        row()
                            .flex_wrap()
                            .gaps(SNUG, NEAR)
                            .center_y()
                            .child(words("No phone inbox", look.body(), p.secondary))
                            .child(refresh),
                    ),
            )
            .child(
                words(detail, look.detail(), p.tertiary)
                    .w_full()
                    .wrap()
                    .px(INSET)
                    .pb(NEAR),
            );
    }

    if let Some(err) = s.phone_error.as_deref() {
        section = section.child(
            words(err, look.detail(), p.danger)
                .key("phone-error")
                .w_full()
                .wrap()
                .px(INSET)
                .pb(NEAR),
        );
    }

    if let Some(host) = selected {
        for token in &host.tokens {
            section = section.child(divider(look));
            let confirming = s.pending_phone_revoke.as_ref().is_some_and(|pending| {
                pending.target == host.target && pending.token_id == token.id
            });
            let token_row = if confirming {
                let cancel_key = format!("phone-revoke-cancel-{}", token.id);
                let confirm_key = format!("phone-revoke-confirm-{}", token.id);
                let mut confirm_btn =
                    busy_word_button(&confirm_key, "Revoke", p.danger, s.phone_busy, look)
                        .label(format!("Confirm revoke {}", token.name));
                if !s.phone_busy {
                    confirm_btn = confirm_btn.on_press(ShelfState::confirm_revoke_phone_token);
                }
                col()
                    .key(format!("phone-token-{}", token.id))
                    .w_full()
                    .py(NEAR)
                    .gap(SNUG)
                    .child(
                        words(format!("Revoke {}?", token.name), look.body(), p.text)
                            .w_full()
                            .px(INSET)
                            .wrap_anywhere(),
                    )
                    .child(
                        row()
                            .w_full()
                            .pl(INSET)
                            .pr(INSET - NEAR)
                            .flex_wrap()
                            .justify_end()
                            .gaps(SNUG, NEAR)
                            .center_y()
                            .child(
                                word_button(&cancel_key, "Cancel", p.secondary, look)
                                    .label(format!("Cancel revoke {}", token.name))
                                    .on_press(ShelfState::cancel_revoke_phone_token),
                            )
                            .child(confirm_btn),
                    )
            } else {
                let window_label = format_token_access(token);
                let target = host.target.clone();
                let token_id = token.id.clone();
                let token_name = token.name.clone();
                let revoke_key = format!("phone-revoke-{}", token.id);
                let mut revoke_btn =
                    busy_word_button(&revoke_key, "Revoke", p.secondary, s.phone_busy, look)
                        .label(format!("Revoke {}", token.name));
                if !s.phone_busy {
                    revoke_btn = revoke_btn.on_press(move |st: &mut ShelfState, tx: &mut Tx| {
                        st.request_revoke_phone_token(
                            target.clone(),
                            token_id.clone(),
                            token_name.clone(),
                            tx,
                        );
                    });
                }
                row()
                    .key(format!("phone-token-{}", token.id))
                    .w_full()
                    .min_h(look.with_text(SETTING_HEIGHT))
                    .pl(INSET)
                    .pr(INSET - NEAR)
                    .py(TIGHT)
                    .gap(APART)
                    .center_y()
                    .child(
                        label_block(token.name.as_str(), Some(window_label.as_str()), look)
                            .grow(1.0),
                    )
                    .child(revoke_btn)
            };
            section = section.child(token_row);
        }
    }

    section
}

fn phone_pairing_canvas(
    s: &ShelfState,
    pairing: &crate::worker::ActivePhonePairing,
    use_rail: bool,
    look: &Look,
) -> El {
    let p = look.p;
    let px = qr_display_px(pairing.qr_side);
    let qr = el()
        .key("phone-pairing-qr")
        .role("img")
        .label("QR code for phone pairing link")
        .size(px, px)
        .radius(CONTROL_RADIUS)
        .pixels(&pairing.qr_pixels)
        .image_filter(rune::ImageFilter::Nearest);
    let copy_label = if pairing.copied {
        "Copied"
    } else {
        "Copy link"
    };
    let mut actions = row()
        .flex_wrap()
        .gaps(SNUG, NEAR)
        .center_y()
        .child(
            word_button("phone-copy-link", copy_label, p.accent, look)
                .on_press(ShelfState::copy_phone_pairing_url),
        )
        .child(
            word_button("phone-pairing-done", "Hide code", p.secondary, look)
                .on_press(ShelfState::dismiss_phone_pairing),
        );

    if use_rail {
        let mut text_details = col()
            .w_full()
            .gap(SNUG)
            .child(
                words("Scan with Shelf on Android", look.heading(), p.text)
                    .role("heading")
                    .w_full()
                    .pl(NEAR)
                    .wrap(),
            )
            .child(
                words(
                    format!("{} on {}", pairing.device_name, pairing.host_name),
                    look.body(),
                    p.secondary,
                )
                .w_full()
                .pl(NEAR)
                .wrap_anywhere(),
            )
            .child(
                words(
                    "Shown once. Disappears when you close Settings.",
                    look.detail(),
                    p.tertiary,
                )
                .w_full()
                .pl(NEAR)
                .wrap(),
            );
        if let Some(err) = s.phone_error.as_deref() {
            text_details = text_details.child(
                words(err, look.detail(), p.danger)
                    .key("phone-error")
                    .w_full()
                    .pl(NEAR)
                    .wrap(),
            );
        }
        actions = actions.pl(0.0);
        row()
            .key("phone-pairing-card")
            .w_full()
            .grow(1.0)
            .min_h(0.0)
            .px(INSET)
            .py(INSET)
            .gap(APART - NEAR)
            .center_y()
            .child(qr)
            .child(
                col()
                    .grow(1.0)
                    .shrink()
                    .min_h(0.0)
                    .max_h_full()
                    .gap(NEAR)
                    .child(
                        col()
                            .w_full()
                            .shrink()
                            .min_h(0.0)
                            .scroll(rune::ScrollSpec::default())
                            .scroll_edge_fade(TEXT_FADE)
                            .child(text_details),
                    )
                    .child(actions),
            )
    } else {
        let mut text_details = col()
            .min_w(0.0)
            .max_w_full()
            .items_center()
            .gap(SNUG)
            .child(
                words("Scan with Shelf on Android", look.heading(), p.text)
                    .role("heading")
                    .max_w_full()
                    .wrap(),
            )
            .child(
                words(
                    format!("{} on {}", pairing.device_name, pairing.host_name),
                    look.body(),
                    p.secondary,
                )
                .max_w_full()
                .wrap_anywhere(),
            )
            .child(
                words(
                    "Shown once. Disappears when you close Settings.",
                    look.detail(),
                    p.tertiary,
                )
                .max_w_full()
                .wrap(),
            );
        if let Some(err) = s.phone_error.as_deref() {
            text_details = text_details.child(
                words(err, look.detail(), p.danger)
                    .key("phone-error")
                    .max_w_full()
                    .wrap(),
            );
        }
        actions = actions.justify_center();
        col()
            .key("phone-pairing-card")
            .w_full()
            .grow(1.0)
            .min_h(0.0)
            .scroll(rune::ScrollSpec::default())
            .scroll_edge_fade(TEXT_FADE)
            .px(INSET)
            .py(INSET)
            .gap(NEAR)
            .items_center()
            .child(qr)
            .child(text_details)
            .child(actions)
    }
}

fn view_mode_row(s: &ShelfState, look: &Look) -> El {
    let p = look.p;
    let hint = if cfg!(target_os = "macos") {
        "⌘\\ switches at any time"
    } else {
        "Ctrl+\\ switches at any time"
    };
    let active_key = format!("layout-{}", s.view_mode.as_str());
    let mut group = row()
        .role("radiogroup")
        .label("Layout")
        .focus_group()
        .focus_group_axis(FocusGroupAxis::Horizontal)
        .focus_group_active(active_key)
        .min_w(0.0)
        .max_w_full()
        .shrink()
        .flex_wrap()
        .gaps(MICRO_GAP, SNUG)
        .center_y();
    for mode in [ViewMode::Strip, ViewMode::Stack] {
        let active = s.view_mode == mode;
        let key = format!("layout-{}", mode.label().to_lowercase());
        let label = format!("{} layout", mode.label());
        let mut btn = row()
            .key(key)
            .role("radio")
            .label(label)
            .h(look.with_text(BAR_HEIGHT))
            .max_w_full()
            .min_w(0.0)
            .shrink()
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
                .shrink()
                .truncate()
                .a11y_hidden(),
            );
        if active {
            btn = btn.fill(p.control);
        }
        group = group.child(btn);
    }
    row()
        .key("view-layout")
        .w_full()
        .min_h(look.with_text(SETTING_HEIGHT))
        .px(INSET)
        .py(NEAR)
        .flex_wrap()
        .justify_between()
        .gaps(NEAR, APART)
        .center_y()
        .child(label_block("Layout", Some(hint), look))
        .child(group)
}

fn history_retention_row(s: &ShelfState, look: &Look) -> El {
    let p = look.p;
    let selected = s
        .pending_retention_confirm
        .map_or(s.history_retention, |(target, _)| target);
    let active_key = format!("retention-{}", selected.as_str());
    let mut group = row()
        .role("radiogroup")
        .label("Keep history")
        .focus_group()
        .focus_group_axis(FocusGroupAxis::Horizontal)
        .focus_group_active(active_key)
        .min_w(0.0)
        .max_w_full()
        .shrink()
        .flex_wrap()
        .gaps(MICRO_GAP, SNUG)
        .center_y();
    for option in HistoryRetention::ALL {
        let active = selected == option;
        let key = format!("retention-{}", option.as_str());
        let label = format!("Keep history for {}", option.label());
        let mut btn = row()
            .key(key)
            .role("radio")
            .label(label)
            .h(look.with_text(BAR_HEIGHT))
            .max_w_full()
            .min_w(0.0)
            .shrink()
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
                .shrink()
                .truncate()
                .a11y_hidden(),
            );
        if active {
            btn = btn.fill(p.control);
        }
        group = group.child(btn);
    }
    row()
        .key("history-retention")
        .w_full()
        .min_h(look.with_text(SETTING_HEIGHT))
        .px(INSET)
        .py(NEAR)
        .flex_wrap()
        .justify_between()
        .gaps(NEAR, APART)
        .center_y()
        .child(words("Keep history", look.body(), p.text))
        .child(group)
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
    let erase = word_button("retention-erase", "Erase", p.danger, look)
        .on_press(ShelfState::confirm_history_retention);
    Some(
        col()
            .key("retention-confirm")
            .w_full()
            .pb(NEAR)
            .gap(SNUG)
            .child(
                words(message, look.body(), p.text)
                    .w_full()
                    .px(INSET)
                    .wrap(),
            )
            .child(
                row()
                    .w_full()
                    .pl(INSET)
                    .pr(INSET - NEAR)
                    .flex_wrap()
                    .justify_end()
                    .gaps(SNUG, NEAR)
                    .center_y()
                    .child(cancel)
                    .child(erase),
            ),
    )
}

fn sense_meaning_row(s: &ShelfState, look: &Look) -> El {
    let p = look.p;
    let indexed =
        (s.vectors_indexed > 0).then(|| format!("{} indexed", format_count(s.vectors_indexed)));
    let switch = switch_row(
        "sense-meaning",
        "Search by meaning",
        s.sense_meaning_search,
        look,
        ShelfState::toggle_sense_meaning_search,
        None,
    )
    .description(indexed.as_deref().unwrap_or_default());
    let mut section = col().key("sense-meaning-row").w_full().child(switch);
    if let Some(count_label) = indexed {
        section = section.child(
            row()
                .w_full()
                .min_h(look.with_text(SETTING_HEIGHT))
                .pl(INSET)
                .pr(INSET - NEAR)
                .py(TIGHT)
                .flex_wrap()
                .justify_between()
                .gaps(SNUG, NEAR)
                .center_y()
                .child(words(count_label, look.detail(), p.tertiary).shrink())
                .child(
                    word_button("clear-vectors", "Clear", p.secondary, look)
                        .label("Clear search index")
                        .on_press(ShelfState::clear_vector_index),
                ),
        );
    }
    section
}

/// Whether Shelf may press the paste keys. Only the system can change it, so this is not a switch.
fn pasting_row(s: &ShelfState, look: &Look) -> El {
    let p = look.p;
    if s.accessibility_granted {
        return read_only_row(
            "direct-paste",
            "Paste straight into apps",
            words("On", look.body(), p.secondary),
            false,
            look,
        );
    }
    if cfg!(target_os = "macos") {
        let allow = word_button("allow-paste", "Allow", p.accent, look)
            .label("Allow pasting straight into apps")
            .on_press(ShelfState::open_accessibility_settings);
        return read_only_row(
            "direct-paste",
            "Paste straight into apps",
            allow,
            true,
            look,
        );
    }
    row()
        .key("direct-paste")
        .w_full()
        .min_h(look.with_text(SETTING_HEIGHT))
        .px(INSET)
        .py(NEAR)
        .flex_wrap()
        .justify_between()
        .gaps(MICRO_GAP, APART)
        .center_y()
        .child(words("Paste straight into apps", look.body(), p.text).shrink())
        .child(words("Shelf copies, you press Ctrl+V", look.detail(), p.secondary).shrink())
}

fn read_only_row(key: &str, name: &str, value: El, trailing_button: bool, look: &Look) -> El {
    let row_el = row()
        .key(key)
        .w_full()
        .min_h(look.with_text(SETTING_HEIGHT));
    let row_el = if trailing_button {
        row_el.pl(INSET).pr(INSET - NEAR).py(TIGHT)
    } else {
        row_el.px(INSET).py(NEAR)
    };
    row_el
        .gap(APART)
        .center_y()
        .child(
            words(name, look.body(), look.p.text)
                .grow(1.0)
                .shrink()
                .min_w(0.0)
                .wrap(),
        )
        .child(value)
}

fn switch_track(on: bool, look: &Look) -> El {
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
    track.child(el().size(knob, knob).radius(pill(knob)).fill(p.knob))
}

fn switch_row(
    key: &str,
    name: &str,
    on: bool,
    look: &Look,
    flip: impl Fn(&mut ShelfState, &mut Tx) + 'static,
    // What it does that its name does not say.
    also: Option<&'static str>,
) -> El {
    row()
        .key(key)
        .w_full()
        .min_h(look.with_text(SETTING_HEIGHT))
        .px(INSET)
        .py(NEAR)
        .gap(APART)
        .center_y()
        .role("switch")
        .description(also.unwrap_or_default())
        .label(name)
        .checked(on)
        .focusable(true)
        .press_on_return()
        .radius(CONTROL_RADIUS)
        .on_press(flip)
        .child(label_block(name, also, look).grow(1.0).a11y_hidden())
        .child(switch_track(on, look).a11y_hidden())
}

fn format_token_access(token: &shelf_sync::InboxTokenSummary) -> String {
    if token.scope == "write-only" {
        return "Write only".to_owned();
    }
    let Some(secs) = token.max_age_secs else {
        return "Full archive".to_owned();
    };
    if secs == 86_400 {
        "Last 24 hours".to_owned()
    } else if secs > 0 && secs % 86_400 == 0 {
        format!("Last {} days", secs / 86_400)
    } else if secs == 3_600 {
        "Last hour".to_owned()
    } else if secs > 0 && secs % 3_600 == 0 {
        format!("Last {} hours", secs / 3_600)
    } else if secs == 60 {
        "Last minute".to_owned()
    } else if secs > 0 && secs % 60 == 0 {
        format!("Last {} minutes", secs / 60)
    } else {
        format!("Last {secs}s")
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
            "Last hour"
        );
        assert_eq!(
            format_token_access(&tok("read-only", Some(7_200))),
            "Last 2 hours"
        );
        assert_eq!(
            format_token_access(&tok("read-write", Some(86_400))),
            "Last 24 hours"
        );
        assert_eq!(
            format_token_access(&tok("read-write", Some(604_800))),
            "Last 7 days"
        );
        assert_eq!(
            format_token_access(&tok("read-write", Some(60))),
            "Last minute"
        );
        assert_eq!(
            format_token_access(&tok("read-write", Some(120))),
            "Last 2 minutes"
        );
        assert_eq!(
            format_token_access(&tok("read-write", Some(90))),
            "Last 90s"
        );
        assert_eq!(format_token_access(&tok("read-write", Some(0))), "Last 0s");
    }
}
