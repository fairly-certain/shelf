//! Shelf desktop application shell powered by Anomaly Rune.

use rune::{AppSpec, Color, Cx, El, col, el, row, text, tok};
use shelf_core::classify_text_stub;
use shelf_protocol::ContentKind;

#[derive(Debug)]
struct ShelfState {
    query: String,
    sample_kind: ContentKind,
}

fn init() -> ShelfState {
    ShelfState {
        query: String::new(),
        sample_kind: classify_text_stub("https://fairlycertain.dev"),
    }
}

fn view(s: &ShelfState, _: &mut Cx<ShelfState>) -> El {
    let t = tok::theme(true);
    let badge_label = match s.sample_kind {
        ContentKind::Link => "LINK",
        ContentKind::Code => "CODE",
        ContentKind::Image => "IMAGE",
        ContentKind::File => "FILE",
        ContentKind::Colour => "COLOUR",
        ContentKind::Text => "TEXT",
    };

    col()
        .w_full()
        .h_full()
        .padding(18.0)
        .gap(12.0)
        .fill(Color {
            r: 0.06,
            g: 0.07,
            b: 0.09,
            a: 0.96,
        })
        .child(
            row()
                .w_full()
                .gap(12.0)
                .child(text("Shelf").font(tok::type_::TITLE).color(t.text))
                .child(
                    text(if s.query.is_empty() {
                        "Type to search clipboard history..."
                    } else {
                        s.query.as_str()
                    })
                    .font(tok::type_::BODY)
                    .color(t.text_secondary),
                ),
        )
        .child(
            el().key("sample-card")
                .size(260.0, 220.0)
                .radius(12.0)
                .padding(14.0)
                .fill(Color {
                    r: 0.11,
                    g: 0.13,
                    b: 0.17,
                    a: 1.0,
                })
                .child(
                    col()
                        .gap(8.0)
                        .child(
                            text(badge_label)
                                .font(tok::type_::BODY)
                                .color(t.text_secondary),
                        )
                        .child(
                            text("https://fairlycertain.dev")
                                .font(tok::type_::BODY)
                                .color(t.text),
                        ),
                ),
        )
}

fn main() {
    let mut spec = AppSpec::new("Shelf", (1280.0, 332.0), init, view);
    spec.scenes = &[("default", |s| *s = init())];
    rune::run(spec);
}
