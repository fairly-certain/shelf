//! UI view models, filter chips, and syntax-highlighting helpers for Shelf cards.

use std::rc::Rc;

use rune::Span;
use rune_highlights::{Highlighter, Lang};
use shelf_core::Page;
use shelf_protocol::{
    ClipItem, CodeLanguage, ContentHash, ContentKind, FileMeta, ItemDetails, ItemId,
    RepresentationMeta,
};

use crate::away::Away;
use crate::theme::{
    BODY_CHAR, CARD_LINES, CARD_MAX_WIDTH, CARD_MIN_WIDTH, CARD_READING_WIDTH, CARD_TEXT_CHARS,
    CARD_TEXT_LINES, CODE_CHAR, CardWidth, FEW_WORDS, FEW_WORDS_CHAR, INSET, PICTURE_HEIGHT,
    format_bytes, format_count, in_a_sentence, syntax_color,
};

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
    pub(crate) width: CardWidth,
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

/// The web page a clip was copied from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CardPage {
    /// What its icon is kept under: `xn--filte-xqa.ie`
    pub(crate) site: String,
    /// The same as people write it: `fáilte.ie`
    pub(crate) name: String,
    /// `/fairly-certain/rune`, or nothing for a front page.
    pub(crate) path: String,
    pub(crate) icon: Option<ContentHash>,
}

impl CardPage {
    /// The name in about `letters` letters. The end says whose site it is, so whole parts go from the
    /// front: `…example.com`.
    pub(crate) fn short_name(&self, letters: usize) -> String {
        let parts: Vec<&str> = self.name.split('.').collect();
        // `example.com`, `example.co.uk`, or a whole address in numbers.
        let own = match parts[..] {
            [.., last] if last.starts_with(|c: char| c.is_ascii_digit()) => parts.len(),
            [.., second, last] if second.len() <= 3 && last.len() == 2 => 3,
            _ => 2,
        };
        let count = |name: &str| name.chars().count();
        if count(&self.name) <= letters || parts.len() <= own {
            return self.name.clone();
        }
        let rest = (1..=parts.len() - own)
            .map(|from| parts[from..].join("."))
            .find(|rest| count(rest) < letters);
        let rest = rest.unwrap_or_else(|| parts[parts.len() - own..].join("."));
        format!("…{rest}")
    }
}

/// What a card draws. Built on the worker so highlighting never runs on the main thread.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct CardItem {
    pub(crate) id: ItemId,
    pub(crate) kind: ContentKind,
    pub(crate) details: ItemDetails,
    /// The start of the clip's text, a little more than a card shows.
    pub(crate) excerpt: String,
    pub(crate) code: Option<CodeSpans>,
    /// The app or agent it was copied from.
    pub(crate) source: String,
    pub(crate) page: Option<CardPage>,
    /// The app is a site in a window of its own, so it says more than the site's name would.
    pub(crate) is_site_app: bool,
    /// When it was copied: `Today at 14:32`.
    pub(crate) copied: String,
    /// The device it was copied on. `None` while only one shares this history.
    pub(crate) machine: Option<String>,
    /// The one thing worth knowing that the content does not already show.
    pub(crate) fact: Option<String>,
    pub(crate) icon_hash: Option<ContentHash>,
    pub(crate) thumb_hash: Option<ContentHash>,
    pub(crate) is_saved: bool,
    /// It has text, and something besides plain text that "as plain text" would leave behind.
    pub(crate) plain_differs: bool,
    pub(crate) width: CardWidth,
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
        let page = item.source_url.as_deref().and_then(Page::parse);
        let excerpt = excerpt(&item.preview_text, CARD_TEXT_LINES, CARD_TEXT_CHARS);
        let code = if let ItemDetails::Code(meta) = &item.details {
            Some(highlight_code(&excerpt, meta.language, highlighter))
        } else {
            None
        };
        Self {
            id: item.id,
            kind: item.kind,
            details: item.details.clone(),
            excerpt,
            code,
            source: app.map_or_else(
                || "Unknown app".to_owned(),
                |a| {
                    a.name
                        .strip_prefix("Agent · ")
                        .unwrap_or(&a.name)
                        .to_owned()
                },
            ),
            is_site_app: page
                .as_ref()
                .zip(app)
                .is_some_and(|(page, app)| page.is_app(&app.name)),
            page: page.map(|page| CardPage {
                site: page.site().to_owned(),
                name: page.name(),
                path: page.path(),
                icon: None,
            }),
            copied: String::new(),
            machine: None,
            fact: fact(&item.details),
            icon_hash: app.and_then(|a| a.icon_hash),
            thumb_hash: match &item.details {
                ItemDetails::Image(meta) => meta.thumb_hash,
                ItemDetails::File(meta) => meta.thumb_hash,
                _ => None,
            },
            is_saved: item.is_saved,
            plain_differs: plain_text_of(&item.representations).is_some_and(|text| {
                item.representations
                    .iter()
                    .any(|rep| rep.item_index != text.item_index || !is_plain_text(&rep.uti))
            }),
            width: card_width(item),
            away,
        }
    }

    /// The page that says best where this came from. `None` when the app does.
    pub(crate) fn named_page(&self) -> Option<&CardPage> {
        self.page.as_ref().filter(|_| !self.is_site_app)
    }

    /// Everything known about where the clip came from, in one go for a screen reader. `away` is where
    /// its content is, when that is not here.
    pub(crate) fn passport(&self, away: Option<&str>) -> String {
        let page = self.page.as_ref();
        let mut said = match page {
            Some(page) => format!("Copied from {}{} in {}", page.name, page.path, self.source),
            None => format!("Copied from {}", self.source),
        };
        if let Some(machine) = self.machine.as_ref().filter(|_| away.is_none()) {
            said.push_str(&format!(" on {machine}"));
        }
        if !self.copied.is_empty() {
            said.push_str(&format!(", {}", in_a_sentence(&self.copied)));
        }
        let known = facts(&self.details).join(", ");
        for more in [known.as_str(), away.unwrap_or_default()] {
            if !more.is_empty() {
                said.push_str(&format!(". {more}"));
            }
        }
        said
    }

    /// One sentence for a screen reader: the content first, then what it is and where it is from.
    pub(crate) fn spoken(&self, age: &str, away: Option<&str>) -> String {
        let content = match &self.details {
            ItemDetails::Link(m) => m.title.clone().unwrap_or_else(|| m.url.clone()),
            ItemDetails::File(m) => file_names(m).join(", "),
            ItemDetails::Colour(m) => m.to_hex(),
            ItemDetails::Image(m) => format!("{} by {} pixels", m.width, m.height),
            ItemDetails::Text(_) | ItemDetails::Code(_) => excerpt(&self.excerpt, 3, 160),
        };
        let kind = match &self.details {
            ItemDetails::Link(_) => "Link",
            ItemDetails::File(m) if m.entries.len() > 1 => "Files",
            ItemDetails::File(_) => "File",
            ItemDetails::Colour(_) => "Colour",
            ItemDetails::Image(_) => "Picture",
            ItemDetails::Code(_) => "Code",
            ItemDetails::Text(_) => "Text",
        };
        let when = if age == "now" {
            "just now".to_owned()
        } else {
            format!("{age} ago")
        };
        let source = self.named_page().map_or(&self.source, |page| &page.name);
        let mut said = format!("{content}. {kind} from {source}, {when}");
        if self.is_saved {
            said.push_str(", starred");
        }
        if let Some(away) = away {
            said.push_str(". ");
            said.push_str(away);
        }
        said
    }
}

/// Card width in points at normal text size. Follows the content, so a short clip takes little room
/// and a picture keeps its shape.
pub(crate) fn card_width(item: &ClipItem) -> CardWidth {
    let around = 2.0 * INSET;
    let widest = |text: &str, char_width: f32| {
        let longest = text.lines().map(|l| l.chars().count()).max().unwrap_or(0);
        longest as f32 * char_width + around
    };
    let ideal = match &item.details {
        ItemDetails::Text(m) if m.token_hint.is_some() => widest(&item.preview_text, CODE_CHAR),
        ItemDetails::Text(_) => {
            let text = excerpt(&item.preview_text, CARD_TEXT_LINES, CARD_TEXT_CHARS);
            let char_width = if is_few_words(&text) {
                FEW_WORDS_CHAR
            } else {
                BODY_CHAR
            };
            let one_line = widest(&text, char_width);
            if one_line <= CARD_READING_WIDTH {
                one_line
            } else {
                // Wide enough that the text fills the card's lines, and no wider.
                let filled = text.chars().count() as f32 * BODY_CHAR / (CARD_LINES - 1) as f32;
                (filled + around).max(CARD_READING_WIDTH)
            }
        }
        ItemDetails::Code(_) => widest(
            &excerpt(&item.preview_text, CARD_TEXT_LINES, CARD_TEXT_CHARS),
            CODE_CHAR,
        ),
        ItemDetails::Link(_) => CARD_READING_WIDTH,
        ItemDetails::File(m) => {
            let char_width = if m.entries.len() == 1 {
                FEW_WORDS_CHAR
            } else {
                BODY_CHAR
            };
            file_names(m)
                .iter()
                .map(|name| widest(name, char_width))
                .fold(0.0, f32::max)
                .min(CARD_READING_WIDTH)
        }
        ItemDetails::Image(m) if m.width > 0 && m.height > 0 => {
            PICTURE_HEIGHT * m.width as f32 / m.height as f32
        }
        ItemDetails::Image(_) => CARD_READING_WIDTH,
        ItemDetails::Colour(_) => CARD_MIN_WIDTH,
    };
    CardWidth {
        points: ideal.clamp(CARD_MIN_WIDTH, CARD_MAX_WIDTH).ceil(),
        // A picture keeps its shape, and the shelf does not get taller.
        grows: item.kind != ContentKind::Image,
    }
}

const PLAIN_TEXT: [&str; 5] = [
    "public.utf8-plain-text",
    "public.plain-text",
    "public.text",
    "public.utf16-plain-text",
    "public.utf16-external-plain-text",
];
/// Addresses that read as text when there is nothing better.
const ADDRESS: [&str; 2] = ["public.url", "public.file-url"];

fn is_plain_text(uti: &str) -> bool {
    PLAIN_TEXT.contains(&uti)
}

/// The representation that reads as text, preferring real text over an address.
pub(crate) fn plain_text_of<'a>(
    reps: impl IntoIterator<Item = &'a RepresentationMeta>,
) -> Option<&'a RepresentationMeta> {
    let rank = |uti: &str| PLAIN_TEXT.iter().chain(&ADDRESS).position(|u| *u == uti);
    reps.into_iter()
        .filter_map(|rep| Some((rank(&rep.uti)?, rep)))
        .min_by_key(|(rank, _)| *rank)
        .map(|(_, rep)| rep)
}

/// Whether `text` is short enough to be set larger.
pub(crate) fn is_few_words(text: &str) -> bool {
    text.chars().nth(FEW_WORDS).is_none()
}

pub(crate) fn file_names(meta: &FileMeta) -> Vec<&str> {
    meta.entries.iter().map(|e| e.file_name.as_str()).collect()
}

/// The folder a copied file was in, with the home folder shortened: `~/Desktop`.
pub(crate) fn folder_of(path: &str) -> String {
    let folder = path
        .trim_end_matches('/')
        .rsplit_once('/')
        .map_or("", |(folder, _)| folder);
    for home in ["/Users/", "/home/"] {
        if let Some(rest) = folder.strip_prefix(home) {
            return match rest.split_once('/') {
                Some((_, below)) => format!("~/{below}"),
                None => "~".to_owned(),
            };
        }
    }
    folder.to_owned()
}

fn fact(details: &ItemDetails) -> Option<String> {
    match details {
        ItemDetails::Code(m) if m.language != CodeLanguage::Generic => {
            Some(m.language.label().to_owned())
        }
        ItemDetails::Image(m) if m.width > 0 && m.height > 0 => {
            Some(format!("{} × {}", m.width, m.height))
        }
        _ => None,
    }
}

/// Everything known about a clip, for its preview.
pub(crate) fn facts(details: &ItemDetails) -> Vec<String> {
    let count = |n: usize, one: &str, many: &str| {
        let n = u64::try_from(n).unwrap_or(u64::MAX);
        format!("{} {}", format_count(n), if n == 1 { one } else { many })
    };
    match details {
        ItemDetails::Text(m) => {
            let mut facts = Vec::new();
            if m.line_count > 1 {
                facts.push(count(m.line_count as usize, "line", "lines"));
            }
            facts.push(count(m.char_count as usize, "character", "characters"));
            facts
        }
        ItemDetails::Code(m) => vec![
            m.language.label().to_owned(),
            count(m.line_count as usize, "line", "lines"),
        ],
        ItemDetails::Link(_) => Vec::new(),
        ItemDetails::Image(m) => {
            let mut facts = vec![m.format.label().to_owned()];
            facts.extend(fact(details));
            facts.push(format_bytes(m.byte_size));
            facts
        }
        ItemDetails::File(m) => {
            let size: Option<u64> = m.entries.iter().map(|e| e.byte_size).sum();
            let mut facts = vec![count(m.entries.len(), "file", "files")];
            facts.extend(size.map(format_bytes));
            facts
        }
        ItemDetails::Colour(m) => vec![m.to_rgb_css(), m.to_hsl_css(), m.to_oklch_css()],
    }
}

/// The first `max_lines` lines of `s`, up to `max_chars` characters.
fn excerpt(s: &str, max_lines: usize, max_chars: usize) -> String {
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fixtures;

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

    #[test]
    fn folders_are_written_the_way_people_say_them() {
        assert_eq!(folder_of("/Users/ana/Desktop/a.pdf"), "~/Desktop");
        assert_eq!(folder_of("/home/ana/a.pdf"), "~");
        assert_eq!(folder_of("/tmp/a/b.txt"), "/tmp/a");
    }

    #[test]
    fn a_long_site_keeps_the_end_that_says_whose_it_is() {
        let short = |name: &str, letters| {
            let page = CardPage {
                site: name.to_owned(),
                name: name.to_owned(),
                path: String::new(),
                icon: None,
            };
            page.short_name(letters)
        };
        let long = "console.cloud.engineering.example.com";
        assert_eq!(short(long, 40), long);
        assert_eq!(short(long, 24), "…engineering.example.com");
        assert_eq!(short(long, 23), "…example.com");
        assert_eq!(short(long, 4), "…example.com");
        assert_eq!(short("www2.shop.example.co.uk", 16), "…example.co.uk");
        for whole in ["example.com", "192.168.1.5:8123", "intranet"] {
            assert_eq!(short(whole, 3), whole);
        }
    }

    #[test]
    fn a_screen_reader_hears_the_clip_first_then_where_it_is_from() {
        let state = fixtures::scene_default();
        let card = state.list.selected_card().unwrap();
        let said = card.spoken("3 min", None);
        assert!(said.starts_with("pub fn search_fts5"), "{said}");
        assert!(
            said.ends_with("Code from Zed, 3 min ago, starred"),
            "{said}"
        );
    }
}
