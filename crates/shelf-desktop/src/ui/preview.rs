//! A clip shown as large as it needs to be, above the strip it came from.

use std::rc::Rc;

use rune::{El, MiddleTruncateOptions, ScrollSpec, Tx, col, el, row};
use shelf_protocol::{ColourMeta, ItemDetails, ItemId, LinkMeta};

use super::card::{address_highlighted, picture, site_icon, sized, swatch};
use super::{word_button, words};
use crate::menu::Action;
use crate::model::{
    CardItem, CardPage, facts, has_hidden_or_control_chars, isolate_ltr, reveal_hidden_chars,
    sanitize_label,
};
use crate::state::{ShelfState, SpanSlot, SpanTarget};
use crate::theme::{
    APART, CARD_RADIUS, CODE_HANGING_INDENT_COLS, CONTROL_RADIUS, EDGE, HAIRLINE, INSET, Look,
    NEAR, PAGE_ICON, PREVIEW_FORMAT_HEIGHT, PREVIEW_MEASURE, SNUG, STRIP_FADE, TIGHT, format_count,
};

/// The preview and what is known about the clip. Takes the space it is given.
pub(super) fn pane(s: &ShelfState, item: &CardItem, in_stack: bool, look: &Look) -> El {
    let p = look.p;
    col()
        .key("preview")
        .w_full()
        .grow(1.0)
        .min_h(0.0)
        .px(if in_stack { INSET } else { EDGE })
        .child(
            col()
                .key("preview-card")
                .role("group")
                .label("Preview")
                .w_full()
                .grow(1.0)
                .min_h(0.0)
                .radius(CARD_RADIUS)
                .clip_rounded(CARD_RADIUS)
                .fill(p.card)
                .border(HAIRLINE, p.card_edge)
                .child(content(s, item, look))
                .child(known(s, item, look)),
        )
}

fn content(s: &ShelfState, item: &CardItem, look: &Look) -> El {
    let p = look.p;
    match &item.details {
        ItemDetails::Image(_) => {
            let thumb = || item.thumb_hash.and_then(|h| s.thumbs.get(h));
            let frame = el()
                .w_full()
                .grow(1.0)
                .min_h(0.0)
                .radius(CONTROL_RADIUS)
                .clip_rounded(CONTROL_RADIUS)
                .fill(p.search_well);
            let frame = match s.preview_image.as_ref().or_else(thumb) {
                Some(image) => frame.child(picture(image, s.whereabouts_of(item).progress())),
                None => frame,
            };
            col()
                .key("preview-picture")
                .w_full()
                .grow(1.0)
                .min_h(0.0)
                .px(INSET)
                .pt(INSET)
                .child(frame)
        }
        ItemDetails::Colour(colour) => swatch(colour, look),
        ItemDetails::Link(link) => reading(link_lines(link, &s.highlight_terms, look), look),
        ItemDetails::File(files) => reading(
            files
                .entries
                .iter()
                .map(|entry| {
                    words(entry.path.clone(), look.body(), p.text)
                        .dir_by_paragraph()
                        .wrap_anywhere()
                        .selectable(true)
                })
                .collect(),
            look,
        ),
        ItemDetails::Text(_) | ItemDetails::Code(_) => {
            let full = s.preview_full_text.as_ref();
            let raw_shown: &str = full.map_or(item.excerpt.as_str(), Rc::as_ref);
            let revealed = (s.reveal_hidden_chars && has_hidden_or_control_chars(raw_shown))
                .then(|| reveal_hidden_chars(raw_shown));
            let is_code = matches!(item.details, ItemDetails::Code(_));
            let style = if is_code {
                look.code()
            } else {
                sized(raw_shown, look)
            };
            let is_revealed = revealed.is_some();
            let mut body = if let Some(display) = revealed {
                words(display, look.code(), p.text)
            } else {
                match full {
                    Some(rc) => words(rc, style, p.text),
                    None => words(item.excerpt.as_str(), style, p.text),
                }
            }
            .wrap_anywhere()
            .selectable(!is_revealed);
            if is_code {
                body = body.hanging_indent_leading_whitespace(CODE_HANGING_INDENT_COLS);
            }

            // Apply syntax/search spans only on the raw text so character offsets match exactly.
            if !s.reveal_hidden_chars || !has_hidden_or_control_chars(raw_shown) {
                let selected_slot = s.list.selected_index().map(|at| &s.list.slots()[at]);
                let recency_ms = selected_slot.map_or(item.recency_ms, |slot| slot.recency_ms);
                let span_slot = if full.is_some() {
                    SpanSlot::PreviewFull
                } else {
                    SpanSlot::PreviewExcerpt
                };
                if is_code {
                    let excerpted = selected_slot.and_then(|slot| slot.spans.as_ref());
                    let spans = if full.is_some() {
                        s.preview_spans.as_ref()
                    } else {
                        excerpted
                    };
                    if let Some(merged) = s.merged_spans_cached(
                        SpanTarget {
                            id: item.id,
                            recency_ms,
                            slot: span_slot,
                        },
                        raw_shown,
                        spans,
                        true,
                        look,
                    ) {
                        body = body.spans_shared(merged);
                    }
                } else {
                    body = body.dir_by_paragraph();
                    if let Some(merged) = s.merged_spans_cached(
                        SpanTarget {
                            id: item.id,
                            recency_ms,
                            slot: span_slot,
                        },
                        raw_shown,
                        None,
                        false,
                        look,
                    ) {
                        body = body.spans_shared(merged);
                    }
                }
            }
            reading(vec![body], look)
        }
    }
}

fn link_lines(link: &LinkMeta, terms: &[String], look: &Look) -> Vec<El> {
    address_highlighted(link, terms, look)
        .into_iter()
        .map(|line| line.selectable(true))
        .collect()
}

fn reading(lines: Vec<El>, look: &Look) -> El {
    col()
        .key("preview-scroll")
        .w_full()
        .grow(1.0)
        .min_h(0.0)
        .scroll(ScrollSpec::default())
        .scroll_edge_fade(STRIP_FADE)
        .child(
            col()
                .w_full()
                .max_w(look.with_text(PREVIEW_MEASURE))
                .px(INSET)
                .pt(INSET)
                .gap(NEAR)
                .children(lines),
        )
}

/// Everything known about where the clip came from, said once: the page and the way back to it,
/// local context / reply link, object shadow (live clipboard status, offered formats, plain copy),
/// inline hidden-character caution, plain-text attestation, facts, and when it was copied.
fn known(s: &ShelfState, item: &CardItem, look: &Look) -> El {
    let p = look.p;
    let quiet = |said: String| words(said, look.detail(), p.secondary);
    let away = s.whereabouts_of(item).line();
    let attestation = item.attestation_text(away.as_deref());
    // "Say it once": when attestation or `away` already names the remote machine, do not repeat it.
    let attestation_names_machine = attestation
        .as_deref()
        .is_some_and(|a| a.starts_with("reported by "));
    let app = match item.machine.as_deref().map(sanitize_label) {
        Some(machine) if away.is_none() && !attestation_names_machine && !machine.is_empty() => {
            format!("{} on {}", item.source, isolate_ltr(&machine))
        }
        _ => item.source.clone(),
    };
    let mut line = row()
        .key("preview-facts")
        .w_full()
        .px(INSET)
        .flex_wrap()
        .gaps(SNUG, APART)
        .a11y_hidden()
        .child(quiet(app).max_w_full().truncate());
    if item.is_agent {
        line = line.child(words("Agent", look.detail_strong(), p.secondary).max_w_full());
    }
    if !matches!(item.details, ItemDetails::Colour(_)) {
        for fact in facts(&item.details) {
            line = line.child(quiet(fact).max_w_full());
        }
    }
    let full = s.preview_full_text.as_deref();
    let full_text = full.unwrap_or(&item.excerpt);
    let recency_ms = s
        .list
        .selected_index()
        .map_or(item.recency_ms, |at| s.list.slots()[at].recency_ms);
    for extra in s
        .preview_extra_facts_cached(
            item.id,
            recency_ms,
            &item.details,
            full_text,
            full.is_some(),
        )
        .iter()
    {
        line = line.child(words(extra, look.detail_strong(), p.text).max_w_full());
    }
    line = line.children(
        away.as_ref()
            .map(|away| words(away.clone(), look.detail(), p.text).max_w_full()),
    );
    if let Some(att) = attestation {
        // Plain-text attestation: zero trust shields, colours, or "verified".
        line = line.child(words(att, look.detail(), p.tertiary).max_w_full());
    }
    line = line.child(words(item.copied.as_str(), look.detail(), p.tertiary).max_w_full());

    let mut known = col()
        .key("preview-known")
        .role("group")
        .label(item.passport(away.as_deref()))
        .w_full()
        // No further than the text above it, so the button stays by the page it opens.
        .max_w(look.with_text(PREVIEW_MEASURE))
        .pt(APART)
        .pb(INSET - HAIRLINE)
        .gap(SNUG);
    if let Some(page) = &item.page {
        known = known.child(way_back(s, item.id, page, look));
    }
    if let Some(ctx_line) = context_passport(item, s, look) {
        known = known.child(ctx_line);
    }
    if matches!(item.details, ItemDetails::Text(_) | ItemDetails::Code(_))
        && has_hidden_or_control_chars(full_text)
    {
        known = known.child(hidden_chars_caution(s.reveal_hidden_chars, look));
    }
    if let ItemDetails::Colour(colour) = &item.details {
        known = known.child(colour_formats(colour, look));
    } else if let Some(shadow) = object_shadow_row(s, item, look) {
        known = known.child(shadow);
    }
    known.child(line)
}

fn context_passport(item: &CardItem, s: &ShelfState, look: &Look) -> Option<El> {
    let p = look.p;
    let mut parts: Vec<El> = Vec::new();
    let (repo, branch) = item.repo_branch();
    if let Some(repo) = repo {
        let label = match branch {
            Some(branch) => format!("{}@{}", isolate_ltr(&repo), isolate_ltr(&branch)),
            None => isolate_ltr(&repo),
        };
        parts.push(words(label, look.detail_strong(), p.text).max_w_full());
    }
    if let Some(reply) = item
        .reply_to_short
        .as_deref()
        .map(sanitize_label)
        .filter(|r| !r.is_empty())
    {
        parts.push(
            row().key("preview-reply-link").child(
                words(
                    format!("↳ {}", isolate_ltr(&reply)),
                    look.detail(),
                    p.secondary,
                )
                .max_w_full(),
            ),
        );
    }
    if let Some(ctx) = &item.context {
        if let Some(doc) = ctx.document_path.as_deref().filter(|d| !d.is_empty()) {
            let base = sanitize_label(doc.rsplit('/').next().unwrap_or(doc));
            if !base.is_empty() {
                parts.push(words(isolate_ltr(&base), look.detail(), p.secondary).max_w_full());
            }
        } else if item.page.is_none()
            && let Some(title) = ctx
                .window_title
                .as_deref()
                .or(ctx.page_title.as_deref())
                .map(sanitize_label)
                .filter(|t| !t.is_empty())
        {
            parts.push(
                words(isolate_ltr(&title), look.detail(), p.secondary)
                    .max_w_full()
                    .truncate(),
            );
        }
    }
    if let Some(trail) = s.preview_trail.as_ref().filter(|t| t.paste_count > 0) {
        let count = format_count(u64::from(trail.paste_count));
        let summary = if trail.recent_targets.is_empty() {
            format!("Pasted {count}×")
        } else {
            format!("Pasted {count}× · {}", trail.recent_targets.join(", "))
        };
        parts.push(words(summary, look.detail(), p.secondary).max_w_full());
    }
    if let Some(stale) = s.preview_staleness.as_deref().filter(|st| !st.is_empty()) {
        parts.push(words(stale.to_owned(), look.detail_strong(), p.accent).max_w_full());
    }
    if parts.is_empty() {
        return None;
    }
    Some(
        row()
            .key("preview-context")
            .w_full()
            .px(INSET)
            .flex_wrap()
            .gaps(SNUG, APART)
            .children(parts),
    )
}

/// Quiet Reduce-Motion object shadow cue: live `⌘V` status, offered formats (never claiming a
/// global winner), and explicit one-click `Copy as plain` action.
fn object_shadow_row(s: &ShelfState, item: &CardItem, look: &Look) -> Option<El> {
    let p = look.p;
    let on_clipboard = s.on_clipboard_id == Some(item.id);
    let offers = item.offers_summary();
    if !on_clipboard && offers.is_none() && !item.plain_differs {
        return None;
    }
    let mut bar = row()
        .key("preview-object-shadow")
        .w_full()
        .px(INSET)
        .flex_wrap()
        .gaps(SNUG, APART)
        .center_y();
    if on_clipboard {
        bar = bar.child(words("On clipboard", look.detail_strong(), p.text).max_w_full());
    }
    if let Some(summary) = offers {
        bar = bar.child(words(summary, look.detail(), p.tertiary).max_w_full());
    }
    if item.plain_differs {
        let id = item.id;
        bar = bar.child(
            row()
                .key("copy-plain")
                .label("Copy as plain text")
                .h(look.with_text(PREVIEW_FORMAT_HEIGHT))
                .px(TIGHT)
                .radius(CONTROL_RADIUS)
                .center()
                .focusable(true)
                .press_on_return()
                .hover_fill(p.control_hover)
                .press_fill(p.control)
                .on_press(move |st: &mut ShelfState| st.copy_plain_clip(id))
                .child(words("Copy as plain", look.detail_strong(), p.accent).a11y_hidden()),
        );
    }
    Some(bar)
}

/// Inline caution when text contains invisible Unicode, bidi overrides, or control sequences.
fn hidden_chars_caution(revealed: bool, look: &Look) -> El {
    let p = look.p;
    let action_label = if revealed {
        "Hide characters"
    } else {
        "Reveal characters"
    };
    row()
        .key("preview-hidden-chars")
        .w_full()
        .px(INSET)
        .gap(NEAR)
        .flex_wrap()
        .center_y()
        .child(
            words(
                "Contains invisible or control characters",
                look.detail(),
                p.secondary,
            )
            .max_w_full()
            .min_w(0.0)
            .shrink()
            .wrap(),
        )
        .child(
            row()
                .key("toggle-reveal-chars")
                .label(action_label)
                .h(look.with_text(PREVIEW_FORMAT_HEIGHT))
                .px(TIGHT)
                .radius(CONTROL_RADIUS)
                .center()
                .focusable(true)
                .press_on_return()
                .hover_fill(p.control_hover)
                .press_fill(p.control)
                .on_press(|st: &mut ShelfState| st.toggle_reveal_hidden_chars())
                .child(words(action_label, look.detail_strong(), p.accent).a11y_hidden()),
        )
}

fn colour_formats(colour: &ColourMeta, look: &Look) -> El {
    let p = look.p;
    let options = [
        ("copy-hex", "Hex", colour.to_hex()),
        ("copy-rgb", "RGB", colour.to_rgb_css()),
        ("copy-hsl", "HSL", colour.to_hsl_css()),
        ("copy-oklch", "OKLCH", colour.to_oklch_css()),
    ];
    let mut bar = row()
        .key("preview-colour-formats")
        .w_full()
        .px(INSET)
        .gap(SNUG)
        .flex_wrap()
        .center_y();
    for (key, name, value) in options {
        let spoken = format!("Copy as {name} ({value})");
        bar = bar.child(
            row()
                .key(key)
                .label(spoken)
                .h(look.with_text(PREVIEW_FORMAT_HEIGHT))
                .px(TIGHT)
                .radius(CONTROL_RADIUS)
                .fill(p.control)
                .center()
                .focusable(true)
                .press_on_return()
                .hover_fill(p.control_hover)
                .on_press(move |st: &mut ShelfState, tx: &mut Tx| {
                    st.copy_raw_text(value.clone(), tx);
                })
                .child(words(name, look.detail_strong(), p.text).a11y_hidden()),
        );
    }
    bar
}

/// A path to draw. Its parts follow one another from left to right, whatever each is written in, which
/// takes a mark that is not seen (U+200E) after every slash.
fn running_one_way(path: &str) -> String {
    if path.is_ascii() {
        path.to_owned()
    } else {
        path.replace('/', "/\u{200e}")
    }
}

/// The page, and a button that opens it.
fn way_back(s: &ShelfState, id: ItemId, page: &CardPage, look: &Look) -> El {
    let p = look.p;
    let open = Action::OpenPage;
    let mut button = word_button("open-page", open.title(), p.accent, look).on_press(
        move |st: &mut ShelfState| {
            st.open_page(id);
        },
    );
    if let Some(keys) = open.keys() {
        button = button.description(keys.menu_display());
    }
    row()
        .key("preview-page")
        .w_full()
        .pl(INSET)
        // The words on the button line up with what is below them.
        .pr(INSET - NEAR)
        .gap(NEAR)
        .center_y()
        .child(site_icon(s, page, PAGE_ICON, look))
        .child(
            row()
                .grow(1.0)
                .shrink()
                .a11y_hidden()
                // The path gives way first, down to nothing. Only then is the site cut, at the
                // front, because its end says whose it is.
                .child(
                    row()
                        .max_w_frac(1.0)
                        .child(words(page.name.as_str(), look.body(), p.text).truncate_head()),
                )
                .child(
                    words(running_one_way(&page.path), look.body(), p.tertiary)
                        .shrink()
                        .truncate_middle_options(MiddleTruncateOptions::new().path()),
                ),
        )
        .child(button)
}
