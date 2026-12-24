//! Anomaly Rune view tree for Shelf: macOS translucent frosted glass bottom bar, instant search
//! input, filter chips, virtualised horizontal card strip (`virtual_cols`), bespoke per-type cards,
//! `Space` quick preview, and Settings drawer.

use std::borrow::Cow;
use std::rc::Rc;

use rune::{
    Color, Cx, El, InputMode, IntoTextStr, ScrollSpec, Span, SurfaceFit, SystemMaterial, TextStyle,
    Tx, col, el, row, text, text_input,
};
use shelf_protocol::{ContentKind, ItemDetails};

use crate::list::Slot;
use crate::model::{CardItem, FilterTab, SharedSpans};
use crate::notice::Notice;
use crate::state::{Panel, ShelfState};
use crate::theme::{
    CARD_GAP, CARD_HEIGHT, CARD_RADIUS, CARD_WIDTH, Palette, color_from_argb, format_bytes,
    format_count, format_relative_time, header_tint,
};

#[inline]
fn sans(content: impl IntoTextStr, size: f32, weight: f32, color: Color) -> El {
    text(content)
        .font(TextStyle::new(size, weight))
        .color(color)
}

#[inline]
fn mono(content: impl IntoTextStr, size: f32, weight: f32, color: Color) -> El {
    text(content)
        .font(TextStyle::new(size, weight).mono())
        .color(color)
}

/// The syntax colours for this theme, or none.
fn spans_for(spans: Option<&SharedSpans>, dark: bool) -> Rc<[Span]> {
    spans.map_or_else(
        || Rc::from([]),
        |(on_dark, on_light)| Rc::clone(if dark { on_dark } else { on_light }),
    )
}

/// The one line shown after the shelf has gone.
fn notice_bar(s: &ShelfState, p: Palette) -> El {
    let mut bar = row()
        .key("notice-bar")
        .w_full()
        .h_full()
        .px(16.0)
        .gap(12.0)
        .center_y()
        .fill(p.modal_bg);
    if let Some(notice) = &s.notice {
        bar = bar
            .child(sans(notice.text(), 13.0, 400.0, p.text))
            .child(el().grow(1.0));
        if let Some(action) = notice.action() {
            bar = bar.child(
                row()
                    .key("notice-action")
                    .label(action)
                    .on_press(ShelfState::open_accessibility_settings)
                    .child(sans(action, 13.0, 500.0, p.accent)),
            );
        }
    }
    bar
}

/// Root Rune view function rendered at 60/120 Hz on Metal.
pub(crate) fn view(s: &ShelfState, cx: &mut Cx<ShelfState>) -> El {
    let dark = cx.system_dark();
    let p = Palette::for_mode(dark);

    if s.panel == Panel::NoticeBar {
        return notice_bar(s, p);
    }

    let mut root = el()
        .key("shelf-root")
        .w_full()
        .h_full()
        .system_material(SystemMaterial::Popover)
        .fill(p.backdrop_tint)
        .border(1.0, p.top_border)
        .child(
            col()
                .w_full()
                .h_full()
                .px(16.0)
                .py(12.0)
                .gap(10.0)
                .child(top_bar(s, p))
                .child(card_strip(s, p, dark))
                .child(footer_hints(s, p)),
        );

    if s.preview_open
        && let Some(item) = s.list.selected_card()
    {
        root = root.child(preview_overlay(s, item, p, dark));
    } else if s.settings_open {
        root = root.child(settings_overlay(s, p));
    }

    root
}

fn top_bar(s: &ShelfState, p: Palette) -> El {
    let placeholder_text = if s.total_active > 0 {
        format!(
            "Search {} clips… (type:code, app:arc, is:saved)",
            format_count(s.total_active)
        )
    } else {
        "Search clipboard history…".to_owned()
    };

    let search_style = TextStyle::new(13.5, 400.0);

    let mut search_box = row()
        .key("search-wrap")
        .w(372.0)
        .h(32.0)
        .radius(9.0)
        .px(11.0)
        .py(5.0)
        .gap(6.0)
        .fill(p.search_bg)
        .border(1.0, p.search_border)
        .center_y()
        .child(
            text_input(&s.search_edit, search_style)
                .key("search-input")
                .label("Search clipboard history")
                .grow(1.0)
                .shrink()
                .color(p.text)
                .single_line()
                .input_mode(InputMode::Search)
                .placeholder(placeholder_text, p.text_muted)
                .on_edit(|st: &mut ShelfState| &mut st.search_edit)
                .on_input_change(ShelfState::search_if_edited),
        );

    if !s.search_edit.text.is_empty() {
        search_box = search_box.child(
            el().key("btn-clear-search")
                .label("Clear search")
                .size(18.0, 18.0)
                .radius(9.0)
                .center()
                .fill(p.pill_bg)
                .on_press(|st: &mut ShelfState, tx: &mut Tx| {
                    st.clear_search(tx);
                    tx.focus("search-input", false);
                })
                .child(sans("×", 12.0, 600.0, p.text_secondary)),
        );
    }

    let mut chips = row().key("filter-chips").gap(6.0).center_y();
    for &tab in FilterTab::ALL {
        let active = s.active_filter == tab;
        chips = chips.child(
            row()
                .key(format!("chip-{}", tab.label()))
                .label(format!("Filter {}", tab.label()))
                .h(28.0)
                .px(10.0)
                .radius(8.0)
                .center()
                .fill(if active { p.chip_bg_active } else { p.chip_bg })
                .border(
                    1.0,
                    if active {
                        p.accent.alpha(0.55)
                    } else {
                        Color {
                            r: 0.0,
                            g: 0.0,
                            b: 0.0,
                            a: 0.0,
                        }
                    },
                )
                .on_press(move |st: &mut ShelfState, tx: &mut Tx| {
                    st.set_filter(tab, tx);
                })
                .child(sans(
                    tab.label(),
                    12.0,
                    if active { 600.0 } else { 500.0 },
                    if active { p.accent } else { p.text_secondary },
                )),
        );
    }

    let settings_btn = row()
        .key("btn-settings")
        .label("Shelf Settings")
        .h(28.0)
        .px(10.0)
        .radius(8.0)
        .center()
        .fill(if s.settings_open {
            p.chip_bg_active
        } else {
            p.chip_bg
        })
        .on_press(ShelfState::toggle_settings)
        .child(sans(
            "Settings",
            12.0,
            500.0,
            if s.settings_open {
                p.accent
            } else {
                p.text_secondary
            },
        ));

    row()
        .key("top-bar")
        .w_full()
        .h(34.0)
        .gap(12.0)
        .center_y()
        .child(search_box)
        .child(chips)
        .child(el().grow(1.0))
        .child(settings_btn)
}

fn card_strip(s: &ShelfState, p: Palette, dark: bool) -> El {
    if s.list.is_empty() {
        let msg = if s.search_edit.text.is_empty() {
            "Copy anything — text, code, links, colours, images, or files — to see it here."
        } else {
            "No matching clipboard items."
        };
        return el()
            .key("empty-strip")
            .w_full()
            .h(CARD_HEIGHT)
            .center()
            .child(sans(msg, 14.0, 400.0, p.text_muted));
    }

    row()
        .key("strip")
        .w_full()
        .h(CARD_HEIGHT + 4.0)
        .scroll_x()
        .scroll_x_wheel(true)
        .scroll_margin(16.0)
        .child(
            row()
                .key("cards")
                .h(CARD_HEIGHT)
                .gap(CARD_GAP)
                .virtual_cols(
                    s.list.len(),
                    CARD_WIDTH + CARD_GAP,
                    |st: &ShelfState, i| Cow::Owned(st.list.slots()[i].id.to_string()),
                    move |st: &ShelfState, i| render_card(st, i, p, dark),
                )
                .virtual_rows_version(s.list.order_version())
                .virtual_rows_append_only()
                .on_visible_rows(|st: &mut ShelfState, range| {
                    st.on_visible(range);
                    false
                }),
        )
}

fn render_card(s: &ShelfState, idx: usize, p: Palette, dark: bool) -> El {
    let slot = &s.list.slots()[idx];
    let id = slot.id;
    let selected = s.list.selected() == Some(id);
    let Some(item) = slot.card.as_deref() else {
        return el().key(id.to_string()).size(slot.width, CARD_HEIGHT);
    };

    let tint = header_tint(item.accent_argb, item.is_agent, dark);
    let badge_slot = if idx < 9 {
        if cfg!(target_os = "macos") {
            Some(format!("⌘{}", idx + 1))
        } else {
            Some(format!("^{}", idx + 1))
        }
    } else {
        None
    };

    let icon_el = if let Some(icon_img) = item.icon_hash.and_then(|h| s.icons.get(h)) {
        el().size(18.0, 18.0)
            .radius(4.0)
            .pixels_fit(icon_img.pixels(), SurfaceFit::Fit)
    } else {
        let dot_color = if item.is_agent {
            p.agent_accent
        } else if let Some(argb) = item.accent_argb {
            color_from_argb(argb)
        } else {
            p.accent
        };
        el().size(10.0, 10.0).radius(5.0).fill(dot_color)
    };

    let mut header = row()
        .w_full()
        .h(38.0)
        .px(11.0)
        .py(5.0)
        .gap(8.0)
        .center_y()
        .fill(tint)
        .child(icon_el)
        .child(
            col()
                .grow(1.0)
                .shrink()
                .gap(1.0)
                .child(sans(item.source_name.as_str(), 12.0, 600.0, p.text).truncate())
                .child(sans(
                    format_relative_time(slot.recency_ms, s.now_ms),
                    10.0,
                    400.0,
                    p.text_muted,
                )),
        );

    if item.is_agent {
        header = header.child(
            el().px(5.0)
                .py(2.0)
                .radius(5.0)
                .fill(p.agent_pill_bg)
                .child(sans("AGENT", 9.0, 600.0, p.agent_accent)),
        );
    }
    if item.is_saved {
        header = header.child(sans("★", 13.0, 500.0, p.star_gold));
    }
    if let Some(shortcut) = badge_slot {
        header = header.child(el().px(5.0).py(2.0).radius(5.0).fill(p.pill_bg).child(sans(
            shortcut,
            10.0,
            600.0,
            p.text_secondary,
        )));
    }

    let body = render_card_body(s, slot, item, p, dark);

    let whereabouts = s.whereabouts(id);
    let away = whereabouts.line();
    let footer = row().w_full().h(26.0).px(11.0).center_y().child(
        sans(
            away.unwrap_or_else(|| item.footer_badge.clone()),
            10.5,
            400.0,
            p.text_muted,
        )
        .truncate(),
    );

    col()
        .key(id.to_string())
        .size(CARD_WIDTH, CARD_HEIGHT)
        .radius(CARD_RADIUS)
        .clip_rounded(CARD_RADIUS)
        .fill(if selected {
            p.card_bg_selected
        } else {
            p.card_bg
        })
        .border(
            if selected { 2.0 } else { 1.0 },
            if selected {
                p.card_border_selected
            } else {
                p.card_border
            },
        )
        .on_press(move |st: &mut ShelfState, tx: &mut Tx| st.click_card(id, tx))
        .child(header)
        .child(body)
        .child(footer)
}

fn render_card_body(s: &ShelfState, slot: &Slot, item: &CardItem, p: Palette, dark: bool) -> El {
    let body_h = CARD_HEIGHT - 38.0 - 26.0;

    match &item.details {
        ItemDetails::Colour(c) => {
            let swatch = Color::srgba_u8(c.r, c.g, c.b, c.a);
            let fg = if c.is_light() {
                Color::srgb(0x11_18_27)
            } else {
                Color::srgb(0xF9_FA_FB)
            };
            let fg_sub = fg.alpha(0.84);
            col()
                .w_full()
                .h(body_h)
                .padding(14.0)
                .center()
                .gap(4.0)
                .fill(swatch)
                .child(mono(c.to_hex(), 20.0, 600.0, fg))
                .child(mono(c.to_rgb_css(), 11.0, 400.0, fg_sub))
                .child(mono(c.to_hsl_css(), 10.5, 400.0, fg_sub))
        }
        ItemDetails::Image(meta) => {
            if let Some(img) = meta.thumb_hash.and_then(|h| s.thumbs.get(h)) {
                let picture = || {
                    el().w_full()
                        .h(body_h)
                        .pixels_fit(img.pixels(), SurfaceFit::Fill)
                };
                let arrived = s.whereabouts(item.id).progress();
                if arrived >= 1.0 {
                    return picture().fill(p.code_bg);
                }
                // The part that has arrived is in full colour.
                el().w_full()
                    .h(body_h)
                    .fill(p.code_bg)
                    .child(picture().grayscale(1.0).opacity(0.35))
                    .child(
                        el().pin(Some(0.0), None, Some(0.0), Some(0.0))
                            .w_frac(arrived)
                            .clip_x()
                            .child(picture().w(slot.width)),
                    )
            } else {
                col()
                    .w_full()
                    .h(body_h)
                    .center()
                    .gap(4.0)
                    .fill(p.code_bg)
                    .child(sans(meta.format.label(), 18.0, 600.0, p.accent))
                    .child(mono(
                        format!("{}×{}", meta.width, meta.height),
                        12.0,
                        400.0,
                        p.text_muted,
                    ))
            }
        }
        ItemDetails::Code(meta) => {
            let spans = spans_for(slot.spans.as_ref(), dark);
            col()
                .w_full()
                .h(body_h)
                .clip_y()
                .padding(10.0)
                .gap(6.0)
                .fill(p.code_bg)
                .child(row().gap(6.0).child(
                    el().px(6.0).py(2.0).radius(5.0).fill(p.pill_bg).child(mono(
                        meta.language.label(),
                        10.0,
                        500.0,
                        p.accent,
                    )),
                ))
                .child(
                    text(item.body_preview.as_str())
                        .font(TextStyle::new(11.0, 400.0).mono().lh(15.0))
                        .color(p.text)
                        .spans_shared(spans)
                        .wrap(),
                )
        }
        ItemDetails::Link(meta) => {
            let title = meta
                .title
                .as_deref()
                .filter(|t| !t.is_empty())
                .unwrap_or(meta.host.as_str());
            col()
                .w_full()
                .h(body_h)
                .clip_y()
                .padding(12.0)
                .gap(7.0)
                .items_start()
                .child(
                    el().px(7.0)
                        .py(3.0)
                        .radius(6.0)
                        .fill(p.chip_bg_active)
                        .child(sans(meta.host.as_str(), 10.5, 600.0, p.accent)),
                )
                .child(sans(title, 13.0, 600.0, p.text).wrap().max_lines(3))
                .child(
                    mono(meta.url.as_str(), 10.5, 400.0, p.text_muted)
                        .wrap_anywhere()
                        .max_lines(2),
                )
        }
        ItemDetails::File(meta) => {
            let primary = meta.entries.first();
            let ext_label = primary
                .and_then(|e| e.extension.as_deref())
                .map(str::to_ascii_uppercase)
                .unwrap_or_else(|| "FILE".to_owned());
            let name = primary.map(|e| e.file_name.as_str()).unwrap_or("File");
            let path_hint = primary.map(|e| e.path.as_str()).unwrap_or("");
            let extra = if meta.entries.len() > 1 {
                Some(format!("+{} more files", meta.entries.len() - 1))
            } else {
                None
            };
            let mut body = col()
                .w_full()
                .h(body_h)
                .clip_y()
                .padding(12.0)
                .gap(6.0)
                .items_start()
                .child(
                    el().px(8.0)
                        .py(3.0)
                        .radius(6.0)
                        .fill(p.pill_bg)
                        .child(mono(ext_label, 11.0, 600.0, p.accent)),
                )
                .child(sans(name, 13.0, 600.0, p.text).wrap_anywhere().max_lines(2))
                .child(
                    mono(path_hint, 10.0, 400.0, p.text_muted)
                        .wrap_anywhere()
                        .max_lines(2),
                );
            if let Some(more) = extra {
                body = body.child(sans(more, 11.0, 500.0, p.text_secondary));
            }
            body
        }
        ItemDetails::Text(meta) => {
            let mut body = col().w_full().h(body_h).clip_y().padding(12.0).gap(6.0);
            if let Some(hint) = meta.token_hint {
                let label = match hint {
                    shelf_protocol::TokenHint::Uuid => "UUID",
                    shelf_protocol::TokenHint::Jwt => "JWT",
                    shelf_protocol::TokenHint::Email => "EMAIL",
                    shelf_protocol::TokenHint::IpAddress => "IP",
                    shelf_protocol::TokenHint::UnixTimestamp => "EPOCH",
                    shelf_protocol::TokenHint::GitSha => "GIT SHA",
                    shelf_protocol::TokenHint::FilePath => "PATH",
                };
                body = body.items_start().child(
                    el().px(6.0)
                        .py(2.0)
                        .radius(5.0)
                        .fill(p.pill_bg)
                        .child(sans(label, 9.5, 600.0, p.accent)),
                );
                body = body.child(
                    mono(item.body_preview.as_str(), 12.0, 400.0, p.text)
                        .wrap_anywhere()
                        .max_lines(5),
                );
            } else {
                body = body.child(
                    text(item.body_preview.as_str())
                        .font(TextStyle::new(12.5, 400.0).lh(17.5))
                        .color(p.text)
                        .wrap(),
                );
            }
            body
        }
    }
}

fn footer_hints(s: &ShelfState, p: Palette) -> El {
    let notice = s.notice.as_ref().map(Notice::text);
    let left_status = if let Some(ref notice) = notice {
        notice.as_str()
    } else if cfg!(target_os = "macos") {
        "↩ Paste  ·  ⇧↩ Plain  ·  Space Preview  ·  ⌘S Save  ·  ⌘⌫ Delete  ·  ⌘1–9 Quick Paste  ·  Esc Close"
    } else {
        "↩ Paste  ·  ⇧↩ Plain  ·  Space Preview  ·  Ctrl+S Save  ·  Ctrl+⌫ Delete  ·  Ctrl+1–9 Quick Paste  ·  Esc Close"
    };
    if let Some(peer) = s.pairing.first() {
        let answer = |label: &'static str, allow: bool| {
            row()
                .key(label)
                .label(format!("{label} {}", peer.name))
                .on_press(move |st: &mut ShelfState| st.answer_pairing(allow))
                .child(sans(label, 12.0, 600.0, p.accent))
        };
        return row()
            .key("pairing")
            .w_full()
            .h(18.0)
            .gap(16.0)
            .center_y()
            .child(sans(
                format!(
                    "{} wants to share this history. It should show {}.",
                    peer.name, peer.code
                ),
                12.0,
                400.0,
                p.text,
            ))
            .child(answer("Allow", true))
            .child(answer("Refuse", false));
    }
    row()
        .key("footer")
        .w_full()
        .h(18.0)
        .center_y()
        .child(sans(left_status.to_owned(), 11.0, 400.0, p.text_muted))
        .child(el().grow(1.0))
        .child(sans(
            format!("{} shown", s.list.len()),
            11.0,
            500.0,
            p.text_muted,
        ))
}

fn preview_overlay(s: &ShelfState, item: &CardItem, p: Palette, dark: bool) -> El {
    let preview_body = if item.kind == ContentKind::Image {
        let img_opt = s.preview_image.as_ref().or_else(|| {
            if let ItemDetails::Image(ref m) = item.details {
                m.thumb_hash.and_then(|h| s.thumbs.get(h))
            } else {
                None
            }
        });
        if let Some(img) = img_opt {
            el().key("preview-image")
                .w_full()
                .grow(1.0)
                .min_h(0.0)
                .radius(9.0)
                .fill(p.code_bg)
                .pixels_fit(img.pixels(), SurfaceFit::Fit)
        } else {
            col()
                .w_full()
                .grow(1.0)
                .min_h(0.0)
                .center()
                .radius(9.0)
                .fill(p.code_bg)
                .child(sans(item.footer_badge.as_str(), 13.0, 500.0, p.text_muted))
        }
    } else {
        let body = s
            .preview_full_text
            .as_deref()
            .unwrap_or(item.body_preview.as_str());
        let on_card = s
            .list
            .selected_index()
            .and_then(|at| s.list.slots()[at].spans.as_ref());
        let spans = spans_for(s.preview_spans.as_ref().or(on_card), dark);

        let text_el = if item.kind == ContentKind::Code {
            text(body)
                .font(TextStyle::new(12.0, 400.0).mono().lh(17.0))
                .color(p.text)
                .spans_shared(spans)
                .wrap()
        } else {
            text(body)
                .font(TextStyle::new(12.5, 400.0).lh(18.0))
                .color(p.text)
                .wrap()
        };

        col()
            .key("preview-scroll")
            .w_full()
            .grow(1.0)
            .min_h(0.0)
            .scroll(ScrollSpec {
                stick_bottom: false,
            })
            .padding(12.0)
            .radius(9.0)
            .fill(p.code_bg)
            .child(text_el)
    };

    el().key("preview-overlay")
        .w_full()
        .h_full()
        .pin(Some(0.0), Some(0.0), Some(0.0), Some(0.0))
        .center()
        .child(
            el().key("preview-scrim")
                .w_full()
                .h_full()
                .pin(Some(0.0), Some(0.0), Some(0.0), Some(0.0))
                .fill(p.modal_scrim)
                .on_press(|st: &mut ShelfState, _tx: &mut Tx| {
                    st.close_preview();
                }),
        )
        .child(
            col()
                .key("preview-card")
                .size(720.0, 268.0)
                .radius(14.0)
                .padding(16.0)
                .gap(10.0)
                .fill(p.modal_bg)
                .border(1.0, p.card_border_selected)
                .child(
                    row()
                        .w_full()
                        .center_y()
                        .child(sans(
                            format!("{} · {}", item.source_name, item.footer_badge),
                            13.0,
                            600.0,
                            p.text,
                        ))
                        .child(el().grow(1.0))
                        .child(sans("Space or Esc to close", 11.0, 400.0, p.text_muted)),
                )
                .child(preview_body),
        )
}

fn settings_overlay(s: &ShelfState, p: Palette) -> El {
    let stats_line = match s.stats {
        Some(st) => format!(
            "{} clips · {} apps · {} SQLite DB",
            format_count(st.active_items),
            st.source_apps,
            format_bytes(st.db_bytes)
        ),
        None => "Loading store stats…".to_owned(),
    };
    let ax_line = format!(
        "{} · {}",
        if cfg!(target_os = "macos") {
            if s.accessibility_granted {
                "Accessibility: Granted (direct ⌘V)"
            } else {
                "Accessibility: Copy-only fallback"
            }
        } else if s.accessibility_granted {
            "Auto-paste: Active (Ctrl+V injector ready)"
        } else {
            "Auto-paste: Copy-only fallback (install wtype or xdotool)"
        },
        if s.ipc_listening {
            "IPC: Active"
        } else {
            "IPC: Shared with shelf watch"
        }
    );
    let sync_line = if s.sync_peer_count == 0 {
        "Sync: Local only (pair devices with `shelf sync pair`)".to_owned()
    } else if s.sync_active {
        let noun = if s.sync_peer_count == 1 {
            "peer"
        } else {
            "peers"
        };
        format!(
            "Sync: {} paired {noun} · Sovereign E2EE P2P active",
            s.sync_peer_count
        )
    } else {
        let noun = if s.sync_peer_count == 1 {
            "peer"
        } else {
            "peers"
        };
        format!("Sync: {} paired {noun} · Starting…", s.sync_peer_count)
    };

    el().key("settings-overlay")
        .w_full()
        .h_full()
        .pin(Some(0.0), Some(0.0), Some(0.0), Some(0.0))
        .center()
        .child(
            el().key("settings-scrim")
                .w_full()
                .h_full()
                .pin(Some(0.0), Some(0.0), Some(0.0), Some(0.0))
                .fill(p.modal_scrim)
                .on_press(|st: &mut ShelfState, _tx: &mut Tx| {
                    st.settings_open = false;
                }),
        )
        .child(
            col()
                .key("settings-card")
                .size(560.0, 290.0)
                .radius(14.0)
                .padding(18.0)
                .gap(9.0)
                .fill(p.modal_bg)
                .border(1.0, p.card_border_selected)
                .child(
                    row()
                        .w_full()
                        .center_y()
                        .child(sans("Shelf Settings", 15.0, 600.0, p.text))
                        .child(el().grow(1.0))
                        .child(
                            el().px(8.0)
                                .py(3.0)
                                .radius(6.0)
                                .fill(p.chip_bg_active)
                                .child(sans(
                                    if cfg!(target_os = "macos") {
                                        "Hotkey: ⌘ ⇧ B"
                                    } else {
                                        "Hotkey: Ctrl+Shift+B"
                                    },
                                    11.0,
                                    600.0,
                                    p.accent,
                                )),
                        ),
                )
                .child(sans(stats_line, 12.0, 400.0, p.text_secondary))
                .child(sans(ax_line, 12.0, 400.0, p.text_secondary))
                .child(sans(sync_line, 12.0, 400.0, p.text_secondary))
                .child(toggle_row(
                    "Launch at Login",
                    s.login_item_enabled,
                    p,
                    |st, _tx| {
                        let next = !st.login_item_enabled;
                        if rune::login_item::set_enabled(next).is_ok() {
                            st.login_item_enabled = next;
                        }
                    },
                ))
                .child(toggle_row(
                    "Agent Read Access (shelf CLI & MCP)",
                    s.agent_policy.allow_read,
                    p,
                    |st, _tx| {
                        st.update_agent_policy(|p| p.allow_read = !p.allow_read);
                    },
                ))
                .child(toggle_row(
                    "Agent Write & Live Clipboard (shelf put --copy)",
                    s.agent_policy.allow_put && s.agent_policy.allow_live_clipboard_write,
                    p,
                    |st, _tx| {
                        let next = !(st.agent_policy.allow_put
                            && st.agent_policy.allow_live_clipboard_write);
                        st.update_agent_policy(|p| {
                            p.allow_put = next;
                            p.allow_live_clipboard_write = next;
                        });
                    },
                )),
        )
}

fn toggle_row(label: &str, on: bool, p: Palette, on_press: fn(&mut ShelfState, &mut Tx)) -> El {
    row()
        .key(format!("toggle-{label}"))
        .label(label)
        .w_full()
        .h(32.0)
        .px(10.0)
        .radius(8.0)
        .center_y()
        .fill(p.chip_bg)
        .on_press(on_press)
        .child(sans(label, 12.0, 500.0, p.text))
        .child(el().grow(1.0))
        .child(
            el().px(8.0)
                .py(2.0)
                .radius(6.0)
                .fill(if on { p.toggle_on_bg } else { p.pill_bg })
                .child(sans(
                    if on { "ON" } else { "OFF" },
                    10.5,
                    600.0,
                    if on { p.toggle_on_fg } else { p.text_muted },
                )),
        )
}
