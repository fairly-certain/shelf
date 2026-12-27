//! One clip on the strip. The content is the card. One quiet line below says where it came from.

use std::f32::consts::FRAC_PI_2;

use rune::{El, HasPopup, Image, ScrollSpec, SurfaceFit, TextStyle, Tx, col, el, row};
use shelf_protocol::{ColourMeta, FileMeta, ImageMeta, ItemDetails, LinkMeta};

use super::{should_show_session_gap, words};
use crate::away::Whereabouts;
use crate::list::Slot;
use crate::model::{
    CardItem, CardPage, FooterRow2Input, file_names, folder_of, footer_row2_text, is_few_words,
    merged_highlight_spans,
};
use crate::state::{CardStrings, ShelfState, SpanSlot, SpanTarget};
use crate::theme::{
    APART, APP_ICON, APP_ICON_RADIUS, AWAY_DIM, BAR_HEIGHT, CARD_GAP, CARD_RADIUS,
    CODE_HANGING_INDENT_COLS, DETAIL_CHAR, DIVIDER_HEIGHT, Faint, HAIRLINE, INSET, Look,
    MEANING_DIVIDER_WIDTH, NEAR, PICTURE_CROP, RING, RING_GAP, SCOPE_BAR_HEIGHT,
    SESSION_DIVIDER_WIDTH, SHELF_HEIGHT, SNUG, TEXT_FADE, TILE_INSET, format_bytes,
    format_session_gap, swatch_fill, text_on,
};

/// Files named on a card before the rest are counted.
const NAMED_FILES: usize = 6;
/// Characters reserved for the `"Agent"` label plus its trailing gap.
const AGENT_LABEL_CHARS: usize = 6;

pub(super) fn card(s: &ShelfState, at: usize, look: Look) -> El {
    let slots = s.list.slots();
    let slot = &slots[at];
    let built = build_card(s, at, slot, look.card_width(slot.width), look);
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
    let session_gap = (at > 0).then(|| {
        let prev = slots[at - 1].recency_ms;
        should_show_session_gap(prev, slot.recency_ms)
            .then(|| format_session_gap(prev, slot.recency_ms))
    });
    let Some(gap_label) = session_gap.flatten() else {
        return built;
    };
    row()
        .h_full()
        .gap(CARD_GAP)
        .center_y()
        .child(session_divider(&gap_label, &look))
        .child(built)
}

pub(super) fn meaning_divider(look: &Look) -> El {
    let p = look.p;
    col()
        .key("meaning-divider")
        .w(look.with_text(MEANING_DIVIDER_WIDTH))
        .h_full()
        .center()
        .gap(SNUG)
        .a11y_hidden()
        .child(el().w(HAIRLINE).grow(1.0).fill(p.session_rule))
        .child(words("By meaning", look.detail(), p.tertiary))
        .child(el().w(HAIRLINE).grow(1.0).fill(p.session_rule))
}

pub(super) fn session_divider(label: &str, look: &Look) -> El {
    let p = look.p;
    col()
        .w(look.with_text(SESSION_DIVIDER_WIDTH))
        .h_full()
        .center()
        .gap(SNUG)
        .a11y_hidden()
        .child(el().w(HAIRLINE).grow(1.0).fill(p.session_rule))
        .child(words(label, look.detail(), p.tertiary))
        .child(el().w(HAIRLINE).grow(1.0).fill(p.session_rule))
}

pub(super) fn build_card(s: &ShelfState, at: usize, slot: &Slot, width: f32, look: Look) -> El {
    let id = slot.id;
    let p = look.p;
    let chosen = s.list.selected() == Some(id);
    let frame = col()
        .key(id.to_string())
        .w(width)
        .h_full()
        .radius(CARD_RADIUS)
        .fill(if chosen { p.card_selected } else { p.card })
        .border(HAIRLINE, p.card_edge);
    let Some(item) = slot.card.as_deref() else {
        return frame.a11y_hidden();
    };

    let place = s.whereabouts_of(item);
    let away = place.line();
    let strings = s.card_strings_cached(item, slot.recency_ms, away.as_deref());
    let mut frame = frame
        .role("option")
        .label(strings.spoken.as_ref())
        .checked(chosen)
        .position_in_set(at + 1, s.list.len())
        // The arrow keys walk the cards. Tab passes them by.
        .focusable(true)
        .tab_index(-1)
        .no_focus_ring()
        .hover_fill(p.card_hover)
        .press_fill(p.card_press)
        .has_popup(HasPopup::Menu)
        .on_press(move |st: &mut ShelfState, tx: &mut Tx| st.click_card(id, tx))
        .on_secondary_press(move |st: &mut ShelfState, at, tx| {
            st.select(id, tx);
            st.open_menu(id, at, tx);
        });
    if chosen {
        frame = frame.outline(RING, RING_GAP, p.ring);
    }
    let number = s.number_of(id);
    let inner = col()
        .w_full()
        .h_full()
        .clip_rounded(CARD_RADIUS)
        .a11y_hidden()
        .child(content(s, slot, item, place, width, &look))
        .child(origin(s, item, width, &strings, away, number, &look));
    // Clipped one level in, because the ring is drawn outside the card.
    frame.child(inner)
}

/// Conditional 2-row card footer (zero pills, fills, or rules).
///
/// Row 1 (mandatory): `[icon] source [monochrome Agent label for Agent only] ★ age/⌘n`
/// (source truncates; label, star, and age never drop).
/// Row 2 (tertiary text; space stays reserved when empty so Row 1 aligns across the strip):
/// `remote_machine  repo@branch  micro_fact` (strict drop order: `micro_fact` -> `@branch` ->
/// `repo` -> hide row 2; `remote_machine` NEVER drops).
fn origin(
    s: &ShelfState,
    item: &CardItem,
    card_width: f32,
    strings: &CardStrings,
    away: Option<String>,
    number: Option<usize>,
    look: &Look,
) -> El {
    let p = look.p;
    let is_away = away.is_some();
    let mut first_row = row().w_full().gap(NEAR).center_y();
    let right_label = {
        let keys = if cfg!(target_os = "macos") {
            "⌘"
        } else {
            "Ctrl "
        };
        match number {
            Some(n) => format!("{keys}{n}"),
            None => strings.age.to_string(),
        }
    };
    if let Some(away) = away {
        first_row = first_row.child(
            words(away, look.detail(), p.text)
                .grow(1.0)
                .shrink()
                .truncate(),
        );
    } else {
        let mut from = row().grow(1.0).shrink().gap(SNUG).center_y();
        let name = |text: String| words(text, look.detail(), p.secondary).shrink();
        if let Some(page) = item.named_page() {
            let around = INSET + look.with_text(APP_ICON) + NEAR + NEAR + INSET;
            let room = card_width - around;
            let letters = (room / look.with_text(DETAIL_CHAR)).max(0.0) as usize;
            let count = |text: &str| text.chars().count();
            let reserved = count(&right_label)
                + usize::from(item.is_saved) * 2
                + usize::from(item.is_agent) * AGENT_LABEL_CHARS;
            let short = page.short_name(letters.saturating_sub(reserved));
            from = from
                .child(site_icon(s, page, APP_ICON, look))
                .child(name(short).truncate_head());
        } else {
            let icon = item.icon_hash.and_then(|h| s.icons.icon(h));
            from = from
                .children(icon.map(|icon| icon_of(icon, look.with_text(APP_ICON), look)))
                .child(name(item.source.clone()).truncate());
        }
        if item.is_agent {
            // Monochrome Agent label — never a pill, fill, or colour.
            from = from.child(words("Agent", look.detail_strong(), p.secondary));
        }
        first_row = first_row.child(from);
    }
    if item.is_saved {
        first_row = first_row.child(words("★", look.detail(), p.star));
    }
    first_row = first_row.child(words(
        right_label,
        look.detail(),
        if number.is_some() { p.text } else { p.tertiary },
    ));

    let second_row = if is_away {
        None
    } else {
        let inner_px = (card_width - INSET - INSET).max(0.0);
        let max_chars = (inner_px / look.with_text(DETAIL_CHAR)).floor().max(0.0) as usize;
        let (repo, branch) = item.repo_branch();
        footer_row2_text(FooterRow2Input {
            remote_machine: item.remote_machine(),
            reply_to_short: item.reply_to_short.as_deref(),
            repo: repo.as_deref(),
            branch: branch.as_deref(),
            micro_fact: strings.micro_fact.as_deref(),
            max_chars,
        })
    };

    let mut footer = col()
        .w_full()
        .px(INSET)
        .pt(NEAR + SNUG)
        .pb(INSET - SNUG)
        .child(first_row);
    if let Some(meta) = second_row {
        footer = footer.child(words(meta, look.detail(), p.tertiary).w_full().truncate());
    } else {
        footer = footer.child(
            el().w_full()
                .h(look.with_text(DIVIDER_HEIGHT))
                .a11y_hidden(),
        );
    }
    footer
}

/// An icon, on a tile where the card would swallow it.
fn icon_of((icon, faint): (&Image, Faint), side: f32, look: &Look) -> El {
    let drawn = |side: f32| {
        el().size(side, side)
            .radius(APP_ICON_RADIUS)
            .pixels_fit(icon.pixels(), SurfaceFit::Fit)
    };
    if !faint.here(look.dark) {
        return drawn(side);
    }
    row()
        .size(side, side)
        .radius(APP_ICON_RADIUS)
        .center()
        .fill(look.p.text)
        .child(drawn(side - TILE_INSET - TILE_INSET))
}

/// A site's own icon, or its first letter on a quiet tile while there is none.
pub(super) fn site_icon(s: &ShelfState, page: &CardPage, size: f32, look: &Look) -> El {
    let side = look.with_text(size);
    let held = page.icon.filter(|_| s.show_site_icons);
    if let Some(icon) = held.and_then(|h| s.icons.icon(h)) {
        return icon_of(icon, side, look);
    }
    let letter = page.name.chars().find(|c| c.is_alphanumeric());
    let letter: String = letter.into_iter().flat_map(char::to_uppercase).collect();
    row()
        .size(side, side)
        .radius(APP_ICON_RADIUS)
        .center()
        .fill(look.p.control)
        .a11y_hidden()
        .child(words(letter, look.tile_letter(size), look.p.secondary))
}

fn content(
    s: &ShelfState,
    slot: &Slot,
    item: &CardItem,
    place: Whereabouts<'_>,
    card_width: f32,
    look: &Look,
) -> El {
    let p = look.p;
    match &item.details {
        ItemDetails::Colour(colour) => swatch(colour, look),
        ItemDetails::Image(meta) => match item.thumb_hash.and_then(|h| s.thumbs.get(h)) {
            Some(image) => {
                let footer_h = look.with_text(DIVIDER_HEIGHT + DIVIDER_HEIGHT) + NEAR + INSET;
                let chrome_h = APART
                    + look.with_text(BAR_HEIGHT)
                    + SNUG
                    + look.with_text(SCOPE_BAR_HEIGHT)
                    + (APART - NEAR)
                    + RING
                    + RING_GAP
                    + APART;
                let box_h = (SHELF_HEIGHT - chrome_h - footer_h).max(1.0);
                let use_cover = meta.width > 0 && meta.height > 0 && card_width > 0.0 && {
                    let img_aspect = meta.width as f32 / meta.height as f32;
                    let box_aspect = card_width / box_h;
                    ((img_aspect / box_aspect) - 1.0).abs() <= PICTURE_CROP
                };
                let (fit, ground) = if use_cover {
                    (SurfaceFit::Fill, el().w_full())
                } else {
                    (SurfaceFit::Fit, el().w_full().fill(p.search_well))
                };
                fill_rest(ground).child(picture_fit(image, place.progress(), fit))
            }
            None => reading(vec![missing_picture(meta, look)]),
        },
        ItemDetails::Code(_) => {
            let mut el = words(item.excerpt.as_str(), look.code(), p.text)
                .wrap_anywhere()
                .hanging_indent_leading_whitespace(CODE_HANGING_INDENT_COLS);
            if let Some(spans) = s.merged_spans_cached(
                SpanTarget {
                    id: item.id,
                    recency_ms: slot.recency_ms,
                    slot: SpanSlot::Card,
                },
                &item.excerpt,
                slot.spans.as_ref(),
                true,
                look,
            ) {
                el = el.spans_shared(spans);
            }
            reading(vec![el])
        }
        ItemDetails::Link(link) => reading(address_highlighted(link, &s.highlight_terms, look)),
        ItemDetails::File(files) => reading(file_list(files, look)),
        ItemDetails::Text(meta) => {
            let is_mono = meta.token_hint.is_some();
            let style = if is_mono {
                look.code()
            } else {
                sized(&item.excerpt, look)
            };
            let mut el = words(item.excerpt.as_str(), style, p.text)
                .dir_by_paragraph()
                .wrap_anywhere();
            if let Some(spans) = s.merged_spans_cached(
                SpanTarget {
                    id: item.id,
                    recency_ms: slot.recency_ms,
                    slot: SpanSlot::Card,
                },
                &item.excerpt,
                None,
                is_mono,
                look,
            ) {
                el = el.spans_shared(spans);
            }
            reading(vec![el])
        }
    }
}

/// Optional compact icon for Stack rows.
pub(super) fn icon_of_ref(s: &ShelfState, item: &CardItem, size: f32, look: &Look) -> Option<El> {
    if let Some(page) = item.named_page() {
        return Some(site_icon(s, page, size, look));
    }
    let icon = item.icon_hash.and_then(|h| s.icons.icon(h))?;
    Some(icon_of(icon, look.with_text(size), look))
}

/// A few words are set larger than a passage.
pub(super) fn sized(text: &str, look: &Look) -> TextStyle {
    if is_few_words(text) {
        look.few_words()
    } else {
        look.body()
    }
}

/// Takes what the origin line leaves.
fn fill_rest(content: El) -> El {
    content.grow(1.0).min_h(0.0)
}

/// Text on a card. If there is more than fits, the last of it fades.
fn reading(lines: Vec<El>) -> El {
    fill_rest(col().w_full())
        .scroll(ScrollSpec::default())
        .scroll_edge_fade(TEXT_FADE)
        // Turning the wheel over a card moves the strip.
        .wheel_passes_below()
        .child(
            col()
                .w_full()
                .px(INSET)
                .pt(INSET)
                .pb(INSET)
                .gap(NEAR)
                .children(lines),
        )
}

pub(super) fn swatch(colour: &ColourMeta, look: &Look) -> El {
    let fill = swatch_fill(colour);
    fill_rest(col().w_full())
        .padding(INSET)
        .fill(fill)
        .child(words(colour.to_hex(), look.display(), text_on(fill)))
}

/// A picture with the share of it that is here in full colour, and the rest dimmed.
pub(super) fn picture(image: &Image, arrived: f32) -> El {
    picture_fit(image, arrived, SurfaceFit::Fit)
}

fn picture_fit(image: &Image, arrived: f32, fit: SurfaceFit) -> El {
    let whole = || {
        el().w_full()
            .h_full()
            .pin(Some(0.0), Some(0.0), Some(0.0), Some(0.0))
            .pixels_fit(image.pixels(), fit)
    };
    if arrived >= 1.0 {
        return whole();
    }
    let frame = el()
        .w_full()
        .h_full()
        .pin(Some(0.0), Some(0.0), Some(0.0), Some(0.0))
        .child(whole().opacity(AWAY_DIM));
    if arrived <= 0.0 {
        return frame;
    }
    frame.child(whole().mask_linear(FRAC_PI_2, [(arrived, 1.0), (arrived, 0.0)]))
}

fn missing_picture(meta: &ImageMeta, look: &Look) -> El {
    words(
        format!("{} picture", meta.format.label()),
        look.body(),
        look.p.text,
    )
}

pub(super) fn address_highlighted(link: &LinkMeta, terms: &[String], look: &Look) -> Vec<El> {
    let p = look.p;
    let bare = link
        .url
        .split_once("://")
        .map_or(link.url.as_str(), |(_, rest)| rest)
        .trim_end_matches('/');
    let title = link.title.as_deref().filter(|t| !t.trim().is_empty());
    match title {
        Some(title) => {
            let mut t = words(title.to_owned(), sized(title, look), p.text)
                .dir_by_paragraph()
                .wrap_anywhere();
            if let Some(spans) = merged_highlight_spans(title, None, terms, false, look) {
                t = t.spans(spans);
            }
            let mut u = words(bare.to_owned(), look.body(), p.tertiary).wrap_anywhere();
            if let Some(spans) = merged_highlight_spans(bare, None, terms, false, look) {
                u = u.spans(spans);
            }
            vec![t, u]
        }
        None => {
            let mut u = words(bare.to_owned(), look.body(), p.text).wrap_anywhere();
            if let Some(spans) = merged_highlight_spans(bare, None, terms, false, look) {
                u = u.spans(spans);
            }
            vec![u]
        }
    }
}

fn file_list(files: &FileMeta, look: &Look) -> Vec<El> {
    let p = look.p;
    let names = file_names(files);
    let style = match names[..] {
        [only] => sized(only, look),
        _ => look.body(),
    };
    let mut lines: Vec<El> = names
        .iter()
        .take(NAMED_FILES)
        .map(|name| {
            words((*name).to_owned(), style, p.text)
                .dir_by_paragraph()
                .wrap_anywhere()
        })
        .collect();
    if names.len() > NAMED_FILES {
        let more = names.len() - NAMED_FILES;
        lines.push(words(format!("and {more} more"), look.body(), p.secondary));
    }
    if let Some(first) = files.entries.first() {
        let size: Option<u64> = files.entries.iter().map(|e| e.byte_size).sum();
        let folder = folder_of(&first.path);
        let place = match size {
            Some(bytes) => format!("{} in {folder}", format_bytes(bytes)),
            None => format!("in {folder}"),
        };
        lines.push(words(place, look.detail(), p.tertiary).wrap_anywhere());
    }
    lines
}
