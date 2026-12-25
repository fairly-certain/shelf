//! One clip on the strip. The content is the card. One quiet line below says where it came from.

use std::f32::consts::FRAC_PI_2;

use rune::{El, HasPopup, Image, ScrollSpec, SurfaceFit, TextStyle, Tx, col, el, row};
use shelf_protocol::{ColourMeta, FileMeta, ImageMeta, ItemDetails, LinkMeta};

use super::{spans_for, words};
use crate::away::Whereabouts;
use crate::list::Slot;
use crate::model::{CardItem, CardPage, file_names, folder_of, is_few_words};
use crate::state::ShelfState;
use crate::theme::{
    APP_ICON, APP_ICON_RADIUS, AWAY_DIM, CARD_RADIUS, DETAIL_CHAR, Faint, HAIRLINE, INSET, Look,
    NEAR, RING, RING_GAP, SNUG, TEXT_FADE, TILE_INSET, format_age, format_bytes, swatch_fill,
    text_on,
};

/// Cards that ⌘1 to ⌘9 paste.
const NUMBERED: usize = 9;
/// Files named on a card before the rest are counted.
const NAMED_FILES: usize = 6;

pub(super) fn card(s: &ShelfState, at: usize, look: Look) -> El {
    let slot = &s.list.slots()[at];
    let id = slot.id;
    let p = look.p;
    let frame = col()
        .key(id.to_string())
        .w(look.card_width(slot.width))
        .h_full()
        .radius(CARD_RADIUS)
        .fill(p.card)
        .border(HAIRLINE, p.card_edge);
    let Some(item) = slot.card.as_deref() else {
        return frame.a11y_hidden();
    };

    let chosen = s.list.selected() == Some(id);
    let age = format_age(slot.recency_ms, s.now_ms);
    let place = s.whereabouts(id);
    let away = place.line();
    let mut frame = frame
        .role("option")
        .label(item.spoken(&age, away.as_deref()))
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
    let number = (s.shows_numbers && at < NUMBERED).then_some(at + 1);
    // Clipped one level in, because the ring is drawn outside the card.
    frame.child(
        col()
            .w_full()
            .h_full()
            .clip_rounded(CARD_RADIUS)
            .a11y_hidden()
            .child(content(s, slot, item, place, &look))
            .child(origin(s, item, &age, away, number, &look)),
    )
}

/// Where a clip came from and when, or where its content is if that is not here.
fn origin(
    s: &ShelfState,
    item: &CardItem,
    age: &str,
    away: Option<String>,
    number: Option<usize>,
    look: &Look,
) -> El {
    let p = look.p;
    let mut line = row()
        .w_full()
        .px(INSET)
        .pt(NEAR + SNUG)
        .pb(INSET - SNUG)
        .gap(NEAR)
        .center_y();
    if let Some(away) = away {
        line = line.child(
            words(away, look.detail(), p.text)
                .grow(1.0)
                .shrink()
                .truncate(),
        );
    } else {
        let mut from = row().grow(1.0).shrink().gap(NEAR).center_y();
        let name = |name: String| words(name, look.detail(), p.secondary).shrink();
        let mut fact = item.fact.as_deref();
        if let Some(page) = item.named_page() {
            let around = INSET + look.with_text(APP_ICON) + NEAR + NEAR + NEAR + INSET;
            let room = look.card_width(item.width) - around;
            let letters = (room / look.with_text(DETAIL_CHAR)).max(0.0) as usize;
            let count = |text: &str| text.chars().count();
            let letters = letters.saturating_sub(count(age) + usize::from(item.is_saved) * 2);
            // The site matters more than the fact, which the preview says too.
            let beside_fact = letters.saturating_sub(fact.map_or(0, |fact| count(fact) + 2));
            let mut short = page.short_name(beside_fact);
            if fact.is_some() && count(&short) > beside_fact {
                fact = None;
                short = page.short_name(letters);
            }
            from = from
                .child(site_icon(s, page, APP_ICON, look))
                .child(name(short).truncate_head());
        } else {
            let icon = item.icon_hash.and_then(|h| s.icons.icon(h));
            from = from
                .children(icon.map(|icon| icon_of(icon, look.with_text(APP_ICON), look)))
                .child(name(item.source.clone()).truncate());
        }
        if let Some(fact) = fact {
            from = from.child(words(fact, look.detail(), p.tertiary));
        }
        line = line.child(from);
    }
    if item.is_saved {
        line = line.child(words("★", look.detail(), p.star));
    }
    let keys = if cfg!(target_os = "macos") {
        "⌘"
    } else {
        "Ctrl "
    };
    line.child(match number {
        Some(n) => words(format!("{keys}{n}"), look.detail(), p.text),
        None => words(age.to_owned(), look.detail(), p.tertiary),
    })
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
    look: &Look,
) -> El {
    let p = look.p;
    match &item.details {
        ItemDetails::Colour(colour) => swatch(colour, look),
        ItemDetails::Image(meta) => match item.thumb_hash.and_then(|h| s.thumbs.get(h)) {
            Some(image) => fill_rest(el().w_full()).child(picture(image, place.progress())),
            None => reading(vec![missing_picture(meta, look)]),
        },
        ItemDetails::Code(_) => reading(vec![
            words(item.excerpt.as_str(), look.code(), p.text)
                .spans_shared(spans_for(slot.spans.as_ref(), look.dark))
                .wrap(),
        ]),
        ItemDetails::Link(link) => reading(address(link, look)),
        ItemDetails::File(files) => reading(file_list(files, look)),
        ItemDetails::Text(meta) => {
            let style = if meta.token_hint.is_some() {
                look.code()
            } else {
                sized(&item.excerpt, look)
            };
            reading(vec![
                words(item.excerpt.as_str(), style, p.text)
                    .dir_by_paragraph()
                    .wrap_anywhere(),
            ])
        }
    }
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
        .child(col().w_full().px(INSET).pt(INSET).gap(NEAR).children(lines))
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
    let whole = || {
        el().w_full()
            .h_full()
            .pin(Some(0.0), Some(0.0), Some(0.0), Some(0.0))
            .pixels_fit(image.pixels(), SurfaceFit::Fit)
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

pub(super) fn address(link: &LinkMeta, look: &Look) -> Vec<El> {
    let p = look.p;
    let bare = link
        .url
        .split_once("://")
        .map_or(link.url.as_str(), |(_, rest)| rest)
        .trim_end_matches('/');
    let title = link.title.as_deref().filter(|t| !t.trim().is_empty());
    match title {
        Some(title) => vec![
            words(title.to_owned(), sized(title, look), p.text)
                .dir_by_paragraph()
                .wrap_anywhere(),
            words(bare.to_owned(), look.body(), p.tertiary).wrap_anywhere(),
        ],
        None => vec![words(bare.to_owned(), look.body(), p.text).wrap_anywhere()],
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
