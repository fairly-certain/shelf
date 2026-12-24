//! A clip shown as large as it needs to be, above the strip it came from.

use rune::{El, ScrollSpec, col, el, row};
use shelf_protocol::{ItemDetails, LinkMeta};

use super::card::{address, picture, sized, swatch};
use super::{spans_for, words};
use crate::model::{CardItem, facts};
use crate::state::ShelfState;
use crate::theme::{
    APART, CARD_RADIUS, EDGE, HAIRLINE, INSET, Look, NEAR, PREVIEW_MEASURE, STRIP_FADE, format_age,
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
        ItemDetails::Link(link) => reading(link_lines(link, look)),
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
            reading(vec![body])
        }
    }
}

fn link_lines(link: &LinkMeta, look: &Look) -> Vec<El> {
    address(link, look)
        .into_iter()
        .map(|line| line.selectable(true))
        .collect()
}

fn reading(lines: Vec<El>) -> El {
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
                .max_w(PREVIEW_MEASURE)
                .px(INSET)
                .pt(INSET)
                .gap(NEAR)
                .children(lines),
        )
}

/// Everything known about the clip, said once, on one line.
fn known(s: &ShelfState, item: &CardItem, look: &Look) -> El {
    let p = look.p;
    let copied_at = s
        .list
        .selected_index()
        .map_or(0, |at| s.list.slots()[at].recency_ms);
    let mut line = row()
        .key("preview-facts")
        .w_full()
        .px(INSET)
        .pt(APART)
        .pb(INSET - HAIRLINE)
        .gap(APART)
        .child(words(item.source.as_str(), look.detail(), p.secondary));
    for fact in facts(&item.details) {
        line = line.child(words(fact, look.detail(), p.secondary));
    }
    if let Some(away) = s.whereabouts_of(item).line() {
        line = line.child(words(away, look.detail(), p.text));
    }
    line.child(el().grow(1.0)).child(words(
        format_age(copied_at, s.now_ms),
        look.detail(),
        p.tertiary,
    ))
}
