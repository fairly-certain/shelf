//! A clip shown as large as it needs to be, above the strip it came from.

use rune::{El, MiddleTruncateOptions, ScrollSpec, col, el, row};
use shelf_protocol::{ItemDetails, ItemId, LinkMeta};

use super::card::{address, picture, site_icon, sized, swatch};
use super::{spans_for, word_button, words};
use crate::menu::Action;
use crate::model::{CardItem, CardPage, facts};
use crate::state::ShelfState;
use crate::theme::{
    APART, CARD_RADIUS, EDGE, HAIRLINE, INSET, Look, NEAR, PAGE_ICON, PREVIEW_MEASURE, SNUG,
    STRIP_FADE,
};

/// The preview and what is known about the clip. Takes the space it is given.
pub(super) fn pane(s: &ShelfState, item: &CardItem, look: &Look) -> El {
    let p = look.p;
    col()
        .key("preview")
        .w_full()
        .grow(1.0)
        .min_h(0.0)
        .px(EDGE)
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
            let frame = el().key("preview-picture").w_full().grow(1.0).min_h(0.0);
            match s.preview_image.as_ref().or_else(thumb) {
                Some(image) => frame.child(picture(image, s.whereabouts_of(item).progress())),
                None => frame,
            }
        }
        ItemDetails::Colour(colour) => swatch(colour, look),
        ItemDetails::Link(link) => reading(link_lines(link, look), look),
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
            let full = s.preview_full_text.as_deref();
            let shown = full.unwrap_or(&item.excerpt).to_owned();
            let is_code = matches!(item.details, ItemDetails::Code(_));
            let style = if is_code {
                look.code()
            } else {
                sized(&shown, look)
            };
            let mut body = words(shown, style, p.text).wrap_anywhere().selectable(true);
            if is_code {
                let excerpted = s
                    .list
                    .selected_index()
                    .and_then(|at| s.list.slots()[at].spans.as_ref());
                let spans = if full.is_some() {
                    s.preview_spans.as_ref()
                } else {
                    excerpted
                };
                body = body.spans_shared(spans_for(spans, look.dark));
            } else {
                body = body.dir_by_paragraph();
            }
            reading(vec![body], look)
        }
    }
}

fn link_lines(link: &LinkMeta, look: &Look) -> Vec<El> {
    address(link, look)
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

/// Everything known about where the clip came from, said once: the page and the way back to it, then
/// the app, the machine, what it is, and when it was copied.
fn known(s: &ShelfState, item: &CardItem, look: &Look) -> El {
    let p = look.p;
    let quiet = |said: String| words(said, look.detail(), p.secondary);
    let away = s.whereabouts_of(item).line();
    let app = match &item.machine {
        // Where the content is names the machine already.
        Some(machine) if away.is_none() => format!("{} on {machine}", item.source),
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
    for fact in facts(&item.details) {
        line = line.child(quiet(fact).max_w_full());
    }
    line = line.children(
        away.as_ref()
            .map(|away| words(away.clone(), look.detail(), p.text).max_w_full()),
    );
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
    known.child(line)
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
