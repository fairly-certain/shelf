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

use shelf_store::{HistoryRetention, WallTime};
use shelf_sync::{InboxTokenSummary, PairingRequest};

use crate::away::{Away, Whereabouts};
use crate::filters::{ActorScope, SourceBit, TimeScope};
use crate::menu::{Action, CardMenu};
use crate::model::{CardItem, FilterTab, Row, card_width};
use crate::notice::Notice;
use crate::qr::{QUIET_MODULES, QrCode, QrLevel};
use crate::state::{Panel, SettingsPage, ShelfState, ViewMode};
use crate::theme::Faint;
use crate::worker::{ActivePhonePairing, Peer, PhoneHostTarget, PhoneHostView, copied};

const FIXTURE_NOW_MS: u64 = 1_766_586_000_000;

type Scene = (&'static str, fn(&mut ShelfState));

/// Every scene, by the name `--scene` takes.
pub(crate) const SCENES: &[Scene] = &[
    ("default", |s| *s = scene_default()),
    ("files", |s| *s = scene_files_and_tokens()),
    ("preview", |s| *s = scene_preview()),
    ("preview-image", |s| *s = scene_preview_image()),
    ("settings", |s| *s = scene_settings()),
    ("settings-history", |s| *s = scene_settings_history(false)),
    ("settings-history-confirm", |s| {
        *s = scene_settings_history(true);
    }),
    ("settings-agents", |s| *s = scene_settings_agents()),
    ("settings-devices", |s| *s = scene_settings_devices()),
    ("settings-pair", |s| *s = scene_settings_pair()),
    ("settings-attention", |s| *s = scene_settings_attention()),
    ("empty", |s| *s = scene_empty()),
    ("away", |s| *s = scene_away(None)),
    ("coming", |s| *s = scene_away(Some(coming(18)))),
    ("offline", |s| *s = scene_away(Some(FetchState::Offline))),
    ("gone", |s| *s = scene_away(Some(FetchState::Gone))),
    ("changed", |s| *s = scene_away(Some(FetchState::Changed))),
    ("pairing", |s| *s = scene_pairing()),
    ("arabic", |s| *s = scene_arabic()),
    ("long-token", |s| *s = scene_long_token()),
    ("no-thumbnail", |s| *s = scene_no_thumbnail()),
    ("one", |s| *s = scene_one()),
    ("many", |s| *s = scene_many()),
    ("nothing-copied", |s| *s = ShelfState::headless_base()),
    ("undo", |s| *s = scene_undo()),
    ("menu", |s| *s = scene_menu()),
    ("no-permission", |s| *s = scene_no_permission()),
    ("pages", |s| *s = scene_pages(None)),
    ("page", |s| *s = scene_pages(Some(0))),
    ("page-no-icon", |s| *s = scene_pages(Some(1))),
    ("page-long", |s| *s = scene_pages(Some(2))),
    ("page-app", |s| *s = scene_pages(Some(3))),
    ("page-elsewhere", |s| *s = scene_pages(Some(4))),
    ("page-picture", |s| *s = scene_pages(Some(5))),
    ("marks", |s| *s = scene_marks(None)),
    ("mark-dark", |s| *s = scene_marks(Some(0))),
    ("mark-light", |s| *s = scene_marks(Some(1))),
    ("addresses", |s| *s = scene_addresses(None)),
    ("address-colour", |s| *s = scene_addresses(Some(1))),
    ("address-arabic", |s| *s = scene_addresses(Some(2))),
    ("address-accents", |s| *s = scene_addresses(Some(3))),
    ("address-away", |s| *s = scene_addresses(Some(5))),
    ("menu-page", |s| *s = scene_menu_page()),
    ("filtered", |s| *s = scene_filtered()),
    ("context-rich", |s| *s = scene_context_rich()),
    ("stack", |s| *s = scene_stack()),
    ("stack-settings", |s| *s = scene_stack_settings()),
    ("stack-settings-history", |s| {
        *s = scene_stack_settings_history()
    }),
    ("stack-settings-devices", |s| {
        *s = scene_stack_settings_devices()
    }),
    ("stack-settings-pair", |s| *s = scene_stack_settings_pair()),
    ("stack-menu", |s| *s = scene_stack_menu()),
    ("stack-notice", |s| *s = scene_stack_notice()),
    ("stack-pairing", |s| *s = scene_stack_pairing()),
    ("stack-filtered", |s| *s = scene_stack_filtered()),
    ("stack-preview", |s| *s = scene_stack_preview()),
    ("stack-empty", |s| *s = scene_stack_empty()),
    ("stack-away", |s| *s = scene_stack_away()),
    ("stack-hidden-chars", |s| *s = scene_stack_hidden_chars()),
    ("object-shadow", |s| *s = scene_object_shadow()),
    ("active-waiter", |s| *s = scene_active_waiter()),
    ("hidden-chars", |s| *s = scene_hidden_chars()),
];

/// Puts `cards` on the strip, newest first.
fn show(state: &mut ShelfState, cards: Vec<ClipItem>) {
    let mut hl = Highlighter::new();
    let rows = cards
        .iter()
        .map(|item| {
            let mut card = CardItem::from_clip(item, None, &mut hl);
            let [first, last, now] =
                [item.created_at_ms, item.updated_at_ms, FIXTURE_NOW_MS].map(wall_time);
            card.copied = copied(first, last, now);
            Row {
                id: item.id,
                recency_ms: item.updated_at_ms,
                width: card_width(item),
                card: Some(Box::new(card)),
            }
        })
        .collect();
    state.list.replace(rows, None);
    state.list.select_first();
    state.now_ms = FIXTURE_NOW_MS;
}

/// The clock on 24 December 2025, in Dublin.
fn wall_time(unix_ms: u64) -> WallTime {
    let minutes = u32::try_from(unix_ms / 60_000).unwrap_or(0);
    WallTime {
        year: 2025,
        month: 12,
        day: 24,
        hour: minutes / 60 % 24,
        minute: minutes % 60,
        day_number: minutes / (24 * 60),
    }
}

/// Builds the default rich showcase scene with every card type (Code, Colour, Image, Link,
/// Agent-contributed snippet, File, and Text with UUID badge).
#[must_use]
pub(crate) fn scene_default() -> ShelfState {
    scene_in_order([0, 1, 2, 3, 4, 5, 6])
}

/// The default clips with the picture and the files first, so they are in view at any width.
fn scene_picture_first() -> ShelfState {
    scene_in_order([3, 5, 0, 1, 2, 4, 6])
}

fn scene_in_order(order: [usize; 7]) -> ShelfState {
    let mut state = ShelfState::headless_base();

    let (thumb_hash, thumb_img) = synthetic_preview_image();
    state.thumbs.insert(thumb_hash, thumb_img, Faint::default());

    let items = [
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
                "/Users/alex/Desktop/shelf-architecture.pdf".to_owned(),
                "/Users/alex/Desktop/benchmark-chart.png".to_owned(),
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

    show(&mut state, order.map(|at| items[at].clone()).to_vec());
    state.total_active = 23_095;
    state.saved_count = 2;
    state
}

/// Active orthogonal scope pills, clean typed search text, match highlighting, and live counter.
#[must_use]
fn scene_filtered() -> ShelfState {
    let mut state = scene_default();
    state.filters.time = TimeScope::Today;
    state.filters.actor = ActorScope::Agent;
    state.filters.sources.toggle(SourceBit::Web);
    state.filters.app = Some("Zed".to_owned());
    state.filters.text = "search".to_owned();
    state.search_edit = rune::TextEdit::new("search");
    let offset = |_unix_s: i64| 0i64;
    let local = shelf_core::LocalTime {
        now_ms: FIXTURE_NOW_MS,
        utc_offset_at: &offset,
    };
    let parsed = state.filters.compile(&local);
    state.highlight_terms = parsed.highlight_terms();
    state.match_count = Some(42);
    state.match_oldest_ms = Some(FIXTURE_NOW_MS - 3 * 86_400_000);
    state.match_newest_ms = Some(FIXTURE_NOW_MS - 35_000);
    state.invoked_app_name = Some("Zed".to_owned());
    state.top_sites = vec![("github.com".to_owned(), 18)];
    state.top_langs = vec![(shelf_protocol::CodeLanguage::Rust, 31)];
    state.peers = vec![Peer {
        name: "MacBook".to_owned(),
        trouble: None,
    }];
    state
}

/// Rich local context: git repo/branch, document path, JWT expiry, Unix timestamp, Diff stats,
/// paste trail, staleness warning, and synced remote device cue.
#[must_use]
fn scene_context_rich() -> ShelfState {
    let mut state = ShelfState::headless_base();
    let diff = "--- a/src/ui.rs\n+++ b/src/ui.rs\n@@ -1,3 +1,5 @@\n+let ok = true;\n-let old = false;\n fn main() {}";
    // Unsigned fixture JWT (header {"alg":"HS256"}, payload {"iss":"shelf","sub":"demo","exp":1766593200}).
    let jwt =
        "eyJhbGciOiJIUzI1NiJ9.eyJpc3MiOiJzaGVsZiIsInN1YiI6ImRlbW8iLCJleHAiOjE3NjY1OTMyMDB9.sig";
    let unix_ts = "1766582400";
    let clips = vec![
        make_fixture_card(
            1,
            FIXTURE_NOW_MS - 120_000,
            diff,
            app("dev.zed.Zed", "Zed"),
            true,
        ),
        make_fixture_card(
            2,
            FIXTURE_NOW_MS - 900_000,
            jwt,
            app("com.apple.Terminal", "Terminal"),
            false,
        ),
        make_fixture_card(
            3,
            FIXTURE_NOW_MS - 3_600_000,
            unix_ts,
            app("com.apple.Terminal", "Terminal"),
            false,
        ),
        make_fixture_card(
            4,
            FIXTURE_NOW_MS - 8_400_000,
            "pub fn format_passport(item: &ClipItem) -> String { item.source.clone() }",
            app("dev.zed.Zed", "Zed"),
            false,
        ),
    ];
    show(&mut state, clips);
    let first = state.list.slots()[0].id;
    state.list.edit_card(first, |card| {
        card.context = Some(shelf_protocol::SourceContext {
            git_repo: Some("shelf".to_owned()),
            git_branch: Some("main".to_owned()),
            document_path: Some(
                "/Users/alex/Development/fairly-certain/shelf/src/ui.rs".to_owned(),
            ),
            window_title: Some("ui.rs — shelf".to_owned()),
            page_title: None,
        });
    });
    let fourth = state.list.slots()[3].id;
    state.list.edit_card(fourth, |card| {
        card.is_remote = true;
        card.machine = Some("Linux box".to_owned());
    });
    state.preview_open = true;
    state.preview_trail = Some(shelf_protocol::ClipTrailSummary {
        paste_count: 3,
        last_pasted_ms: Some(FIXTURE_NOW_MS - 45_000),
        recent_targets: vec!["Zed".to_owned(), "Slack".to_owned()],
    });
    state.preview_staleness = Some("Edited since copied".to_owned());
    state.saved_count = 1;
    state.total_active = 420;
    state
}

/// Compact vertical Caret Stack mode with a remote agent clip carrying `SourceContext`.
#[must_use]
fn scene_stack() -> ShelfState {
    let mut state = scene_default();
    state.view_mode = ViewMode::Stack;
    let second = state.list.slots()[1].id;
    state.list.edit_card(second, |card| {
        card.is_agent = true;
        card.is_remote = true;
        card.machine = Some("Linux box".to_owned());
        card.context = Some(shelf_protocol::SourceContext {
            git_repo: Some("shelf".to_owned()),
            git_branch: Some("main".to_owned()),
            document_path: Some("/repo/crates/shelf-desktop/src/state.rs".to_owned()),
            window_title: Some("state.rs — shelf".to_owned()),
            page_title: None,
        });
    });
    state
}

/// Strip with preview open showing the `object_shadow_row` provenance cue.
#[must_use]
fn scene_object_shadow() -> ShelfState {
    let mut state = scene_default();
    let first = state.list.slots()[0].id;
    state.on_clipboard_id = Some(first);
    state.list.edit_card(first, |card| {
        card.plain_differs = true;
        card.offered_formats = vec!["text/plain".to_owned(), "text/html".to_owned()];
        card.reply_to_short = Some("7KQ2".to_owned());
    });
    state.preview_open = true;
    state
}

/// Strip with `active_waiter_line` rendered in the scope bar (preview closed so the bar is visible).
#[must_use]
fn scene_active_waiter() -> ShelfState {
    let mut state = scene_default();
    state.active_waiters.push(shelf_cli::ipc::ActiveWaiter {
        id: 1,
        agent: Some("Codex".to_owned()),
        label: Some("claimed".to_owned()),
        kind_filter: Some("trigger".to_owned()),
        connected_at_ms: FIXTURE_NOW_MS - 12_000,
    });
    state
}

/// Preview open on a clip with invisible/bidi Unicode and terminal escape sequences.
#[must_use]
fn scene_hidden_chars() -> ShelfState {
    let mut state = ShelfState::headless_base();
    let payload = "echo ok\x1b[201~\u{202E}!\nprintf done";
    let clip = make_fixture_card(
        1,
        FIXTURE_NOW_MS - 45_000,
        payload,
        app("com.apple.Terminal", "Terminal"),
        false,
    );
    show(&mut state, vec![clip]);
    state.preview_open = true;
    state.preview_full_text = Some(payload.into());
    state.total_active = 1;
    state
}

/// Preview open on a clip with invisible/bidi Unicode and terminal escape sequences in Stack.
#[must_use]
fn scene_stack_hidden_chars() -> ShelfState {
    let mut state = scene_hidden_chars();
    state.view_mode = ViewMode::Stack;
    state
}

/// File, token and prose clips first, with one that is not the newest selected.
#[must_use]
pub(crate) fn scene_files_and_tokens() -> ShelfState {
    let mut state = scene_in_order([6, 5, 1, 0, 2, 3, 4]);
    state.list.select_index(1);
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
    let mut state = scene_picture_first();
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
    state.peers = vec![Peer {
        name: "MacBook".to_owned(),
        trouble: None,
    }];
    state.sync_active = true;
    state
}

fn fixture_phone_hosts() -> (Vec<PhoneHostView>, PhoneHostTarget) {
    let local_target = PhoneHostTarget::Local;
    let peer_target = PhoneHostTarget::Peer {
        endpoint_id: "peer-linux-box".to_owned(),
        name: "Linux box".to_owned(),
    };
    let tokens = vec![
        InboxTokenSummary {
            id: "tok_fixture_1".to_owned(),
            name: "Pixel 9".to_owned(),
            scope: "read-write".to_owned(),
            created_at_ms: (FIXTURE_NOW_MS - 3_600_000) as i64,
            revoked_at_ms: None,
            max_age_secs: Some(86_400),
        },
        InboxTokenSummary {
            id: "tok_fixture_2".to_owned(),
            name: "OnePlus".to_owned(),
            scope: "write-only".to_owned(),
            created_at_ms: (FIXTURE_NOW_MS - 86_400_000) as i64,
            revoked_at_ms: None,
            max_age_secs: None,
        },
    ];
    let hosts = vec![
        PhoneHostView {
            target: local_target.clone(),
            host_name: "MacBook".to_owned(),
            inbox_running: true,
            public_url: Some("https://macbook.example.invalid:8445".to_owned()),
            tokens,
            error: None,
        },
        PhoneHostView {
            target: peer_target,
            host_name: "Linux box".to_owned(),
            inbox_running: true,
            public_url: Some("https://linux-box.example.invalid:8445".to_owned()),
            tokens: Vec::new(),
            error: None,
        },
    ];
    (hosts, local_target)
}

fn fixture_active_pairing(target: PhoneHostTarget) -> ActivePhonePairing {
    let setup_url = "https://example.invalid/setup#shelf_fixture_token".to_owned();
    let code = QrCode::encode(&setup_url, QrLevel::Medium).expect("encode fixture pairing QR");
    let (qr_pixels, qr_side) = code
        .to_pixels(QUIET_MODULES)
        .expect("render fixture pairing QR");
    ActivePhonePairing {
        target,
        host_name: "MacBook".to_owned(),
        device_name: "Pixel 9".to_owned(),
        token_id: "tok_fixture_1".to_owned(),
        setup_url,
        qr_pixels,
        qr_side,
        copied: false,
    }
}

fn fixture_devices_peers() -> Vec<Peer> {
    vec![
        Peer {
            name: "MacBook".to_owned(),
            trouble: None,
        },
        Peer {
            name: "Linux box".to_owned(),
            trouble: None,
        },
    ]
}

fn fixture_pending_pairing() -> PairingRequest {
    PairingRequest {
        endpoint_id: "f1x7u2e-work".to_owned(),
        name: "Work Laptop".to_owned(),
        addrs: Vec::new(),
        code: "482 910".to_owned(),
        requested_at_ms: FIXTURE_NOW_MS,
    }
}

#[must_use]
fn scene_settings_history(confirm: bool) -> ShelfState {
    let mut state = scene_settings();
    state.settings_page = SettingsPage::History;
    state.vectors_indexed = 23_095;
    state.sense_meaning_search = true;
    state.sense_ocr_enabled = true;
    if confirm {
        state.pending_retention_confirm = Some((HistoryRetention::Week, 412));
    }
    state
}

#[must_use]
fn scene_settings_agents() -> ShelfState {
    let mut state = scene_settings();
    state.settings_page = SettingsPage::Agents;
    state.agent_reads_1h = 14;
    state
}

#[must_use]
fn scene_settings_devices() -> ShelfState {
    let mut state = scene_settings();
    state.settings_page = SettingsPage::Devices;
    state.peers = fixture_devices_peers();
    let (hosts, selected) = fixture_phone_hosts();
    state.phone_hosts = hosts;
    state.phone_selected_target = Some(selected);
    state
}

#[must_use]
fn scene_settings_pair() -> ShelfState {
    let mut state = scene_settings_devices();
    let target = state
        .phone_selected_target
        .clone()
        .unwrap_or(PhoneHostTarget::Local);
    state.phone_pairing = Some(fixture_active_pairing(target));
    state
}

#[must_use]
fn scene_settings_attention() -> ShelfState {
    let mut state = scene_settings_devices();
    state.accessibility_granted = false;
    state.pairing.push(fixture_pending_pairing());
    state
}

#[must_use]
fn scene_stack_settings() -> ShelfState {
    let mut state = scene_settings();
    state.view_mode = ViewMode::Stack;
    state.settings_page = SettingsPage::General;
    state.accessibility_granted = false;
    state
}

#[must_use]
fn scene_stack_settings_history() -> ShelfState {
    let mut state = scene_settings_history(true);
    state.view_mode = ViewMode::Stack;
    state
}

#[must_use]
fn scene_stack_settings_devices() -> ShelfState {
    let mut state = scene_settings_devices();
    state.view_mode = ViewMode::Stack;
    state
}

#[must_use]
fn scene_stack_settings_pair() -> ShelfState {
    let mut state = scene_settings_pair();
    state.view_mode = ViewMode::Stack;
    state
}

#[must_use]
fn scene_stack_menu() -> ShelfState {
    let mut state = scene_stack();
    if let Some(card) = state.list.selected_card() {
        let mut card = card.as_ref().clone();
        card.plain_differs = true;
        let mut menu = CardMenu::new(&card, Whereabouts::Here);
        menu.drawn_at = Some((120.0, 140.0));
        menu.lit = menu.actions.iter().position(|a| *a == Action::Copy);
        state.menu = Some(menu);
    }
    state
}

#[must_use]
fn scene_stack_notice() -> ShelfState {
    let mut state = scene_stack();
    state.notice = Some(Notice::MayNotPressKeys);
    state
}

#[must_use]
fn scene_stack_pairing() -> ShelfState {
    let mut state = scene_stack();
    state.pairing.push(fixture_pending_pairing());
    state
}

#[must_use]
fn scene_stack_filtered() -> ShelfState {
    let mut state = ShelfState::headless_base();
    state.view_mode = ViewMode::Stack;
    let clips = vec![
        make_fixture_card(
            1,
            FIXTURE_NOW_MS - 35_000,
            "pub fn search_fts5(conn: &Connection, query: &str) -> Result<Vec<ClipItem>> {\n    let mut stmt = conn.prepare_cached(\"SELECT * FROM items_fts WHERE items_fts MATCH ?1\")?;\n    stmt.query_map([query], row_to_item)?.collect()\n}",
            app("dev.zed.Zed", "Zed"),
            true,
        ),
        make_fixture_card(
            2,
            FIXTURE_NOW_MS - 180_000,
            "SELECT kind, count(*) AS total\nFROM items\nWHERE deleted_at_ms IS NULL\nGROUP BY kind\nORDER BY total DESC;",
            app("dev.zed.Zed", "Zed"),
            false,
        ),
        make_fixture_card(
            3,
            FIXTURE_NOW_MS - 420_000,
            "pub fn scroll_into_view(id: ItemId, tx: &mut Tx) {\n    if let Some(key) = id.as_key() {\n        tx.scroll_into_view_in(\"stack-list\", key);\n    }\n}",
            app("dev.zed.Zed", "Zed"),
            false,
        ),
        make_fixture_card(
            4,
            FIXTURE_NOW_MS - 900_000,
            "export const clamp = (v: number, lo: number, hi: number) => Math.min(hi, Math.max(lo, v));",
            app("dev.zed.Zed", "Zed"),
            false,
        ),
    ];
    show(&mut state, clips);
    state.total_active = 23_095;
    state.saved_count = 1;
    state.filters.kind = FilterTab::Code;
    state.filters.time = TimeScope::Today;
    state.filters.app = Some("Zed".to_owned());
    state.invoked_app_name = Some("Zed".to_owned());
    state
}

#[must_use]
fn scene_stack_preview() -> ShelfState {
    let mut state = scene_stack();
    state.preview_open = true;
    state
}

#[must_use]
fn scene_stack_empty() -> ShelfState {
    let mut state = ShelfState::headless_base();
    state.view_mode = ViewMode::Stack;
    state.total_active = 23_095;
    state.filters.text = "zzzz".to_owned();
    state.search_edit = rune::TextEdit::new("zzzz");
    state
}

#[must_use]
fn scene_stack_away() -> ShelfState {
    let mut state = scene_away(None);
    state.view_mode = ViewMode::Stack;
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

/// Right-to-left text, alone and mixed with left-to-right, and a right-to-left file name.
#[must_use]
fn scene_arabic() -> ShelfState {
    let mut state = ShelfState::headless_base();
    let clips = vec![
        make_fixture_card(
            1,
            FIXTURE_NOW_MS - 60_000,
            "شكرا، سأراجع التقرير هذا المساء وأرسل ملاحظاتي قبل اجتماع الغد إن شاء الله.",
            app("com.apple.MobileSMS", "Messages"),
            false,
        ),
        make_fixture_card(
            2,
            FIXTURE_NOW_MS - 120_000,
            "Heading in English\nثم سطر بالعربية مع كلمة Shelf في وسطه\nand back again.",
            app("com.apple.Notes", "Notes"),
            false,
        ),
        make_file_card(
            3,
            FIXTURE_NOW_MS - 180_000,
            &["/Users/ana/Desktop/تقرير المشروع النهائي.pdf".to_owned()],
        ),
    ];
    show(&mut state, clips);
    state.total_active = 3;
    state
}

/// Text that never breaks at a space, and a long clip that runs past its card.
#[must_use]
fn scene_long_token() -> ShelfState {
    let mut state = ShelfState::headless_base();
    let long = "The slow path is the second lookup, not the scan. Batching the inserts moves the \
                cost to commit time, so the gain levels off once a batch fills a page. ";
    let clips = vec![
        make_fixture_card(
            1,
            FIXTURE_NOW_MS - 60_000,
            &"k9Xw2".repeat(20),
            app("com.apple.Terminal", "Terminal"),
            false,
        ),
        make_fixture_card(
            2,
            FIXTURE_NOW_MS - 120_000,
            &long.repeat(6),
            app(
                "com.apple.Notes",
                "A note-taking app with quite a long name",
            ),
            true,
        ),
        make_fixture_card(3, FIXTURE_NOW_MS - 180_000, "ok", None, false),
    ];
    show(&mut state, clips);
    state.total_active = 3;
    state
}

/// A picture whose thumbnail could not be made.
#[must_use]
fn scene_no_thumbnail() -> ShelfState {
    let mut state = scene_picture_first();
    state.thumbs.keep_only(&std::collections::HashSet::new());
    state
}

#[must_use]
fn scene_one() -> ShelfState {
    let mut state = ShelfState::headless_base();
    let text = "Can you send the numbers before stand-up?";
    let from = app("com.apple.MobileSMS", "Messages");
    let clip = make_fixture_card(1, FIXTURE_NOW_MS - 60_000, text, from, false);
    show(&mut state, vec![clip]);
    state.total_active = 1;
    state
}

/// Enough clips to run off both edges, scrolled by whoever drives the scene.
#[must_use]
fn scene_many() -> ShelfState {
    let mut state = ShelfState::headless_base();
    let clips = (0..60u8)
        .map(|n| {
            let ago = u64::from(n) * 540_000;
            let text = "Clip number ".to_owned()
                + &format!("{n} of sixty ").repeat(1 + usize::from(n) % 7);
            make_fixture_card(
                n,
                FIXTURE_NOW_MS - ago,
                &text,
                app("notes", "Notes"),
                n % 9 == 0,
            )
        })
        .collect();
    show(&mut state, clips);
    state.total_active = 60;
    state
}

/// Just after deleting a clip.
#[must_use]
fn scene_undo() -> ShelfState {
    let mut state = scene_default();
    if let Some(id) = state.list.select_index(1) {
        state.delete(id, &mut rune::Tx::default());
    }
    state
}

/// The menu on a link, with the keyboard on Copy.
#[must_use]
fn scene_menu() -> ShelfState {
    let mut state = scene_picture_first();
    state.list.select_index(1);
    if let Some(card) = state.list.selected_card() {
        let mut card = card.as_ref().clone();
        card.plain_differs = true;
        let mut menu = CardMenu::new(&card, Whereabouts::Here);
        menu.drawn_at = Some((460.0, 110.0));
        menu.lit = menu.actions.iter().position(|a| *a == Action::Copy);
        state.menu = Some(menu);
    }
    state
}

/// Clips from web pages: from a site with an icon, one without, one with a very long address, a site
/// that is an app of its own, and the other machine. The one at `previewed` is in quick preview.
#[must_use]
fn scene_pages(previewed: Option<usize>) -> ShelfState {
    const BRAVE: (&str, &str) = ("com.brave.Browser", "Brave Browser");
    let from = |mut clip: ClipItem, address: &str| {
        clip.source_url = Some(address.to_owned());
        clip
    };
    let text = |seq: u8, minutes: u64, (bundle, name): (&str, &str), text: &str| {
        let at = FIXTURE_NOW_MS - minutes * 60_000;
        make_fixture_card(seq, at, text, app(bundle, name), false)
    };
    let mut state = ShelfState::headless_base();
    let (thumb_hash, thumb) = synthetic_preview_image();
    state.thumbs.insert(thumb_hash, thumb, Faint::default());
    let mut picture = make_image_card(6, FIXTURE_NOW_MS - 200 * 60_000, thumb_hash);
    picture.source_app = app(BRAVE.0, BRAVE.1);
    let clips = vec![
        from(
            text(
                1,
                3,
                BRAVE,
                "Thumbnails are decoded once, when the clip arrives, so opening the shelf never waits for a picture.",
            ),
            "https://github.com/fairly-certain/rune/blob/main/docs/pictures.md?plain=1#thumbnails",
        ),
        from(
            text(
                2,
                26,
                BRAVE,
                "Names are the cheapest documentation you will ever write.",
            ),
            "https://www.smallwebletters.ie/2025/11/names",
        ),
        from(
            text(
                3,
                95,
                BRAVE,
                "let page = Page::parse(address)?;\nlet site = page.site();",
            ),
            &format!(
                "https://developer.documentation.engineering.somewhere-quite-long.example.com/{}/index.html?session=0123456789",
                [
                    "reference",
                    "platform",
                    "clipboard",
                    "formats",
                    "browser-provenance",
                    "chromium",
                    "internals",
                    "source-address",
                    "linux",
                    "wayland",
                    "data-control"
                ]
                .join("/")
            ),
        ),
        from(
            text(
                4,
                130,
                ("com.tinyspeck.slackmacgap", "Slack"),
                "Can you look at the numbers before stand-up?",
            ),
            "https://app.slack.com/client/T024BE7LD/C024BE91L",
        ),
        from(
            text(
                5,
                170,
                BRAVE,
                "The clipboard was popularised by the Apple Lisa in 1983.",
            ),
            "https://en.wikipedia.org/wiki/Clipboard_(computing)",
        ),
        from(picture, "https://unsplash.com/photos/a-blue-field-7f3KQ"),
    ];
    show(&mut state, clips);
    let icons = [
        (0, [32, 36, 42], [250, 250, 250]),
        (3, [97, 31, 105], [236, 178, 46]),
        (4, [245, 245, 243], [40, 40, 40]),
        (5, [20, 20, 20], [250, 250, 250]),
    ];
    let slack = hold(&mut state, |at| {
        tile_with_dot(at, [97, 31, 105], [54, 197, 240])
    });
    for (at, tile, mark) in icons {
        let icon = hold(&mut state, |at| tile_with_dot(at, tile, mark));
        let id = state.list.slots()[at].id;
        state.list.edit_card(id, |card| {
            if let Some(page) = &mut card.page {
                page.icon = Some(icon);
            }
            card.icon_hash = Some(slack);
        });
    }
    for at in 0..state.list.len() {
        let id = state.list.slots()[at].id;
        let is_remote = at == 4;
        let machine = if is_remote {
            "MacBook"
        } else {
            "this computer"
        };
        let machine = Some(machine.to_owned());
        state.list.edit_card(id, |card| {
            card.is_remote = is_remote;
            card.machine = machine;
        });
    }
    state.total_active = 23_095;
    preview_at(&mut state, previewed);
    state
}

/// Icons that would vanish on one card or the other, beside some that would not.
#[must_use]
fn scene_marks(previewed: Option<usize>) -> ShelfState {
    let said = [
        ("A black mark", "https://github.com/a/b"),
        ("A white mark", "https://x.com/a/status/1"),
        ("A dark green mark", "https://gov.ie/a"),
        ("A yellow mark", "https://yellowpages.example/a"),
        ("A black tile", "https://uber.com/a"),
        ("A white tile", "https://notion.so/a"),
    ];
    let mut state = scene_from_pages(&said);
    let icons = [
        hold(&mut state, |at| mark_alone(at, [0x1F, 0x23, 0x28])),
        hold(&mut state, |at| mark_alone(at, [255, 255, 255])),
        hold(&mut state, |at| mark_alone(at, [0, 0x4D, 0x44])),
        hold(&mut state, |at| mark_alone(at, [0xFF, 0xD5, 0])),
        hold(&mut state, |at| tile_with_dot(at, [10; 3], [255; 3])),
        hold(&mut state, |at| tile_with_dot(at, [255; 3], [10; 3])),
    ];
    for (at, icon) in icons.into_iter().enumerate() {
        let id = state.list.slots()[at].id;
        state.list.edit_card(id, |card| {
            if let Some(page) = &mut card.page {
                page.icon = Some(icon);
            }
        });
    }
    preview_at(&mut state, previewed);
    state
}

/// Addresses that are hard to write: long ones on narrow cards, other scripts, and a clip whose
/// content is on another machine.
#[must_use]
fn scene_addresses(previewed: Option<usize>) -> ShelfState {
    let said = [
        ("OK", "https://console.cloud.engineering.example.com/a/b"),
        ("#2563EB", "https://tailwindcss.com/docs/colors"),
        (
            "حافظة",
            "https://ar.wikipedia.org/%D8%AD%D8%A7%D9%81%D8%B8%D8%A9/%D9%85%D9%82%D8%A7%D9%84",
        ),
        ("Fáilte", "https://xn--filte-xqa.ie/nuacht"),
        (
            "192.168.1.20",
            "http://192.168.1.5:8123/lovelace/default_view",
        ),
        ("Away from here", "https://docs.rs/url/latest/url"),
    ];
    let mut state = scene_from_pages(&said);
    let id = state.list.slots()[5].id;
    state.list.edit_card(id, |card| {
        let device = "Reception iMac";
        card.is_remote = true;
        card.machine = Some(device.to_owned());
        card.away = Some(Away {
            device: Some(device.to_owned()),
            missing_bytes: 42 * MB,
        });
    });
    preview_at(&mut state, previewed);
    state
}

/// Clips copied in a browser on this machine, seven minutes apart: what was copied, and where.
fn scene_from_pages(said: &[(&str, &str)]) -> ShelfState {
    let mut state = ShelfState::headless_base();
    let clips = (1..).zip(said).map(|(seq, (text, address))| {
        let at = FIXTURE_NOW_MS - u64::from(seq) * 7 * 60_000;
        let app = app("com.google.Chrome", "Google Chrome");
        let mut clip = make_fixture_card(seq, at, text, app, false);
        clip.source_url = Some((*address).to_owned());
        clip
    });
    show(&mut state, clips.collect());
    for at in 0..state.list.len() {
        let id = state.list.slots()[at].id;
        let machine = Some("this computer".to_owned());
        state.list.edit_card(id, |card| card.machine = machine);
    }
    state.total_active = 23_095;
    state
}

fn preview_at(state: &mut ShelfState, place: Option<usize>) {
    if let Some(at) = place {
        state.list.select_index(at);
        state.preview_open = true;
    }
}

/// The longest menu there is, on a clip from a page.
#[must_use]
fn scene_menu_page() -> ShelfState {
    let mut state = scene_pages(None);
    if let Some(card) = state.list.selected_card() {
        let mut card = card.as_ref().clone();
        card.plain_differs = true;
        let mut menu = CardMenu::new(&card, Whereabouts::Here);
        menu.drawn_at = Some((160.0, 110.0));
        menu.lit = Some(0);
        state.menu = Some(menu);
    }
    state
}

/// The bar shown after pasting when the system has not allowed Shelf to press keys.
#[must_use]
fn scene_no_permission() -> ShelfState {
    let mut state = scene_default();
    state.panel = Panel::NoticeBar;
    state.notice = Some(Notice::MayNotPressKeys);
    state
}

fn app(bundle_id: &str, name: &str) -> Option<SourceAppMeta> {
    Some(SourceAppMeta {
        bundle_id: bundle_id.to_owned(),
        name: name.to_owned(),
        accent_argb: None,
        icon_hash: None,
    })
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
    let mut state = scene_picture_first();
    for (place, mb) in [(0, 42), (1, 310)] {
        let id = state.list.slots()[place].id;
        state.list.edit_card(id, |card| {
            card.is_remote = true;
            card.away = Some(Away {
                device: Some("MacBook".to_owned()),
                missing_bytes: mb * MB,
            });
        });
    }
    if let Some(id) = state.list.select_index(0)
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
    state.pairing.push(PairingRequest {
        endpoint_id: "f1x7u2e".to_owned(),
        name: "MacBook".to_owned(),
        addrs: Vec::new(),
        code: "K7QX-M2RD".to_owned(),
        requested_at_ms: FIXTURE_NOW_MS,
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
        source_url: None,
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
        source_url: None,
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
        source_url: None,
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
        source_url: None,
        representations: Vec::new(),
        is_saved: true,
        is_local_only: false,
        deleted_at_ms: None,
    }
}

/// A round mark on a tile, as many sites have.
/// Puts an icon in `state`, drawn by giving each dot its colour by how far it is from the middle.
fn hold(state: &mut ShelfState, dot: impl Fn((f32, f32)) -> [u8; 4]) -> ContentHash {
    const SIDE: u32 = 32;
    let from_middle = |v: u32| v as f32 + 0.5 - SIDE as f32 / 2.0;
    let dots: Vec<[u8; 4]> = (0..SIDE * SIDE)
        .map(|at| dot((from_middle(at % SIDE), from_middle(at / SIDE))))
        .collect();
    let rgba = dots.concat();
    let hash = hash_bytes(&rgba);
    let cache = rune::ImageCache::new(Arc::new(|| {}));
    let icon = cache.rgba(SIDE, SIDE, Arc::<[u8]>::from(rgba));
    state.icons.insert(hash, icon, Faint::of(&dots));
    hash
}

fn is_within((x, y): (f32, f32), radius: f32) -> bool {
    x * x + y * y < radius * radius
}

/// An icon that fills its square.
fn tile_with_dot(at: (f32, f32), tile: [u8; 3], mark: [u8; 3]) -> [u8; 4] {
    let [r, g, b] = if is_within(at, 9.5) { mark } else { tile };
    [r, g, b, 255]
}

/// An icon with nothing around it: a ring, a little open at the bottom.
fn mark_alone(at: (f32, f32), [r, g, b]: [u8; 3]) -> [u8; 4] {
    let is_ink = is_within(at, 15.5) && !is_within((at.0, at.1 - 5.0), 8.0);
    [r, g, b, if is_ink { 255 } else { 0 }]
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
