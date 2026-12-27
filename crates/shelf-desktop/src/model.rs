//! UI view models, filter chips, and syntax-highlighting helpers for Shelf cards.

use std::rc::Rc;

use rune::Span;
use rune_highlights::{Highlighter, Lang};
use shelf_cli::content::{is_plain_text, plain_text_of};
use shelf_core::Page;
use shelf_protocol::{
    ClipItem, CodeLanguage, ContentHash, ContentKind, FileMeta, ItemDetails, ItemId, SourceContext,
};

use crate::away::Away;
use crate::theme::{
    BODY_CHAR, CARD_LINES, CARD_MAX_WIDTH, CARD_MIN_WIDTH, CARD_READING_WIDTH, CARD_TEXT_CHARS,
    CARD_TEXT_LINES, CODE_CHAR, CardWidth, FEW_WORDS, FEW_WORDS_CHAR, INSET, Look, MATCH_BG_PAD,
    PICTURE_HEIGHT, format_bytes, format_count, in_a_sentence, syntax_color,
};

/// Top-bar filter chips.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum FilterTab {
    #[default]
    All,
    Saved,
    Code,
    Links,
    Images,
    Files,
    #[expect(dead_code, reason = "kept for type:colour queries")]
    Colours,
    #[expect(dead_code, reason = "kept for type:text queries")]
    Text,
}

impl FilterTab {
    /// Core always-visible tabs shown in the shelf control bar.
    pub(crate) const ALL: &'static [Self] = &[
        Self::All,
        Self::Code,
        Self::Links,
        Self::Images,
        Self::Files,
    ];

    /// Dynamic visible tab list: includes `Saved` only when starred clips exist (or `Saved` is
    /// active), and includes `Colours`/`Text` if currently selected via `type:`.
    #[must_use]
    pub(crate) fn visible_tabs(saved_count: usize, active: Self) -> Vec<Self> {
        let mut tabs = Vec::with_capacity(Self::ALL.len() + 2);
        tabs.push(Self::All);
        if saved_count > 0 || active == Self::Saved {
            tabs.push(Self::Saved);
        }
        tabs.extend_from_slice(&[Self::Code, Self::Links, Self::Images, Self::Files]);
        if matches!(active, Self::Colours | Self::Text) {
            tabs.push(active);
        }
        tabs
    }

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

    /// Returns the next tab cyclically across visible tabs (`Tab` key).
    #[must_use]
    pub(crate) fn next_in(self, saved_count: usize) -> Self {
        let tabs = Self::visible_tabs(saved_count, self);
        let at = tabs.iter().position(|&t| t == self).unwrap_or(0);
        tabs[(at + 1) % tabs.len()]
    }

    /// Returns the previous tab cyclically across visible tabs (`Shift+Tab`).
    #[must_use]
    pub(crate) fn prev_in(self, saved_count: usize) -> Self {
        let tabs = Self::visible_tabs(saved_count, self);
        let at = tabs.iter().position(|&t| t == self).unwrap_or(0);
        tabs[(at + tabs.len() - 1) % tabs.len()]
    }

    /// Returns the next core tab cyclically.
    #[cfg(test)]
    #[must_use]
    pub(crate) const fn next(self) -> Self {
        match self {
            Self::All => Self::Code,
            Self::Saved => Self::Code,
            Self::Code => Self::Links,
            Self::Links => Self::Images,
            Self::Images => Self::Files,
            Self::Files | Self::Colours | Self::Text => Self::All,
        }
    }

    /// Returns the previous core tab cyclically.
    #[cfg(test)]
    #[must_use]
    pub(crate) const fn prev(self) -> Self {
        match self {
            Self::All | Self::Saved => Self::Files,
            Self::Code => Self::All,
            Self::Links => Self::Code,
            Self::Images => Self::Links,
            Self::Files | Self::Colours | Self::Text => Self::Images,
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
    /// True when the clip was authored by an agent (`agent.*` bundle ID or `"Agent · "` prefix).
    pub(crate) is_agent: bool,
    /// True when the clip originated on another machine (replaces hardcoded string matching).
    pub(crate) is_remote: bool,
    /// Optional plain-text attestation label from backend schema v8.
    pub(crate) attestation_label: Option<String>,
    /// Optional short parent item ID for flat reply links (`↳ <short_id>`).
    pub(crate) reply_to_short: Option<String>,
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
    /// Short human-readable labels for the representations this clip offers (deterministic order).
    pub(crate) offered_formats: Vec<String>,
    pub(crate) width: CardWidth,
    /// Set when some of its content is on another device.
    pub(crate) away: Option<Away>,
    /// Local-only window/document/git/page context captured alongside this clip.
    pub(crate) context: Option<SourceContext>,
    /// Approximate total payload size in bytes (used to skip speculative prefetch on huge clips).
    pub(crate) estimated_bytes: u64,
    /// Last-updated timestamp in Unix milliseconds (`ClipItem::updated_at_ms`).
    pub(crate) recency_ms: u64,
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
        let is_agent = app
            .is_some_and(|a| a.bundle_id.starts_with("agent.") || a.name.starts_with("Agent · "));
        let source = app.map_or_else(
            || "Unknown app".to_owned(),
            |a| {
                let raw = a.name.strip_prefix("Agent · ").unwrap_or(&a.name);
                let clean = sanitize_label(raw);
                if clean.is_empty() {
                    "Unknown app".to_owned()
                } else {
                    clean
                }
            },
        );
        let offered_formats = format_labels(&item.representations);
        Self {
            id: item.id,
            kind: item.kind,
            details: item.details.clone(),
            excerpt,
            code,
            source,
            is_agent,
            is_remote: away.is_some(),
            attestation_label: None,
            reply_to_short: None,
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
            offered_formats,
            width: card_width(item),
            away,
            context: None,
            estimated_bytes: item.representations.iter().map(|r| r.byte_size).sum(),
            recency_ms: item.updated_at_ms,
        }
    }

    /// The page that says best where this came from. `None` when the app does.
    pub(crate) fn named_page(&self) -> Option<&CardPage> {
        self.page.as_ref().filter(|_| !self.is_site_app)
    }

    /// Short repository name or document basename to show beside the app name when no browser
    /// page is shown.
    pub(crate) fn context_label(&self) -> Option<String> {
        let ctx = self.context.as_ref()?;
        if let Some(repo) = ctx.git_repo.as_deref().filter(|r| !r.is_empty()) {
            return Some(repo.to_owned());
        }
        ctx.document_path
            .as_deref()
            .and_then(|p| p.rsplit('/').next())
            .filter(|name| !name.is_empty())
            .map(ToOwned::to_owned)
    }

    /// Device name for clips synced from another machine while their bytes are already here.
    pub(crate) fn remote_machine(&self) -> Option<&str> {
        if self.away.is_some() || !self.is_remote {
            return None;
        }
        self.machine.as_deref().filter(|m| !m.is_empty())
    }

    /// Plain-text attestation line for the preview ("say it once", zero trust shields/colours).
    pub(crate) fn attestation_text(&self, away: Option<&str>) -> Option<String> {
        if let Some(label) = self.attestation_label.as_deref().filter(|l| !l.is_empty()) {
            if away.is_some() && label.starts_with("reported by ") {
                return Some("peer-reported".to_owned());
            }
            if let Some(rest) = label.strip_prefix("reported by ") {
                let clean = sanitize_label(rest);
                return Some(if clean.is_empty() {
                    "peer-reported".to_owned()
                } else {
                    format!("reported by {}", isolate_ltr(&clean))
                });
            }
            return Some(sanitize_label(label));
        }
        if self.is_remote {
            if away.is_some() {
                return Some("peer-reported".to_owned());
            }
            let machine = self
                .machine
                .as_deref()
                .map(sanitize_label)
                .filter(|m| !m.is_empty())?;
            return Some(format!("reported by {}", isolate_ltr(&machine)));
        }
        if self.is_agent {
            return Some("self-declared".to_owned());
        }
        None
    }

    /// Short summary of offered clipboard formats (never claiming a global paste winner).
    pub(crate) fn offers_summary(&self) -> Option<String> {
        if self.offered_formats.is_empty() {
            return None;
        }
        Some(format!("Offers {}", self.offered_formats.join(" + ")))
    }

    /// Sanitised git repo and branch tuple when recorded in local context.
    pub(crate) fn repo_branch(&self) -> (Option<String>, Option<String>) {
        let Some(ctx) = self.context.as_ref() else {
            return (None, None);
        };
        let repo = ctx
            .git_repo
            .as_deref()
            .map(sanitize_label)
            .filter(|s| !s.is_empty());
        let branch = ctx
            .git_branch
            .as_deref()
            .map(sanitize_label)
            .filter(|s| !s.is_empty());
        (repo, branch)
    }

    /// Micro-context fact (`JWT`, Unix timestamp, Diff stats, JSON shape) falling back to the
    /// card's default static fact (language or pixel dimensions).
    pub(crate) fn micro_fact(&self, now_ms: u64) -> Option<String> {
        shelf_core::card_micro_fact(&self.details, &self.excerpt, now_ms)
            .or_else(|| self.fact.clone())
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
        let mut said = if self.is_agent {
            format!("{content}. {kind} from {source} (agent), {when}")
        } else {
            format!("{content}. {kind} from {source}, {when}")
        };
        if let Some(machine) = self
            .remote_machine()
            .map(sanitize_label)
            .filter(|m| !m.is_empty())
        {
            said.push_str(&format!(", from {machine}"));
        }
        let (repo, branch) = self.repo_branch();
        if let Some(repo) = repo {
            match branch {
                Some(branch) => said.push_str(&format!(", {repo}@{branch}")),
                None => said.push_str(&format!(", {repo}")),
            }
        }
        if let Some(reply) = self
            .reply_to_short
            .as_deref()
            .map(sanitize_label)
            .filter(|r| !r.is_empty())
        {
            said.push_str(&format!(", reply to {reply}"));
        }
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

/// Builds search-match highlight spans merged onto optional syntax spans (returns `None` when no
/// terms match so callers can stay on the zero-copy `spans_shared` fast path).
#[must_use]
pub(crate) fn merged_highlight_spans(
    text: &str,
    base: Option<&SharedSpans>,
    terms: &[String],
    mono: bool,
    look: &Look,
) -> Option<Vec<Span>> {
    if terms.is_empty() {
        return None;
    }
    let ranges = shelf_store::highlight_ranges(text, terms);
    if ranges.is_empty() {
        return None;
    }
    let base_slice: &[Span] = base.map_or(
        &[],
        |(on_dark, on_light)| {
            if look.dark { on_dark } else { on_light }
        },
    );
    let mut out = Vec::with_capacity(base_slice.len() + ranges.len());
    out.extend_from_slice(base_slice);
    for r in ranges {
        let mut span = Span::new(r.start, r.end)
            .bg(look.p.match_bg, MATCH_BG_PAD)
            .color(look.p.match_text)
            .bold();
        if mono {
            span = span.mono();
        }
        out.push(span);
    }
    Some(out)
}

/// Strips ASCII C0/DEL, C1, and Unicode bidi/invisible control characters from untrusted
/// provenance labels (remote device, repo, branch, app, reply ID).
#[must_use]
pub(crate) fn sanitize_label(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        if matches!(ch, '\t' | '\n' | '\r') {
            if !out.ends_with(' ') && !out.is_empty() {
                out.push(' ');
            }
            continue;
        }
        if is_control_or_bidi(ch) {
            continue;
        }
        out.push(ch);
    }
    out.trim().to_owned()
}

/// Wraps a sanitised label in a balanced Unicode LTR Isolate (`U+2066`..`U+2069`) so RTL or
/// bidi-mixed remote names never reorder neighbouring footer segments.
#[must_use]
pub(crate) fn isolate_ltr(sanitized: &str) -> String {
    if sanitized.is_empty() {
        return String::new();
    }
    format!("\u{2066}{sanitized}\u{2069}")
}

const fn is_control_or_bidi(ch: char) -> bool {
    matches!(
        ch,
        '\u{0000}'..='\u{001F}'
            | '\u{007F}'..='\u{009F}'
            | '\u{00AD}'
            | '\u{034F}'
            | '\u{061C}'
            | '\u{180E}'
            | '\u{200B}'..='\u{200F}'
            | '\u{202A}'..='\u{202E}'
            | '\u{2060}'..='\u{206F}'
            | '\u{FEFF}'
    )
}

/// Returns `true` when `text` contains invisible Unicode, bidi overrides/isolates, or terminal
/// control sequences (such as `ESC[201~`) that warrant an inline `Reveal characters` caution.
#[must_use]
pub(crate) fn has_hidden_or_control_chars(text: &str) -> bool {
    text.chars().any(is_suspicious_char)
}

const fn is_suspicious_char(ch: char) -> bool {
    !matches!(ch, '\n' | '\r' | '\t') && is_control_or_bidi(ch)
}

/// Returns a display-only copy of `text` with invisible Unicode, bidi controls, and C0/ESC
/// control characters spelled out as visible tokens (`⟨ESC⟩`, `⟨U+202E⟩`, etc.).
/// Never mutates captured clipboard bytes.
#[must_use]
pub(crate) fn reveal_hidden_chars(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        if !is_suspicious_char(ch) {
            out.push(ch);
            continue;
        }
        let label = match ch {
            '\x1b' => "⟨ESC⟩".to_owned(),
            '\u{200B}' => "⟨ZWSP⟩".to_owned(),
            '\u{200C}' => "⟨ZWNJ⟩".to_owned(),
            '\u{200D}' => "⟨ZWJ⟩".to_owned(),
            '\u{200E}' => "⟨LRM⟩".to_owned(),
            '\u{200F}' => "⟨RLM⟩".to_owned(),
            '\u{202A}' => "⟨LRE⟩".to_owned(),
            '\u{202B}' => "⟨RLE⟩".to_owned(),
            '\u{202C}' => "⟨PDF⟩".to_owned(),
            '\u{202D}' => "⟨LRO⟩".to_owned(),
            '\u{202E}' => "⟨RLO⟩".to_owned(),
            '\u{2066}' => "⟨LRI⟩".to_owned(),
            '\u{2067}' => "⟨RLI⟩".to_owned(),
            '\u{2068}' => "⟨FSI⟩".to_owned(),
            '\u{2069}' => "⟨PDI⟩".to_owned(),
            '\u{FEFF}' => "⟨BOM⟩".to_owned(),
            _ => format!("⟨U+{:04X}⟩", ch as u32),
        };
        out.push_str(&label);
    }
    out
}

/// Counts approximate extended grapheme clusters without pulling in an external crate.
#[must_use]
pub(crate) fn grapheme_count(s: &str) -> usize {
    split_grapheme_boundaries(s).len()
}

/// Truncates `s` to at most `max` approximate grapheme clusters, appending `…` when shortened.
#[must_use]
pub(crate) fn truncate_graphemes(s: &str, max: usize) -> String {
    if max == 0 {
        return String::new();
    }
    let clusters = split_grapheme_boundaries(s);
    if clusters.len() <= max {
        return s.to_owned();
    }
    if max == 1 {
        return "…".to_owned();
    }
    let end = clusters[max - 2].1;
    let mut out = String::with_capacity(end + '…'.len_utf8());
    out.push_str(&s[..end]);
    out.push('…');
    out
}

fn is_combining_or_extend(ch: char) -> bool {
    matches!(
        ch,
        '\u{0300}'..='\u{036F}'
            | '\u{1AB0}'..='\u{1AFF}'
            | '\u{1DC0}'..='\u{1DFF}'
            | '\u{20D0}'..='\u{20FF}'
            | '\u{FE00}'..='\u{FE0F}'
            | '\u{FE20}'..='\u{FE2F}'
            | '\u{1F3FB}'..='\u{1F3FF}'
    )
}

fn split_grapheme_boundaries(s: &str) -> Vec<(usize, usize)> {
    let mut clusters = Vec::new();
    let mut chars = s.char_indices().peekable();
    while let Some((start, ch)) = chars.next() {
        let mut end = start + ch.len_utf8();
        let mut prev_zwj = ch == '\u{200D}';
        while let Some(&(next_i, next_ch)) = chars.peek() {
            if is_combining_or_extend(next_ch) || next_ch == '\u{200D}' || prev_zwj {
                chars.next();
                end = next_i + next_ch.len_utf8();
                prev_zwj = next_ch == '\u{200D}';
            } else {
                break;
            }
        }
        clusters.push((start, end));
    }
    clusters
}

/// Deterministic human-readable labels for the representations a clip offers.
fn format_labels(reps: &[shelf_protocol::RepresentationMeta]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let mut push = |label: String| {
        if !out.iter().any(|existing| existing == &label) {
            out.push(label);
        }
    };
    for rep in reps {
        let lower = rep.uti.to_ascii_lowercase();
        if lower.contains("shelf.") || lower.contains("nspasteboard.") {
            continue;
        }
        if is_plain_text(&rep.uti) {
            push("plain text".to_owned());
        } else if lower.contains("html") {
            push("HTML".to_owned());
        } else if lower.contains("rtf") {
            push("RTF".to_owned());
        } else if lower.contains("png") {
            push("PNG".to_owned());
        } else if lower.contains("jpeg") || lower.contains("jpg") {
            push("JPEG".to_owned());
        } else if lower.contains("tiff") {
            push("TIFF".to_owned());
        } else if lower.contains("webp") {
            push("WebP".to_owned());
        } else if lower.contains("file-url") || lower.contains("uri-list") {
            push("files".to_owned());
        } else if lower.contains("url") {
            push("URL".to_owned());
        } else if lower.contains("json") {
            push("JSON".to_owned());
        } else if let Some(short) = rep.uti.rsplit(['.', '/']).next().filter(|s| !s.is_empty()) {
            push(short.to_owned());
        }
    }
    out
}

/// Inputs for building the conditional Row 2 of a card footer.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct FooterRow2Input<'a> {
    pub(crate) remote_machine: Option<&'a str>,
    pub(crate) reply_to_short: Option<&'a str>,
    pub(crate) repo: Option<&'a str>,
    pub(crate) branch: Option<&'a str>,
    pub(crate) micro_fact: Option<&'a str>,
    pub(crate) max_chars: usize,
}

/// Builds the plain tertiary text for conditional Row 2 of a card footer.
///
/// Strict drop order: `micro_fact` -> `@branch` -> `repo` -> hide row 2.
/// `remote_machine` NEVER drops (and is never hidden behind `micro_fact`); it is only
/// grapheme-truncated if the remote name alone exceeds `max_chars`.
/// Dynamic untrusted labels are sanitised and isolated in a balanced LTR context.
#[must_use]
pub(crate) fn footer_row2_text(input: FooterRow2Input<'_>) -> Option<String> {
    let sep = "  ";
    let sep_len = 2usize;

    let remote_raw = input
        .remote_machine
        .map(sanitize_label)
        .filter(|s| !s.is_empty());
    let reply_raw = input
        .reply_to_short
        .map(sanitize_label)
        .filter(|s| !s.is_empty())
        .map(|s| format!("↳ {s}"));
    let repo_raw = input.repo.map(sanitize_label).filter(|s| !s.is_empty());
    let branch_raw = input.branch.map(sanitize_label).filter(|s| !s.is_empty());
    let fact_raw = input
        .micro_fact
        .map(sanitize_label)
        .filter(|s| !s.is_empty());

    let repo_branch_raw = match (&reply_raw, &repo_raw, &branch_raw) {
        (Some(reply), _, _) => Some(reply.clone()),
        (None, Some(repo), Some(branch)) => Some(format!("{repo}@{branch}")),
        (None, Some(repo), None) => Some(repo.clone()),
        (None, None, _) => None,
    };

    let format_parts = |parts: &[(&str, bool)]| -> String {
        parts
            .iter()
            .map(|(p, isolate)| {
                if *isolate {
                    isolate_ltr(p)
                } else {
                    (*p).to_owned()
                }
            })
            .collect::<Vec<_>>()
            .join(sep)
    };
    let fits = |parts: &[(&str, bool)]| -> bool {
        let len = parts.iter().map(|(p, _)| grapheme_count(p)).sum::<usize>()
            + sep_len.saturating_mul(parts.len().saturating_sub(1));
        len <= input.max_chars
    };

    if let Some(remote) = remote_raw.as_deref() {
        let rb = repo_branch_raw.as_deref();
        let r_only = reply_raw.as_deref().or(repo_raw.as_deref());
        let fact = fact_raw.as_deref();

        // 1. remote + repo@branch + micro_fact
        if let (Some(rb), Some(fact)) = (rb, fact)
            && fits(&[(remote, true), (rb, true), (fact, false)])
        {
            return Some(format_parts(&[(remote, true), (rb, true), (fact, false)]));
        }
        // 2. Drop micro_fact -> remote + repo@branch
        if let Some(rb) = rb
            && fits(&[(remote, true), (rb, true)])
        {
            return Some(format_parts(&[(remote, true), (rb, true)]));
        }
        // 3. Drop @branch -> remote + repo (or reply)
        if let Some(r_only) = r_only
            && r_only != rb.unwrap_or("")
            && fits(&[(remote, true), (r_only, true)])
        {
            return Some(format_parts(&[(remote, true), (r_only, true)]));
        }
        // 4. Remote + micro_fact ONLY when neither repo nor reply was present (strict drop order:
        // micro_fact drops before repo, never re-added after repo fails to fit).
        if rb.is_none()
            && let Some(fact) = fact
            && fits(&[(remote, true), (fact, false)])
        {
            return Some(format_parts(&[(remote, true), (fact, false)]));
        }
        // 5. Remote machine alone (NEVER drops; only grapheme-truncated if wider than card).
        let clamped = truncate_graphemes(remote, input.max_chars.max(1));
        return Some(isolate_ltr(&clamped));
    }

    // No remote machine: strict drop order micro_fact -> @branch -> repo -> hide row 2.
    let rb = repo_branch_raw.as_deref();
    let r_only = reply_raw.as_deref().or(repo_raw.as_deref());
    let fact = fact_raw.as_deref();

    if let (Some(rb), Some(fact)) = (rb, fact)
        && fits(&[(rb, true), (fact, false)])
    {
        return Some(format_parts(&[(rb, true), (fact, false)]));
    }
    if let Some(rb) = rb
        && fits(&[(rb, true)])
    {
        return Some(format_parts(&[(rb, true)]));
    }
    if let Some(r_only) = r_only
        && r_only != rb.unwrap_or("")
        && fits(&[(r_only, true)])
    {
        return Some(format_parts(&[(r_only, true)]));
    }
    if rb.is_none()
        && let Some(fact) = fact
    {
        if fits(&[(fact, false)]) {
            return Some(fact.to_owned());
        }
        let clamped = truncate_graphemes(fact, input.max_chars.max(1));
        return (!clamped.is_empty()).then_some(clamped);
    }
    None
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
        assert_eq!(FilterTab::All.prev(), FilterTab::Files);
        assert_eq!(FilterTab::Code.prev(), FilterTab::All);
        assert_eq!(FilterTab::Code.content_kind(), Some(ContentKind::Code));
        assert_eq!(FilterTab::Saved.content_kind(), None);
        assert!(!FilterTab::visible_tabs(0, FilterTab::All).contains(&FilterTab::Saved));
        assert!(FilterTab::visible_tabs(3, FilterTab::All).contains(&FilterTab::Saved));
        assert!(FilterTab::visible_tabs(0, FilterTab::Saved).contains(&FilterTab::Saved));
        assert_eq!(FilterTab::All.next_in(0), FilterTab::Code);
        assert_eq!(FilterTab::All.next_in(1), FilterTab::Saved);
        assert_eq!(FilterTab::Saved.next_in(1), FilterTab::Code);
        assert_eq!(FilterTab::Code.prev_in(1), FilterTab::Saved);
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

    #[test]
    fn sanitize_and_ltr_isolate_strip_bidi_and_c0_controls() {
        let dirty = "Mac\u{202E}Book\x1b[201~\nPro\u{200B}";
        assert_eq!(sanitize_label(dirty), "MacBook[201~ Pro");
        assert_eq!(isolate_ltr("MacBook"), "\u{2066}MacBook\u{2069}");
        assert_eq!(isolate_ltr(""), "");
    }

    #[test]
    fn hidden_char_detection_and_reveal_preserve_normal_text() {
        assert!(!has_hidden_or_control_chars("hello\nworld\t!"));
        assert!(has_hidden_or_control_chars("rm -rf /\x1b[201~"));
        assert!(has_hidden_or_control_chars("a\u{202E}b"));
        assert!(has_hidden_or_control_chars("tok\u{200B}en"));
        assert_eq!(
            reveal_hidden_chars("hi\x1b[201~\u{202E}!"),
            "hi⟨ESC⟩[201~⟨RLO⟩!"
        );
    }

    #[test]
    fn truncate_graphemes_keeps_combining_marks_and_zwj_intact() {
        assert_eq!(truncate_graphemes("cafe\u{0301}s", 5), "cafe\u{0301}s");
        assert_eq!(truncate_graphemes("cafe\u{0301}s", 4), "caf…");
        assert_eq!(grapheme_count("👨\u{200D}💻!"), 2);
        assert_eq!(truncate_graphemes("abcdef", 4), "abc…");
    }

    #[test]
    fn footer_row2_follows_strict_drop_order_and_never_drops_remote_machine() {
        // Compact card footer with ~20 detail chars available.
        let full = footer_row2_text(FooterRow2Input {
            remote_machine: Some("MacBook"),
            repo: Some("shelf"),
            branch: Some("main"),
            micro_fact: Some("Rust"),
            max_chars: 26,
            ..Default::default()
        })
        .unwrap();
        assert!(
            full.contains("MacBook") && full.contains("shelf@main") && full.contains("Rust"),
            "{full}"
        );

        // Narrow to drop micro_fact first.
        let no_fact = footer_row2_text(FooterRow2Input {
            remote_machine: Some("MacBook"),
            repo: Some("shelf"),
            branch: Some("main"),
            micro_fact: Some("Rust"),
            max_chars: 20,
            ..Default::default()
        })
        .unwrap();
        assert!(
            no_fact.contains("MacBook")
                && no_fact.contains("shelf@main")
                && !no_fact.contains("Rust"),
            "{no_fact}"
        );

        // Narrower drops @branch, keeps repo and remote_machine.
        let no_branch = footer_row2_text(FooterRow2Input {
            remote_machine: Some("MacBook"),
            repo: Some("shelf"),
            branch: Some("main"),
            micro_fact: Some("Rust"),
            max_chars: 15,
            ..Default::default()
        })
        .unwrap();
        assert!(
            no_branch.contains("MacBook")
                && no_branch.contains("shelf")
                && !no_branch.contains("@main"),
            "{no_branch}"
        );

        // Even narrower drops repo, remote_machine NEVER drops.
        let remote_only = footer_row2_text(FooterRow2Input {
            remote_machine: Some("MacBook"),
            repo: Some("shelf"),
            branch: Some("main"),
            micro_fact: Some("Rust"),
            max_chars: 10,
            ..Default::default()
        })
        .unwrap();
        assert!(
            remote_only.contains("MacBook") && !remote_only.contains("shelf"),
            "{remote_only}"
        );

        // Remote machine is never hidden behind micro_fact.
        let remote_beats_fact = footer_row2_text(FooterRow2Input {
            remote_machine: Some("Linux box"),
            micro_fact: Some("JWT · 12m"),
            max_chars: 14,
            ..Default::default()
        })
        .unwrap();
        assert!(
            remote_beats_fact.contains("Linux box") && !remote_beats_fact.contains("JWT"),
            "{remote_beats_fact}"
        );

        // Reply link replaces repo@branch cleanly.
        let reply = footer_row2_text(FooterRow2Input {
            remote_machine: Some("MacBook"),
            reply_to_short: Some("7KQ2"),
            repo: Some("shelf"),
            branch: Some("main"),
            max_chars: 20,
            ..Default::default()
        })
        .unwrap();
        assert!(
            reply.contains("MacBook") && reply.contains("↳ 7KQ2") && !reply.contains("shelf"),
            "{reply}"
        );

        // Empty when nothing present.
        assert_eq!(
            footer_row2_text(FooterRow2Input {
                max_chars: 20,
                ..Default::default()
            }),
            None
        );
    }

    #[test]
    fn attestation_text_omits_ordinary_local_human_clips() {
        let state = fixtures::scene_default();
        let mut card = state.list.selected_card().unwrap().as_ref().clone();
        card.is_agent = false;
        card.is_remote = false;
        card.attestation_label = None;
        card.machine = None;
        assert_eq!(card.attestation_text(None), None);

        card.is_agent = true;
        assert_eq!(
            card.attestation_text(None).as_deref(),
            Some("self-declared")
        );

        card.attestation_label = Some("claimed by harness".to_owned());
        assert_eq!(
            card.attestation_text(None).as_deref(),
            Some("claimed by harness")
        );

        card.attestation_label = None;
        card.is_agent = false;
        card.is_remote = true;
        card.machine = Some("Linux box".to_owned());
        assert_eq!(
            card.attestation_text(None).as_deref(),
            Some("reported by \u{2066}Linux box\u{2069}")
        );
        assert_eq!(
            card.attestation_text(Some("away")).as_deref(),
            Some("peer-reported")
        );
    }
}
