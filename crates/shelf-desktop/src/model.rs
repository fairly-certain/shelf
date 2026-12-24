//! UI view models, filter chips, and syntax-highlighting helpers for Shelf cards.

use std::rc::Rc;

use rune::Span;
use rune_highlights::{Highlighter, Lang};
use shelf_protocol::{
    ClipItem, CodeLanguage, ContentHash, ContentKind, ItemDetails, ItemId, TokenHint,
};

use crate::away::Away;
use crate::theme::{CARD_WIDTH, format_bytes, syntax_color};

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

/// One clip as the worker found it. `card` is present for clips near the screen.
#[derive(Debug)]
pub(crate) struct Row {
    pub(crate) id: ItemId,
    pub(crate) recency_ms: u64,
    pub(crate) width: f32,
    pub(crate) card: Option<Box<CardItem>>,
}

/// Syntax colours as Rune wants to share them: for the dark theme, and for the light one.
pub(crate) type SharedSpans = (Rc<[Span]>, Rc<[Span]>);

/// Syntax colours for a code clip, one set per theme.
#[derive(Debug, Clone, PartialEq, Default)]
pub(crate) struct CodeSpans {
    pub(crate) dark: Vec<Span>,
    pub(crate) light: Vec<Span>,
}

impl CodeSpans {
    pub(crate) fn share(&self) -> SharedSpans {
        (
            Rc::from(self.dark.as_slice()),
            Rc::from(self.light.as_slice()),
        )
    }
}

/// What a card draws. Built on the worker so highlighting never runs on the main thread.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct CardItem {
    pub(crate) id: ItemId,
    pub(crate) kind: ContentKind,
    pub(crate) details: ItemDetails,
    /// Bounded preview text displayed inside the card body.
    pub(crate) body_preview: String,
    pub(crate) code: Option<CodeSpans>,
    pub(crate) source_name: String,
    pub(crate) is_agent: bool,
    pub(crate) accent_argb: Option<u32>,
    pub(crate) icon_hash: Option<ContentHash>,
    pub(crate) thumb_hash: Option<ContentHash>,
    pub(crate) is_saved: bool,
    pub(crate) footer_badge: String,
    pub(crate) width: f32,
    /// Set when some of its content is on another device.
    pub(crate) away: Option<Away>,
}

impl CardItem {
    /// Converts a persisted [`ClipItem`] into a render-ready [`CardItem`].
    #[must_use]
    pub(crate) fn from_clip(
        item: &ClipItem,
        away: Option<Away>,
        highlighter: &mut Highlighter,
    ) -> Self {
        let app = item.source_app.as_ref();
        let thumb_hash = match &item.details {
            ItemDetails::Image(meta) => meta.thumb_hash,
            ItemDetails::File(meta) => meta.thumb_hash,
            _ => None,
        };
        let body_preview = clip_card_lines(&item.preview_text, 9, 420);
        let code = if let ItemDetails::Code(meta) = &item.details {
            Some(highlight_code(&body_preview, meta.language, highlighter))
        } else {
            None
        };
        Self {
            id: item.id,
            kind: item.kind,
            details: item.details.clone(),
            body_preview,
            code,
            source_name: app.map_or_else(|| "Clipboard".to_owned(), |a| a.name.clone()),
            is_agent: app.is_some_and(|a| a.bundle_id.starts_with("agent.")),
            accent_argb: app.and_then(|a| a.accent_argb),
            icon_hash: app.and_then(|a| a.icon_hash),
            thumb_hash,
            is_saved: item.is_saved,
            footer_badge: build_footer_badge(&item.details),
            width: card_width(item),
            away,
        }
    }
}

/// Card width in points at normal text size.
pub(crate) const fn card_width(_item: &ClipItem) -> f32 {
    CARD_WIDTH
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
) -> CodeSpans {
    let mut spans = CodeSpans::default();
    let Some(hl_lang) = code_lang_to_rune(lang) else {
        return spans;
    };
    for (range, tok) in highlighter.highlight(hl_lang, src) {
        if let Some(c) = syntax_color(tok, true) {
            spans
                .dark
                .push(Span::new(range.start, range.end).color(c).mono());
        }
        if let Some(c) = syntax_color(tok, false) {
            spans
                .light
                .push(Span::new(range.start, range.end).color(c).mono());
        }
    }
    spans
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
        assert_eq!(format_bytes(482_304), "471 KB");
        assert_eq!(format_bytes(2_202_009), "2.1 MB");
        assert_eq!(format_relative_time(100_000, 120_000), "Just now");
        assert_eq!(format_relative_time(0, 180_000), "3m ago");
        assert_eq!(format_relative_time(0, 7_200_000), "2h ago");
    }

    #[test]
    fn code_cards_carry_colours_for_both_themes() {
        let state = fixtures::scene_default();
        let code: Vec<_> = state
            .list
            .slots()
            .iter()
            .filter(|s| s.card.as_ref().is_some_and(|c| c.kind == ContentKind::Code))
            .collect();
        assert_eq!(code.len(), 2, "Rust and SQL");
        for slot in code {
            let (dark, light) = slot.spans.as_ref().unwrap();
            assert!(!dark.is_empty() && !light.is_empty());
        }
    }
}
