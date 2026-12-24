//! UI view models, filter chips, and syntax-highlighting helpers for Shelf cards.

use std::rc::Rc;

use rune::Span;
use rune_highlights::{Highlighter, Lang};
use shelf_protocol::{
    ClipItem, CodeLanguage, ContentHash, ContentKind, ItemDetails, ItemId, TokenHint,
};

use crate::theme::{format_bytes, format_relative_time, syntax_color};

/// Top-bar filter chips.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FilterTab {
    All,
    Saved,
    Code,
    Links,
    Images,
    Files,
    Colours,
    Text,
}

impl FilterTab {
    /// Ordered tabs shown in the shelf control bar.
    pub(crate) const ALL: &'static [Self] = &[
        Self::All,
        Self::Saved,
        Self::Code,
        Self::Links,
        Self::Images,
        Self::Files,
        Self::Colours,
        Self::Text,
    ];

    /// Short display label.
    #[must_use]
    pub(crate) const fn label(self) -> &'static str {
        match self {
            Self::All => "All",
            Self::Saved => "Saved",
            Self::Code => "Code",
            Self::Links => "Links",
            Self::Images => "Images",
            Self::Files => "Files",
            Self::Colours => "Colours",
            Self::Text => "Text",
        }
    }

    /// Maps to an optional [`ContentKind`] query filter.
    #[must_use]
    pub(crate) const fn content_kind(self) -> Option<ContentKind> {
        match self {
            Self::All | Self::Saved => None,
            Self::Code => Some(ContentKind::Code),
            Self::Links => Some(ContentKind::Link),
            Self::Images => Some(ContentKind::Image),
            Self::Files => Some(ContentKind::File),
            Self::Colours => Some(ContentKind::Colour),
            Self::Text => Some(ContentKind::Text),
        }
    }

    /// Returns the next tab cyclically (`Tab` key).
    #[must_use]
    pub(crate) const fn next(self) -> Self {
        match self {
            Self::All => Self::Saved,
            Self::Saved => Self::Code,
            Self::Code => Self::Links,
            Self::Links => Self::Images,
            Self::Images => Self::Files,
            Self::Files => Self::Colours,
            Self::Colours => Self::Text,
            Self::Text => Self::All,
        }
    }

    /// Returns the previous tab cyclically (`Shift+Tab`).
    #[must_use]
    pub(crate) const fn prev(self) -> Self {
        match self {
            Self::All => Self::Text,
            Self::Saved => Self::All,
            Self::Code => Self::Saved,
            Self::Links => Self::Code,
            Self::Images => Self::Links,
            Self::Files => Self::Images,
            Self::Colours => Self::Files,
            Self::Text => Self::Colours,
        }
    }
}

/// Lightweight card view-model kept in UI state (heavy payloads stay on disk until paste/preview).
#[derive(Debug, Clone)]
pub(crate) struct CardItem {
    pub(crate) id: ItemId,
    pub(crate) id_key: String,
    pub(crate) kind: ContentKind,
    pub(crate) details: ItemDetails,
    /// Bounded preview text displayed inside the card body.
    pub(crate) body_preview: String,
    /// Pre-computed syntax spans for code cards (dark and light cached cheaply).
    pub(crate) code_spans_dark: Rc<[Span]>,
    pub(crate) code_spans_light: Rc<[Span]>,
    pub(crate) source_name: String,
    pub(crate) is_agent: bool,
    pub(crate) accent_argb: Option<u32>,
    pub(crate) icon_hash: Option<ContentHash>,
    pub(crate) thumb_hash: Option<ContentHash>,
    pub(crate) is_saved: bool,
    pub(crate) relative_time: String,
    pub(crate) footer_badge: String,
}

impl CardItem {
    /// Converts a persisted [`ClipItem`] into a render-ready [`CardItem`].
    #[must_use]
    pub(crate) fn from_clip(item: &ClipItem, now_ms: u64, highlighter: &mut Highlighter) -> Self {
        let is_agent = item
            .source_app
            .as_ref()
            .is_some_and(|a| a.bundle_id.starts_with("agent."));
        let source_name = item
            .source_app
            .as_ref()
            .map(|a| a.name.clone())
            .unwrap_or_else(|| "Clipboard".to_owned());
        let accent_argb = item.source_app.as_ref().and_then(|a| a.accent_argb);
        let icon_hash = item.source_app.as_ref().and_then(|a| a.icon_hash);

        let thumb_hash = match &item.details {
            ItemDetails::Image(meta) => meta.thumb_hash,
            ItemDetails::File(meta) => meta.thumb_hash,
            _ => None,
        };

        let body_preview = clip_card_lines(&item.preview_text, 9, 420);

        let (code_spans_dark, code_spans_light) = if let ItemDetails::Code(meta) = &item.details {
            highlight_code(&body_preview, meta.language, highlighter)
        } else {
            (Rc::from([]), Rc::from([]))
        };

        let footer_badge = build_footer_badge(&item.details);

        Self {
            id: item.id,
            id_key: item.id.to_string(),
            kind: item.kind,
            details: item.details.clone(),
            body_preview,
            code_spans_dark,
            code_spans_light,
            source_name,
            is_agent,
            accent_argb,
            icon_hash,
            thumb_hash,
            is_saved: item.is_saved,
            relative_time: format_relative_time(item.updated_at_ms, now_ms),
            footer_badge,
        }
    }
}

fn clip_card_lines(s: &str, max_lines: usize, max_chars: usize) -> String {
    let mut out = String::new();
    let mut chars_used = 0usize;
    for (idx, line) in s.lines().enumerate() {
        if idx >= max_lines || chars_used >= max_chars {
            break;
        }
        if idx > 0 {
            out.push('\n');
            chars_used += 1;
        }
        let budget = max_chars.saturating_sub(chars_used);
        for ch in line.chars().take(budget) {
            out.push(ch);
            chars_used += 1;
        }
    }
    out
}

pub(crate) fn highlight_code(
    src: &str,
    lang: CodeLanguage,
    highlighter: &mut Highlighter,
) -> (Rc<[Span]>, Rc<[Span]>) {
    let Some(hl_lang) = code_lang_to_rune(lang) else {
        return (Rc::from([]), Rc::from([]));
    };
    let tokens = highlighter.highlight(hl_lang, src);
    let mut dark = Vec::with_capacity(tokens.len());
    let mut light = Vec::with_capacity(tokens.len());
    for (range, tok) in tokens {
        if let Some(c) = syntax_color(tok, true) {
            dark.push(Span::new(range.start, range.end).color(c).mono());
        }
        if let Some(c) = syntax_color(tok, false) {
            light.push(Span::new(range.start, range.end).color(c).mono());
        }
    }
    (Rc::from(dark), Rc::from(light))
}

fn code_lang_to_rune(lang: CodeLanguage) -> Option<Lang> {
    let name = match lang {
        CodeLanguage::Rust => "rust",
        CodeLanguage::TypeScript => "typescript",
        CodeLanguage::JavaScript => "javascript",
        CodeLanguage::Python => "python",
        CodeLanguage::Swift => "swift",
        CodeLanguage::Go => "go",
        CodeLanguage::Sql => "sql",
        CodeLanguage::Json => "json",
        CodeLanguage::Yaml => "yaml",
        CodeLanguage::Toml => "toml",
        CodeLanguage::Shell => "bash",
        CodeLanguage::Diff => "diff",
        CodeLanguage::Html => "html",
        CodeLanguage::Css => "css",
        CodeLanguage::Markdown => "markdown",
        CodeLanguage::StackTrace | CodeLanguage::Generic => return None,
    };
    Lang::from_name(name)
}

fn build_footer_badge(details: &ItemDetails) -> String {
    match details {
        ItemDetails::Text(m) => {
            let hint = m.token_hint.map(token_hint_label);
            match hint {
                Some(h) => format!("{h} · {} chars", m.char_count),
                None if m.line_count > 1 => {
                    format!("{} lines · {} chars", m.line_count, m.char_count)
                }
                None => format!("{} chars", m.char_count),
            }
        }
        ItemDetails::Code(m) => format!("{} · {} lines", m.language.label(), m.line_count),
        ItemDetails::Link(m) => m.host.clone(),
        ItemDetails::Image(m) => {
            if m.width > 0 && m.height > 0 {
                format!(
                    "{} · {}×{} · {}",
                    m.format.label(),
                    m.width,
                    m.height,
                    format_bytes(m.byte_size)
                )
            } else {
                format!("{} · {}", m.format.label(), format_bytes(m.byte_size))
            }
        }
        ItemDetails::File(m) => {
            if m.entries.len() == 1 {
                let ext = m.entries[0]
                    .extension
                    .as_deref()
                    .map(str::to_ascii_uppercase)
                    .unwrap_or_else(|| "FILE".to_owned());
                format!("{ext} · 1 file")
            } else {
                format!("{} files", m.entries.len())
            }
        }
        ItemDetails::Colour(m) => m.to_oklch_css(),
    }
}

const fn token_hint_label(hint: TokenHint) -> &'static str {
    match hint {
        TokenHint::Uuid => "UUID",
        TokenHint::Jwt => "JWT",
        TokenHint::Email => "Email",
        TokenHint::IpAddress => "IP",
        TokenHint::UnixTimestamp => "Epoch",
        TokenHint::GitSha => "Git SHA",
        TokenHint::FilePath => "Path",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fixtures;
    use crate::theme::{format_bytes, format_count, format_relative_time};

    #[test]
    fn filter_tabs_cycle_cleanly_and_map_kinds() {
        let mut cur = FilterTab::All;
        for expected in FilterTab::ALL.iter().skip(1) {
            cur = cur.next();
            assert_eq!(cur, *expected);
        }
        assert_eq!(cur.next(), FilterTab::All);
        assert_eq!(FilterTab::All.prev(), FilterTab::Text);
        assert_eq!(FilterTab::Code.prev(), FilterTab::Saved);
        assert_eq!(FilterTab::Code.content_kind(), Some(ContentKind::Code));
        assert_eq!(FilterTab::Saved.content_kind(), None);
    }

    #[test]
    fn formatters_render_human_readable_counts_sizes_and_times() {
        assert_eq!(format_count(0), "0");
        assert_eq!(format_count(999), "999");
        assert_eq!(format_count(23_095), "23,095");
        assert_eq!(format_count(1_234_567), "1,234,567");
        assert_eq!(format_bytes(512), "512 B");
        assert_eq!(format_bytes(482_304), "471.0 KB");
        assert_eq!(format_relative_time(100_000, 120_000), "Just now");
        assert_eq!(format_relative_time(0, 180_000), "3m ago");
        assert_eq!(format_relative_time(0, 7_200_000), "2h ago");
    }

    #[test]
    fn fixture_scene_highlights_rust_and_sql_and_trims_memory() {
        let mut state = fixtures::scene_default();
        assert_eq!(state.items.len(), 7);
        assert_eq!(state.items[0].kind, ContentKind::Code);
        assert!(!state.items[0].code_spans_dark.is_empty());
        assert_eq!(state.items[1].kind, ContentKind::Code);
        assert!(state.items[1].is_agent);
        assert!(!state.items[1].code_spans_dark.is_empty());
        assert_eq!(state.items[2].kind, ContentKind::Colour);
        assert_eq!(state.items[3].kind, ContentKind::Image);
        assert!(!state.thumbs.is_empty());

        // Aggressive memory trim clears cached thumbnails cleanly.
        assert!(!state.trim_memory(true));
        assert!(state.thumbs.is_empty());
    }
}
