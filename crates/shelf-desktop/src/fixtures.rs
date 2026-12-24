//! Deterministic fixture scenes for headless `--snap`, `--tree`, and visual QA across dark and
//! light modes (never touches the live SQLite DB or OS pasteboard).

use std::sync::Arc;

use rune::Image;
use rune_highlights::Highlighter;
use shelf_core::{ClassificationInput, agent_source_app, classify, hash_bytes};
use shelf_protocol::{
    ClipItem, ContentHash, ContentKind, DeviceId, FetchState, ImageFormat, ImageMeta, ItemDetails,
    ItemId, SourceAppMeta,
};

use crate::away::Away;
use crate::model::{CardItem, Row, card_width};
use crate::state::ShelfState;
use crate::worker::PendingPeer;

const FIXTURE_NOW_MS: u64 = 1_766_586_000_000;

type Scene = (&'static str, fn(&mut ShelfState));

/// Every scene, by the name `--scene` takes.
pub(crate) const SCENES: &[Scene] = &[
    ("default", |s| *s = scene_default()),
    ("files", |s| *s = scene_files_and_tokens()),
    ("preview", |s| *s = scene_preview()),
    ("preview-image", |s| *s = scene_preview_image()),
    ("settings", |s| *s = scene_settings()),
    ("empty", |s| *s = scene_empty()),
    ("away", |s| *s = scene_away(None)),
    ("coming", |s| *s = scene_away(Some(coming(18)))),
    ("offline", |s| *s = scene_away(Some(FetchState::Offline))),
    ("gone", |s| *s = scene_away(Some(FetchState::Gone))),
    ("changed", |s| *s = scene_away(Some(FetchState::Changed))),
    ("pairing", |s| *s = scene_pairing()),
];

/// Puts `cards` on the strip, newest first.
fn show(state: &mut ShelfState, cards: Vec<ClipItem>) {
    let mut hl = Highlighter::new();
    let rows = cards
        .iter()
        .map(|item| Row {
            id: item.id,
            recency_ms: item.updated_at_ms,
            width: card_width(item),
            card: Some(Box::new(CardItem::from_clip(item, None, &mut hl))),
        })
        .collect();
    state.list.replace(rows, true);
    state.list.select_first();
    state.now_ms = FIXTURE_NOW_MS;
}

/// Builds the default rich showcase scene with every card type (Code, Colour, Image, Link,
/// Agent-contributed snippet, File, and Text with UUID badge).
#[must_use]
pub(crate) fn scene_default() -> ShelfState {
    let mut state = ShelfState::headless_base();

    let (thumb_hash, thumb_img) = synthetic_preview_image();
    state.thumbs.insert(thumb_hash, thumb_img);

    let items = vec![
        make_fixture_card(
            1,
            FIXTURE_NOW_MS - 35_000,
            "pub fn search_fts5(conn: &Connection, query: &str) -> Result<Vec<ClipItem>> {\n    let mut stmt = conn.prepare_cached(\"SELECT * FROM items_fts WHERE items_fts MATCH ?1\")?;\n    stmt.query_map([query], row_to_item)?.collect()\n}",
            Some(SourceAppMeta {
                bundle_id: "dev.zed.Zed".into(),
                name: "Zed".into(),
                accent_argb: Some(0xFF2F_81F7),
                icon_hash: None,
            }),
            true,
        ),
        make_fixture_card(
            2,
            FIXTURE_NOW_MS - 180_000,
            "SELECT kind, count(*) AS total\nFROM items\nWHERE deleted_at_ms IS NULL\nGROUP BY kind\nORDER BY total DESC;",
            Some(agent_source_app("claude-code")),
            false,
        ),
        make_fixture_card(
            3,
            FIXTURE_NOW_MS - 420_000,
            "#2563EB",
            Some(SourceAppMeta {
                bundle_id: "com.figma.Desktop".into(),
                name: "Figma".into(),
                accent_argb: Some(0xFFA2_59FF),
                icon_hash: None,
            }),
            false,
        ),
        make_image_card(4, FIXTURE_NOW_MS - 900_000, thumb_hash),
        make_link_card(
            5,
            FIXTURE_NOW_MS - 3_600_000,
            "https://fairlycertain.dev/shelf/architecture",
            "Shelf — Native Clipboard Architecture",
        ),
        make_file_card(
            6,
            FIXTURE_NOW_MS - 7_200_000,
            &[
                "/Users/micheal/Desktop/shelf-architecture.pdf".to_owned(),
                "/Users/micheal/Desktop/benchmark-chart.png".to_owned(),
            ],
        ),
        make_fixture_card(
            7,
            FIXTURE_NOW_MS - 14_400_000,
            "550e8400-e29b-41d4-a716-446655440000",
            Some(SourceAppMeta {
                bundle_id: "com.apple.Terminal".into(),
                name: "Terminal".into(),
                accent_argb: Some(0xFF10_B981),
                icon_hash: None,
            }),
            false,
        ),
    ];

    show(&mut state, items);
    state.total_active = 23_095;
    state
}

/// File, token and prose clips, with one that is not the newest selected.
#[must_use]
pub(crate) fn scene_files_and_tokens() -> ShelfState {
    let mut state = scene_default();
    state.list.select_index(4);
    state
}

/// A code clip in quick preview.
#[must_use]
pub(crate) fn scene_preview() -> ShelfState {
    let mut state = scene_default();
    state.preview_open = true;
    state
}

/// A picture in quick preview.
#[must_use]
pub(crate) fn scene_preview_image() -> ShelfState {
    let mut state = scene_default();
    state.list.select_index(3);
    state.preview_open = true;
    state
}

/// Builds the Settings drawer scene showing Launch at Login, Accessibility, and Agent Policy.
#[must_use]
pub(crate) fn scene_settings() -> ShelfState {
    let mut state = scene_default();
    state.settings_open = true;
    state.accessibility_granted = true;
    state.login_item_enabled = true;
    state.peers = vec!["MacBook".to_owned()];
    state.sync_active = true;
    state
}

/// Builds an empty search state scene.
#[must_use]
pub(crate) fn scene_empty() -> ShelfState {
    let mut state = ShelfState::headless_base();
    state.total_active = 23_095;
    state.search_edit = rune::TextEdit::new("nonexistent-query");
    state
}

const MB: u64 = 1024 * 1024;

fn coming(received_mb: u64) -> FetchState {
    FetchState::Fetching {
        received_bytes: received_mb * MB,
        total_bytes: 42 * MB,
    }
}

/// A picture and two files copied on another device, with the picture selected and in `fetch`.
#[must_use]
fn scene_away(fetch: Option<FetchState>) -> ShelfState {
    let mut state = scene_default();
    for (place, mb) in [(3, 42), (5, 310)] {
        let id = state.list.slots()[place].id;
        state.list.edit_card(id, |card| {
            card.away = Some(Away {
                device: Some("MacBook".to_owned()),
                missing_bytes: mb * MB,
            });
        });
    }
    if let Some(id) = state.list.select_index(3)
        && let Some(fetch) = fetch
    {
        state.on_fetch_for_scene(id, fetch);
    }
    state
}

/// Another device asking to share this history.
#[must_use]
fn scene_pairing() -> ShelfState {
    let mut state = scene_default();
    state.pairing.push(PendingPeer {
        endpoint_id: "f1x7u2e".to_owned(),
        name: "MacBook".to_owned(),
        code: "482 913".to_owned(),
    });
    state
}

fn make_fixture_card(
    seq: u8,
    ts: u64,
    text: &str,
    source_app: Option<SourceAppMeta>,
    is_saved: bool,
) -> ClipItem {
    let cls = classify(&ClassificationInput {
        plain_text: Some(text),
        ..Default::default()
    });
    ClipItem {
        id: ItemId::from_unix_ms(ts, [seq; 10]),
        created_at_ms: ts,
        updated_at_ms: ts,
        origin_device: DeviceId::new("local:mac"),
        kind: cls.kind,
        details: cls.details,
        title: cls.title,
        preview_text: cls.preview_text,
        search_text: cls.search_text,
        content_hash: hash_bytes(text.as_bytes()),
        source_app,
        representations: Vec::new(),
        is_saved,
        is_local_only: false,
        deleted_at_ms: None,
    }
}

fn make_link_card(seq: u8, ts: u64, url: &str, title: &str) -> ClipItem {
    let cls = classify(&ClassificationInput {
        plain_text: Some(url),
        url_title: Some(title),
        ..Default::default()
    });
    ClipItem {
        id: ItemId::from_unix_ms(ts, [seq; 10]),
        created_at_ms: ts,
        updated_at_ms: ts,
        origin_device: DeviceId::new("local:mac"),
        kind: cls.kind,
        details: cls.details,
        title: cls.title,
        preview_text: cls.preview_text,
        search_text: cls.search_text,
        content_hash: hash_bytes(url.as_bytes()),
        source_app: Some(SourceAppMeta {
            bundle_id: "company.thebrowser.Browser".into(),
            name: "Arc".into(),
            accent_argb: Some(0xFF4F_46E5),
            icon_hash: None,
        }),
        representations: Vec::new(),
        is_saved: false,
        is_local_only: false,
        deleted_at_ms: None,
    }
}

fn make_file_card(seq: u8, ts: u64, paths: &[String]) -> ClipItem {
    let cls = classify(&ClassificationInput {
        file_paths: paths,
        ..Default::default()
    });
    ClipItem {
        id: ItemId::from_unix_ms(ts, [seq; 10]),
        created_at_ms: ts,
        updated_at_ms: ts,
        origin_device: DeviceId::new("local:mac"),
        kind: cls.kind,
        details: cls.details,
        title: cls.title,
        preview_text: cls.preview_text,
        search_text: cls.search_text,
        content_hash: hash_bytes(paths.join("\n").as_bytes()),
        source_app: Some(SourceAppMeta {
            bundle_id: "com.apple.finder".into(),
            name: "Finder".into(),
            accent_argb: Some(0xFF0E_A5E9),
            icon_hash: None,
        }),
        representations: Vec::new(),
        is_saved: false,
        is_local_only: false,
        deleted_at_ms: None,
    }
}

fn make_image_card(seq: u8, ts: u64, thumb_hash: ContentHash) -> ClipItem {
    ClipItem {
        id: ItemId::from_unix_ms(ts, [seq; 10]),
        created_at_ms: ts,
        updated_at_ms: ts,
        origin_device: DeviceId::new("local:mac"),
        kind: ContentKind::Image,
        details: ItemDetails::Image(ImageMeta {
            width: 2880,
            height: 1800,
            format: ImageFormat::Png,
            byte_size: 482_304,
            thumb_hash: Some(thumb_hash),
        }),
        title: Some("PNG · 2880×1800".into()),
        preview_text: "PNG · 2880×1800".into(),
        search_text: "image screenshot png".into(),
        content_hash: thumb_hash,
        source_app: Some(SourceAppMeta {
            bundle_id: "com.apple.screencaptureui".into(),
            name: "Screenshot".into(),
            accent_argb: Some(0xFFF4_3F5E),
            icon_hash: None,
        }),
        representations: Vec::new(),
        is_saved: true,
        is_local_only: false,
        deleted_at_ms: None,
    }
}

fn synthetic_preview_image() -> (ContentHash, Image) {
    let (w, h) = (320u32, 200u32);
    let mut rgba = vec![0u8; (w * h * 4) as usize];
    for y in 0..h {
        for x in 0..w {
            let idx = ((y * w + x) * 4) as usize;
            let fx = x as f32 / w as f32;
            let fy = y as f32 / h as f32;
            rgba[idx] = (24.0 + fx * 75.0 + fy * 30.0) as u8;
            rgba[idx + 1] = (46.0 + fx * 95.0 + (1.0 - fy) * 55.0) as u8;
            rgba[idx + 2] = (92.0 + (1.0 - fx) * 120.0 + fy * 40.0) as u8;
            rgba[idx + 3] = 255;
        }
    }
    let hash = hash_bytes(&rgba);
    let cache = rune::ImageCache::new(Arc::new(|| {}));
    let img = cache.rgba(w, h, Arc::<[u8]>::from(rgba));
    (hash, img)
}
